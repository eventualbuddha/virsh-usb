mod hid_profile;

use anyhow::{Context, Result, anyhow};
use clap::{CommandFactory, Parser, Subcommand};
use console::style;
use directories::ProjectDirs;
use hid_profile::HidProfile;
use inquire::Select;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::io::{AsRawFd, FromRawFd, IntoRawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// CLI tool to manage USB device attachment to virsh VMs
#[derive(Parser)]
#[command(name = "virsh-usb")]
#[command(about = "Manage USB device attachment to virsh VMs")]
struct Cli {
    /// Name of the virsh VM (if not provided, will prompt interactively)
    // Global so it is accepted after the subcommand too (`attach --vm x`).
    // `hid type`/`hid scan` declare their own --vm/--device; clap does not propagate a
    // global into a subcommand that already defines the same option.
    #[arg(long, global = true)]
    vm: Option<String>,

    /// Device: vid:pid for physical USB, or name for virtual storage/HID devices
    #[arg(long, global = true)]
    device: Option<String>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Attach the device to the VM
    Attach,
    /// Detach the device from the VM
    Detach,
    /// Show current status
    Status,
    /// Manage virtual USB storage drives
    Storage {
        #[command(subcommand)]
        action: StorageCommands,
    },
    /// Manage virtual USB HID devices
    Hid {
        #[command(subcommand)]
        action: HidCommands,
    },
    /// Internal: run USB/IP HID daemon (do not call directly)
    #[command(hide = true)]
    HidDaemon {
        #[arg(long)]
        name: String,
        #[arg(long)]
        vid: String,
        #[arg(long)]
        pid: String,
        #[arg(long, value_enum, default_value_t = HidProfile::Raw)]
        profile: HidProfile,
        #[arg(long)]
        socket_path: String,
        #[arg(long)]
        pid_file: String,
        #[arg(long)]
        port_file: String,
    },
    /// Internal: print a shell completion script to stdout
    #[command(hide = true)]
    Completions {
        /// Shell to generate completions for
        shell: clap_complete::Shell,
    },
    /// Internal: list device names for shell completion, one per line as
    /// `name<TAB>description`
    #[command(hide = true)]
    CompleteDevices {
        /// Restrict to one kind of device
        #[arg(long, value_enum, default_value_t = DeviceKind::All)]
        kind: DeviceKind,
        /// Which command the names are for: `detach` lists only devices
        /// attached to the VM, `attach` lists all and marks attached ones.
        /// The VM is the global --vm, else the last one used.
        #[arg(long = "for", value_enum)]
        purpose: Option<CompletePurpose>,
    },
}

#[derive(Subcommand)]
enum StorageCommands {
    /// Create a new virtual USB flash drive
    Create {
        /// Name for the virtual drive
        name: String,
        /// Size of the drive (e.g., 4G, 8G, 512M)
        #[arg(long, default_value = "4G")]
        size: String,
    },
    /// List all virtual USB flash drives
    List,
    /// Delete a virtual USB flash drive
    Delete {
        /// Name of the virtual drive to delete
        name: String,
    },
}

#[derive(Subcommand)]
enum HidCommands {
    /// Create a new virtual USB HID device
    Create {
        /// Name for the HID device
        name: String,
        /// What the device emulates
        #[arg(long, value_enum, default_value_t = HidProfile::Raw)]
        profile: HidProfile,
        /// USB Vendor ID (e.g., 0x0c2e); required for raw, defaults to 0c2e for hid-pos
        #[arg(long)]
        vid: Option<String>,
        /// USB Product ID (e.g., 0x0b61); required for raw, defaults to 10d3 for hid-pos
        #[arg(long)]
        pid: Option<String>,
    },
    /// List all virtual USB HID devices
    List,
    /// Delete a virtual USB HID device
    Delete {
        /// Name of the HID device to delete
        name: String,
    },
    /// Send text to the VM via a raw HID device
    Type {
        /// String to type
        text: String,
        /// Name of the VM (if not provided, will prompt interactively)
        #[arg(long)]
        vm: Option<String>,
        /// Name of the HID device (if not provided, will prompt interactively)
        #[arg(long)]
        device: Option<String>,
        /// Do not append Enter after typing
        #[arg(long)]
        no_enter: bool,
    },
    /// Send a barcode scan to the VM via a hid-pos device (raw devices get the bytes as-is)
    Scan {
        /// Barcode payload
        data: String,
        /// Name of the VM (if not provided, will prompt interactively)
        #[arg(long)]
        vm: Option<String>,
        /// Name of the HID device (if not provided, will prompt interactively)
        #[arg(long)]
        device: Option<String>,
        /// AIM symbology identifier sent with the scan
        #[arg(long, default_value = "]Q1")]
        aim: String,
    },
}

// ============================================================
// Virtual storage types
// ============================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
struct VirtualDrive {
    name: String,
    size: String,
    created_at_secs: u64,
}

/// Represents a virtual disk attachment found in a VM's XML
#[derive(Debug, Clone)]
struct VirtualAttachment {
    source_file: String,
    target_dev: String,
}

// ============================================================
// HID device types
// ============================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
struct HidDevice {
    name: String,
    vid: String,
    pid: String,
    #[serde(default)]
    profile: HidProfile,
}

// ============================================================
// Unified device choice for interactive selection
// ============================================================

#[derive(Debug, Clone)]
enum DeviceChoice {
    RealUsb(UsbDevice),
    Storage(VirtualDrive, bool),
    Hid(HidDevice, bool),
    CreateNewStorage,
    CreateNewHid,
}

impl std::fmt::Display for DeviceChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DeviceChoice::RealUsb(dev) => {
                let id = style(format!("{}:{}", dev.vendor_id, dev.product_id)).cyan();
                let bus_info = style(format!("(Bus {} Device {})", dev.bus, dev.device)).dim();
                if dev.attached {
                    write!(
                        f,
                        "[USB]     {} - {} {} {}",
                        id,
                        dev.name,
                        bus_info,
                        style("[attached]").green()
                    )
                } else {
                    write!(f, "[USB]     {} - {} {}", id, dev.name, bus_info)
                }
            }
            DeviceChoice::Storage(drive, is_attached) => {
                if *is_attached {
                    write!(
                        f,
                        "[STORAGE] {} ({}) {}",
                        style(&drive.name).cyan(),
                        drive.size,
                        style("[attached]").green()
                    )
                } else {
                    write!(
                        f,
                        "[STORAGE] {} ({})",
                        style(&drive.name).cyan(),
                        drive.size
                    )
                }
            }
            DeviceChoice::Hid(device, is_attached) => {
                if *is_attached {
                    write!(
                        f,
                        "[HID]     {} ({}:{}, {}) {}",
                        style(&device.name).cyan(),
                        device.vid,
                        device.pid,
                        device.profile,
                        style("[attached]").green()
                    )
                } else {
                    write!(
                        f,
                        "[HID]     {} ({}:{}, {})",
                        style(&device.name).cyan(),
                        device.vid,
                        device.pid,
                        device.profile
                    )
                }
            }
            DeviceChoice::CreateNewStorage => {
                write!(f, "{}", style("+ Create new storage drive...").dim())
            }
            DeviceChoice::CreateNewHid => {
                write!(f, "{}", style("+ Create new HID device...").dim())
            }
        }
    }
}

// ============================================================
// Name sanitization
// ============================================================

/// Convert an arbitrary string into a valid device name (letters, digits, hyphens, underscores).
/// Invalid characters are replaced with hyphens; consecutive hyphens are collapsed; leading/trailing
/// hyphens are trimmed. Returns the original string unchanged if it is already valid.
fn sanitize_device_name(name: &str) -> String {
    let replaced: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();

    // Collapse consecutive hyphens
    let mut result = String::with_capacity(replaced.len());
    let mut prev_hyphen = false;
    for c in replaced.chars() {
        if c == '-' {
            if !prev_hyphen {
                result.push(c);
            }
            prev_hyphen = true;
        } else {
            result.push(c);
            prev_hyphen = false;
        }
    }

    result.trim_matches('-').to_string()
}

// ============================================================
// Core helpers
// ============================================================

/// The libvirt connection VMs are managed on.
///
/// Plain `virsh` defaults to `qemu:///session`, which has its own (usually
/// empty) set of domains, so VMs defined in the system instance are invisible.
/// Honor the standard libvirt environment variables when they are set,
/// otherwise connect to the system instance.
fn libvirt_uri() -> Option<String> {
    for var in ["VIRSH_DEFAULT_CONNECT_URI", "LIBVIRT_DEFAULT_URI"] {
        match std::env::var(var) {
            // Already set, so let virsh pick the URI up itself.
            Ok(uri) if !uri.trim().is_empty() => return None,
            _ => {}
        }
    }
    Some("qemu:///system".to_string())
}

fn run_command(args: &[&str]) -> Result<String> {
    if args.is_empty() {
        return Err(anyhow!("Command arguments cannot be empty"));
    }

    // Pin virsh to the right libvirt instance unless the caller already did.
    let mut argv: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    if args[0] == "virsh"
        && !args.iter().any(|a| *a == "-c" || *a == "--connect")
        && let Some(uri) = libvirt_uri()
    {
        argv.splice(1..1, ["--connect".to_string(), uri]);
    }

    let output = Command::new(&argv[0])
        .args(&argv[1..])
        .output()
        .context(format!("Failed to execute command: {}", argv.join(" ")))?;

    if !output.status.success() {
        return Err(anyhow!(
            "Command failed: {}\nError: {}",
            argv.join(" "),
            String::from_utf8_lossy(&output.stderr)
        ));
    }

    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

fn find_usb_device(vendor_id: &str, product_id: &str) -> Result<Option<(String, String)>> {
    let vendor_id = vendor_id.to_lowercase();
    let product_id = product_id.to_lowercase();
    Ok(get_all_usb_devices()?
        .into_iter()
        .find(|d| d.vendor_id == vendor_id && d.product_id == product_id)
        .map(|d| (d.bus, d.device)))
}

fn check_vm_running(vm_name: &str) -> Result<bool> {
    let output = run_command(&["virsh", "list", "--name"])?;
    Ok(output.lines().any(|line| line.trim() == vm_name))
}

fn get_attached_devices(vm_name: &str) -> Result<Vec<(String, String)>> {
    let output = match run_command(&["virsh", "dumpxml", vm_name]) {
        Ok(o) => o,
        Err(_) => return Ok(vec![]),
    };

    let mut devices = Vec::new();
    let mut in_hostdev = false;
    let mut current_vendor: Option<String> = None;
    let mut current_product: Option<String> = None;

    for line in output.lines() {
        let trimmed = line.trim();

        if trimmed.contains("<hostdev") && trimmed.contains("usb") {
            in_hostdev = true;
        } else if trimmed.contains("</hostdev>") {
            if in_hostdev && let (Some(vendor), Some(product)) = (&current_vendor, &current_product)
            {
                devices.push((vendor.clone(), product.clone()));
            }
            in_hostdev = false;
            current_vendor = None;
            current_product = None;
        } else if in_hostdev {
            if trimmed.contains("<vendor id=")
                && let Some(id) = extract_id(trimmed)
            {
                current_vendor = Some(id);
            } else if trimmed.contains("<product id=")
                && let Some(id) = extract_id(trimmed)
            {
                current_product = Some(id);
            }
        }
    }

    Ok(devices)
}

fn extract_id(line: &str) -> Option<String> {
    line.split('\'')
        .nth(1)
        .map(|s| s.trim_start_matches("0x").to_string())
}

/// Extract an XML attribute value from a line, e.g. file='/path/to/file' → "/path/to/file"
fn extract_attr_value(line: &str, attr: &str) -> Option<String> {
    let needle = format!("{}='", attr);
    let start = line.find(&needle)? + needle.len();
    let rest = &line[start..];
    let end = rest.find('\'')?;
    Some(rest[..end].to_string())
}

fn is_device_attached(vm_name: &str, vendor_id: &str, product_id: &str) -> Result<bool> {
    let devices = get_attached_devices(vm_name)?;
    Ok(devices
        .iter()
        .any(|(v, p)| v == vendor_id && p == product_id))
}

// ============================================================
// Real USB attach / detach / status
// ============================================================

fn attach_device(vm_name: &str, vendor_id: &str, product_id: &str) -> Result<()> {
    if !check_vm_running(vm_name)? {
        return Err(anyhow!("VM '{}' is not running", vm_name));
    }

    if is_device_attached(vm_name, vendor_id, product_id)? {
        // The virsh record may be stale (e.g. device was unplugged and
        // reconnected). Detach first so we can do a clean re-attach.
        println!(
            "{} Device already registered with virsh; re-attaching to refresh…",
            style("!").yellow().bold()
        );
        let stale_xml = format!(
            r#"<hostdev mode='subsystem' type='usb' managed='yes'>
  <source>
    <vendor id='0x{vendor_id}'/>
    <product id='0x{product_id}'/>
  </source>
</hostdev>
"#
        );
        let temp_file = "/tmp/virsh-usb-detach-stale.xml";
        if fs::write(temp_file, &stale_xml).is_ok() {
            let _ = run_command(&["virsh", "detach-device", vm_name, temp_file, "--live"]);
            let _ = fs::remove_file(temp_file);
        }
    }

    let all_devices = get_all_usb_devices()?;
    let device = all_devices
        .iter()
        .find(|d| d.vendor_id == vendor_id && d.product_id == product_id)
        .ok_or_else(|| {
            anyhow!(
                "USB device {}:{} not found\nMake sure the USB device is connected",
                vendor_id,
                product_id
            )
        })?;

    let xml_content = format!(
        r#"<hostdev mode='subsystem' type='usb' managed='yes'>
  <source>
    <vendor id='0x{vendor_id}'/>
    <product id='0x{product_id}'/>
  </source>
</hostdev>
"#
    );

    let temp_file = "/tmp/virsh-usb-attach.xml";
    fs::write(temp_file, &xml_content).context("Failed to write temporary XML file")?;

    let result = run_command(&["virsh", "attach-device", vm_name, temp_file, "--live"]);
    let _ = fs::remove_file(temp_file);
    result?;

    println!(
        "{} Successfully attached {} {} to {}",
        style("✓").green().bold(),
        style(&device.name).cyan(),
        style(format!("({}:{})", vendor_id, product_id)).dim(),
        style(vm_name).yellow()
    );

    Ok(())
}

fn detach_device(vm_name: &str, vendor_id: &str, product_id: &str) -> Result<()> {
    if !check_vm_running(vm_name)? {
        return Err(anyhow!("VM '{}' is not running", vm_name));
    }

    if !is_device_attached(vm_name, vendor_id, product_id)? {
        println!("Device is not attached to {}", vm_name);
        return Ok(());
    }

    let all_devices = get_all_usb_devices()?;
    let device_name = all_devices
        .iter()
        .find(|d| d.vendor_id == vendor_id && d.product_id == product_id)
        .map(|d| d.name.clone())
        .unwrap_or_else(|| "Unknown Device".to_string());

    let xml_content = format!(
        r#"<hostdev mode='subsystem' type='usb' managed='yes'>
  <source>
    <vendor id='0x{vendor_id}'/>
    <product id='0x{product_id}'/>
  </source>
</hostdev>
"#
    );

    let temp_file = "/tmp/virsh-usb-detach.xml";
    fs::write(temp_file, &xml_content).context("Failed to write temporary XML file")?;

    let result = run_command(&["virsh", "detach-device", vm_name, temp_file, "--live"]);
    let _ = fs::remove_file(temp_file);
    result?;

    println!(
        "{} Successfully detached {} {} from {}",
        style("✓").green().bold(),
        style(&device_name).cyan(),
        style(format!("({}:{})", vendor_id, product_id)).dim(),
        style(vm_name).yellow()
    );

    Ok(())
}

fn show_status(vm_name: &str, vendor_id: &str, product_id: &str) -> Result<()> {
    let vm_running = check_vm_running(vm_name)?;
    println!(
        "{} VM ({}): {}",
        style("🖥").cyan(),
        style(vm_name).yellow(),
        if vm_running {
            style("Running").green()
        } else {
            style("Not running").red()
        }
    );

    let all_devices = get_all_usb_devices().unwrap_or_default();
    let device_name = all_devices
        .iter()
        .find(|d| d.vendor_id == vendor_id && d.product_id == product_id)
        .map(|d| d.name.clone())
        .unwrap_or_else(|| "Unknown Device".to_string());

    if let Some((bus, device)) = find_usb_device(vendor_id, product_id)? {
        println!(
            "{} {} {}: {} (Bus {} Device {})",
            style("🔌").cyan(),
            style(&device_name).cyan(),
            style(format!("({}:{})", vendor_id, product_id)).dim(),
            style("Connected").green(),
            bus,
            device
        );
    } else {
        println!(
            "{} {} {}: {}",
            style("🔌").cyan(),
            style(&device_name).cyan(),
            style(format!("({}:{})", vendor_id, product_id)).dim(),
            style("Not found").red()
        );
    }

    if vm_running {
        let attached = is_device_attached(vm_name, vendor_id, product_id)?;
        println!(
            "{} Attachment Status: {}",
            style("🔗").cyan(),
            if attached {
                style("Attached to VM").green()
            } else {
                style("Not attached to VM").yellow()
            }
        );
    }

    Ok(())
}

// ============================================================
// Config / persistence helpers
// ============================================================

fn get_config_file() -> Result<PathBuf> {
    let proj_dirs = ProjectDirs::from("", "", "virsh-usb")
        .ok_or_else(|| anyhow!("Could not determine config directory"))?;
    let config_dir = proj_dirs.config_dir();
    fs::create_dir_all(config_dir)?;
    Ok(config_dir.join("last_vm"))
}

fn save_last_vm(vm: &str) -> Result<()> {
    let config_file = get_config_file()?;
    fs::write(config_file, vm)?;
    Ok(())
}

fn load_last_vm() -> Option<String> {
    let config_file = get_config_file().ok()?;
    fs::read_to_string(config_file).ok()
}

fn get_data_dir() -> Result<PathBuf> {
    let proj_dirs = ProjectDirs::from("", "", "virsh-usb")
        .ok_or_else(|| anyhow!("Could not determine data directory"))?;
    let data_dir = proj_dirs.data_dir().to_path_buf();
    fs::create_dir_all(&data_dir)?;
    Ok(data_dir)
}

fn get_drives_file() -> Result<PathBuf> {
    Ok(get_data_dir()?.join("drives.json"))
}

fn load_virtual_drives() -> Result<Vec<VirtualDrive>> {
    let path = get_drives_file()?;
    if !path.exists() {
        return Ok(vec![]);
    }
    let content =
        fs::read_to_string(&path).context(format!("Failed to read {}", path.display()))?;
    serde_json::from_str(&content).context(format!(
        "Failed to parse drives.json. The file may be corrupted. You can delete it at: {}",
        path.display()
    ))
}

fn save_virtual_drives(drives: &[VirtualDrive]) -> Result<()> {
    let path = get_drives_file()?;
    let content = serde_json::to_string_pretty(drives)?;
    fs::write(path, content)?;
    Ok(())
}

fn get_hid_devices_file() -> Result<PathBuf> {
    Ok(get_data_dir()?.join("hid-devices.json"))
}

fn load_hid_devices() -> Result<Vec<HidDevice>> {
    let path = get_hid_devices_file()?;
    if !path.exists() {
        return Ok(vec![]);
    }
    let content =
        fs::read_to_string(&path).context(format!("Failed to read {}", path.display()))?;
    serde_json::from_str(&content).context(format!(
        "Failed to parse hid-devices.json. The file may be corrupted. You can delete it at: {}",
        path.display()
    ))
}

fn save_hid_devices(devices: &[HidDevice]) -> Result<()> {
    let path = get_hid_devices_file()?;
    let content = serde_json::to_string_pretty(devices)?;
    fs::write(path, content)?;
    Ok(())
}

/// Ask libvirt for the absolute path of a volume in the default pool.
fn get_vol_path(name: &str) -> Result<String> {
    let vol_name = format!("{}.qcow2", name);
    let output = run_command(&["virsh", "vol-path", &vol_name, "--pool", "default"])?;
    Ok(output.trim().to_string())
}

/// Per-session directory for daemon state; short enough for a Unix socket path.
fn get_runtime_dir() -> Result<PathBuf> {
    let proj_dirs = ProjectDirs::from("", "", "virsh-usb")
        .ok_or_else(|| anyhow!("Could not determine runtime directory"))?;
    let Some(runtime_dir) = proj_dirs.runtime_dir() else {
        return get_data_dir();
    };
    fs::create_dir_all(runtime_dir)?;
    Ok(runtime_dir.to_path_buf())
}

// HID daemon state file helpers
fn hid_pid_file(name: &str) -> Result<PathBuf> {
    Ok(get_runtime_dir()?.join(format!("hid-{}.pid", name)))
}

fn hid_port_file(name: &str) -> Result<PathBuf> {
    Ok(get_runtime_dir()?.join(format!("hid-{}.port", name)))
}

fn hid_sock_file(name: &str) -> Result<PathBuf> {
    Ok(get_runtime_dir()?.join(format!("hid-{}.sock", name)))
}

fn hid_vhci_port_file(name: &str) -> Result<PathBuf> {
    Ok(get_runtime_dir()?.join(format!("hid-{}.vhci-port", name)))
}

// ============================================================
// VM listing / selection
// ============================================================

fn get_all_vms() -> Result<Vec<String>> {
    let output = run_command(&["virsh", "list", "--all", "--name"])?;
    Ok(output
        .lines()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect())
}

fn select_vm() -> Result<String> {
    let vms = get_all_vms()?;

    if vms.is_empty() {
        let uri = run_command(&["virsh", "uri"])
            .map(|u| u.trim().to_string())
            .unwrap_or_else(|_| "the current libvirt connection".to_string());
        return Err(anyhow!(
            "No VMs found on {}. Set VIRSH_DEFAULT_CONNECT_URI to use a different libvirt connection.",
            uri
        ));
    }

    let last_vm = load_last_vm();
    let default_index = last_vm
        .as_ref()
        .and_then(|vm| vms.iter().position(|v| v == vm))
        .unwrap_or(0);

    let selection = Select::new(&format!("{} Select a VM", style("🖥").cyan()), vms.clone())
        .with_starting_cursor(default_index)
        .prompt()
        .context("Failed to select VM")?;

    Ok(selection)
}

// ============================================================
// Real USB device listing
// ============================================================

#[derive(Debug, Clone)]
struct UsbDevice {
    bus: String,
    device: String,
    vendor_id: String,
    product_id: String,
    name: String,
    attached: bool,
}

const SYSFS_USB_DEVICES: &str = "/sys/bus/usb/devices";

/// Read a single sysfs attribute, trimming the trailing newline.
fn read_sysfs_attr(dir: &Path, attr: &str) -> Option<String> {
    fs::read_to_string(dir.join(attr))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Enumerate USB devices on the host by reading sysfs directly.
///
/// This avoids a runtime dependency on `lsusb` (the `usbutils` package),
/// which is not installed by default on some distributions such as NixOS.
/// Bus and device numbers are zero-padded to three digits to match the
/// `lsusb` / `/dev/bus/usb/BBB/DDD` convention the rest of the code expects.
fn get_all_usb_devices() -> Result<Vec<UsbDevice>> {
    let entries = fs::read_dir(SYSFS_USB_DEVICES)
        .with_context(|| format!("Failed to read {}", SYSFS_USB_DEVICES))?;

    let mut devices = Vec::new();
    let mut lsusb_names: Option<HashMap<(String, String), String>> = None;

    for entry in entries.flatten() {
        let dir = entry.path();
        let file_name = entry.file_name();
        let entry_name = file_name.to_string_lossy();

        // Interface entries look like "1-1.2:1.0"; devices have no colon.
        if entry_name.contains(':') {
            continue;
        }

        let (Some(busnum), Some(devnum), Some(vendor_id), Some(product_id)) = (
            read_sysfs_attr(&dir, "busnum"),
            read_sysfs_attr(&dir, "devnum"),
            read_sysfs_attr(&dir, "idVendor"),
            read_sysfs_attr(&dir, "idProduct"),
        ) else {
            continue;
        };
        let (Ok(busnum), Ok(devnum)) = (busnum.parse::<u32>(), devnum.parse::<u32>()) else {
            continue;
        };
        let vendor_id = vendor_id.to_lowercase();
        let product_id = product_id.to_lowercase();

        let manufacturer = read_sysfs_attr(&dir, "manufacturer");
        let product = read_sysfs_attr(&dir, "product");
        let mut name = match (manufacturer, product) {
            (Some(m), Some(p)) if p.to_lowercase().starts_with(&m.to_lowercase()) => p,
            (Some(m), Some(p)) => format!("{} {}", m, p),
            (Some(m), None) => m,
            (None, Some(p)) => p,
            (None, None) => String::new(),
        };

        // Devices without string descriptors (the Fujitsu fi-8170 scanner,
        // for one): ask systemd's hardware database via `udevadm`, which is
        // on every systemd host, then the usb.ids database via `lsusb` when
        // it happens to be installed.
        if name.is_empty() {
            name = hwdb_name(&dir).unwrap_or_default();
        }
        if name.is_empty() {
            let names = lsusb_names.get_or_insert_with(lsusb_name_table);
            name = names
                .get(&(vendor_id.clone(), product_id.clone()))
                .cloned()
                .unwrap_or_else(|| "Unknown device".to_string());
        }

        devices.push(UsbDevice {
            bus: format!("{:03}", busnum),
            device: format!("{:03}", devnum),
            vendor_id,
            product_id,
            name,
            attached: false,
        });
    }

    devices.sort_by(|a, b| (&a.bus, &a.device).cmp(&(&b.bus, &b.device)));
    Ok(devices)
}

/// Vendor and model of a USB device from systemd's hardware database
/// (`ID_VENDOR_FROM_DATABASE` / `ID_MODEL_FROM_DATABASE`), or None when
/// `udevadm` is unavailable or the database does not know the device.
fn hwdb_name(sysfs_dir: &Path) -> Option<String> {
    let output = Command::new("udevadm")
        .args(["info", "--query=property", "--path"])
        .arg(sysfs_dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut vendor = None;
    let mut model = None;
    for line in stdout.lines() {
        if let Some(v) = line.strip_prefix("ID_VENDOR_FROM_DATABASE=") {
            vendor = Some(v.trim());
        } else if let Some(m) = line.strip_prefix("ID_MODEL_FROM_DATABASE=") {
            model = Some(m.trim());
        }
    }
    let name = match (vendor, model) {
        (Some(v), Some(m)) => format!("{} {}", v, m),
        (Some(v), None) => v.to_string(),
        (None, Some(m)) => m.to_string(),
        (None, None) => return None,
    };
    Some(name).filter(|n| !n.is_empty())
}

/// Map of (vendor_id, product_id) -> descriptive name from `lsusb`, or an
/// empty map when `lsusb` is not installed.
fn lsusb_name_table() -> HashMap<(String, String), String> {
    let mut table = HashMap::new();
    let Ok(output) = run_command(&["lsusb"]) else {
        return table;
    };
    for line in output.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 7 {
            continue;
        }
        if let Some((vid, pid)) = parts[5].split_once(':') {
            table.insert(
                (vid.to_lowercase(), pid.to_lowercase()),
                parts[6..].join(" "),
            );
        }
    }
    table
}

fn find_device_by_name(
    name: &str,
    vm_name: Option<&str>,
    filter_attached: bool,
) -> Result<(String, String)> {
    let mut devices = get_all_usb_devices()?;

    let attached_devices = if let Some(vm) = vm_name {
        get_attached_devices(vm).unwrap_or_default()
    } else {
        vec![]
    };

    for device in &mut devices {
        device.attached = attached_devices
            .iter()
            .any(|(v, p)| v == &device.vendor_id && p == &device.product_id);
    }

    if filter_attached {
        devices.retain(|d| d.attached);
    }

    let name_lower = name.to_lowercase();
    let matches: Vec<_> = devices
        .iter()
        .filter(|d| d.name.to_lowercase().contains(&name_lower))
        .collect();

    match matches.len() {
        0 => Err(anyhow!("No USB device found matching name: '{}'", name)),
        1 => Ok((matches[0].vendor_id.clone(), matches[0].product_id.clone())),
        _ => {
            let device_strings: Vec<String> = matches
                .iter()
                .map(|d| {
                    format!(
                        "{}:{} - {} (Bus {} Device {})",
                        d.vendor_id, d.product_id, d.name, d.bus, d.device
                    )
                })
                .collect();
            let selection = Select::new(
                &format!(
                    "{} Multiple devices match '{}'. Select one",
                    style("🔌").cyan(),
                    name
                ),
                device_strings.clone(),
            )
            .with_starting_cursor(0)
            .prompt()
            .context("Failed to select USB device")?;

            let idx = device_strings
                .iter()
                .position(|s| s == &selection)
                .ok_or_else(|| anyhow!("Selected device not found"))?;

            Ok((
                matches[idx].vendor_id.clone(),
                matches[idx].product_id.clone(),
            ))
        }
    }
}

// ============================================================
// Virtual storage attachment helpers
// ============================================================

fn get_attached_virtual_devices(vm_name: &str) -> Result<Vec<VirtualAttachment>> {
    let output = match run_command(&["virsh", "dumpxml", vm_name]) {
        Ok(o) => o,
        Err(_) => return Ok(vec![]),
    };

    let mut attachments = Vec::new();
    let mut in_disk = false;
    let mut current_source: Option<String> = None;
    let mut current_target: Option<String> = None;
    let mut current_is_usb = false;

    for line in output.lines() {
        let trimmed = line.trim();

        if trimmed.starts_with("<disk")
            && trimmed.contains("type='file'")
            && trimmed.contains("device='disk'")
        {
            in_disk = true;
            current_source = None;
            current_target = None;
            current_is_usb = false;
        } else if trimmed == "</disk>" {
            if in_disk
                && current_is_usb
                && let (Some(src), Some(tgt)) = (current_source.take(), current_target.take())
            {
                attachments.push(VirtualAttachment {
                    source_file: src,
                    target_dev: tgt,
                });
            }
            in_disk = false;
            current_source = None;
            current_target = None;
            current_is_usb = false;
        } else if in_disk {
            if trimmed.contains("<source file=") {
                current_source = extract_attr_value(trimmed, "file");
            }
            if trimmed.contains("<target") && trimmed.contains("bus='usb'") {
                current_is_usb = true;
                current_target = extract_attr_value(trimmed, "dev");
            }
        }
    }

    Ok(attachments)
}

fn is_virtual_drive_attached(vm_name: &str, drive: &VirtualDrive) -> Result<bool> {
    let image_path_str = get_vol_path(&drive.name)?;
    let attachments = get_attached_virtual_devices(vm_name)?;
    Ok(attachments.iter().any(|a| a.source_file == image_path_str))
}

/// Find the next available sd* target device name for USB disks in a VM.
fn get_next_target_dev(vm_name: &str) -> Result<String> {
    let output = run_command(&["virsh", "dumpxml", vm_name]).unwrap_or_default();

    let used: std::collections::HashSet<String> = output
        .lines()
        .map(str::trim)
        .filter(|l| l.contains("<target") && l.contains("dev="))
        .filter_map(|l| extract_attr_value(l, "dev"))
        .collect();

    for c in b'a'..=b'z' {
        let name = format!("sd{}", c as char);
        if !used.contains(&name) {
            return Ok(name);
        }
    }

    Err(anyhow!(
        "No available USB disk target devices (all sda-sdz are in use)"
    ))
}

// ============================================================
// Virtual storage lifecycle
// ============================================================

fn create_virtual_drive(name: &str, size: &str) -> Result<()> {
    if name.is_empty() {
        return Err(anyhow!("Drive name cannot be empty"));
    }
    let name = sanitize_device_name(name);
    if name.is_empty() {
        return Err(anyhow!("Drive name is empty after sanitization"));
    }
    let name = name.as_str();

    let mut drives = load_virtual_drives()?;
    if drives.iter().any(|d| d.name == name) {
        return Err(anyhow!("A storage drive named '{}' already exists", name));
    }
    let hid_devices = load_hid_devices()?;
    if hid_devices.iter().any(|d| d.name == name) {
        return Err(anyhow!(
            "An HID device named '{}' already exists. Device names must be unique across all types.",
            name
        ));
    }

    let vol_name = format!("{}.qcow2", name);
    run_command(&[
        "virsh",
        "vol-create-as",
        "default",
        &vol_name,
        size,
        "--format",
        "qcow2",
    ])?;

    let created_at_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    drives.push(VirtualDrive {
        name: name.to_string(),
        size: size.to_string(),
        created_at_secs,
    });
    save_virtual_drives(&drives)?;

    println!(
        "{} Created storage drive {} ({}) at /var/lib/libvirt/images/{}",
        style("✓").green().bold(),
        style(name).cyan(),
        size,
        vol_name
    );

    Ok(())
}

fn delete_virtual_drive(name: &str) -> Result<()> {
    let mut drives = load_virtual_drives()?;
    let idx = drives
        .iter()
        .position(|d| d.name == name)
        .ok_or_else(|| anyhow!("No storage drive named '{}'", name))?;

    let running_vms = run_command(&["virsh", "list", "--name"]).unwrap_or_default();
    let drive = &drives[idx];
    for vm in running_vms.lines().map(str::trim).filter(|s| !s.is_empty()) {
        if is_virtual_drive_attached(vm, drive)? {
            return Err(anyhow!(
                "Storage drive '{}' is currently attached to VM '{}'. Detach it first.",
                name,
                vm
            ));
        }
    }

    let vol_name = format!("{}.qcow2", name);
    match run_command(&["virsh", "vol-delete", &vol_name, "--pool", "default"]) {
        Ok(_) => {}
        Err(e) => eprintln!("Warning: could not delete volume: {}", e),
    }

    drives.remove(idx);
    save_virtual_drives(&drives)?;

    println!(
        "{} Deleted storage drive {}",
        style("✓").green().bold(),
        style(name).cyan()
    );

    Ok(())
}

fn list_virtual_drives() -> Result<()> {
    let drives = load_virtual_drives()?;

    if drives.is_empty() {
        println!("No storage drives found. Create one with:");
        println!("  virsh-usb storage create <name>");
        return Ok(());
    }

    let running_vms: Vec<String> = run_command(&["virsh", "list", "--name"])
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect();

    let mut attachment_map: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    for vm in &running_vms {
        if let Ok(attachments) = get_attached_virtual_devices(vm) {
            for a in attachments {
                attachment_map.insert(a.source_file, vm.clone());
            }
        }
    }

    println!("Virtual USB Storage Drives:");
    println!();

    for drive in &drives {
        match get_vol_path(&drive.name) {
            Ok(image_path_str) => {
                let status = if let Some(vm) = attachment_map.get(&image_path_str) {
                    style(format!("attached to: {}", vm)).green().to_string()
                } else {
                    style("not attached").dim().to_string()
                };
                println!(
                    "  {:<20} {:<6} {}",
                    style(&drive.name).cyan(),
                    drive.size,
                    status,
                );
                println!("  {}", style(&image_path_str).dim());
            }
            Err(_) => {
                println!(
                    "  {:<20} {:<6} {}",
                    style(&drive.name).cyan(),
                    drive.size,
                    style("[image missing]").red(),
                );
            }
        }
        println!();
    }

    Ok(())
}

fn attach_virtual_drive(vm_name: &str, drive_name: &str) -> Result<()> {
    let drives = load_virtual_drives()?;
    let drive = drives
        .iter()
        .find(|d| d.name == drive_name)
        .ok_or_else(|| anyhow!("No storage drive named '{}'", drive_name))?;

    if !check_vm_running(vm_name)? {
        return Err(anyhow!("VM '{}' is not running", vm_name));
    }

    if is_virtual_drive_attached(vm_name, drive)? {
        println!(
            "Storage drive '{}' is already attached to {}",
            drive_name, vm_name
        );
        return Ok(());
    }

    let image_path_str = get_vol_path(drive_name).with_context(|| {
        format!(
            "Storage drive '{}' not found in libvirt storage pool. Try: virsh vol-list default",
            drive_name
        )
    })?;
    let target_dev = get_next_target_dev(vm_name)?;

    let xml_content = format!(
        "<disk type='file' device='disk'>\n  <driver name='qemu' type='qcow2'/>\n  <source file='{}'/>\n  <target dev='{}' bus='usb'/>\n</disk>\n",
        image_path_str, target_dev
    );

    let temp_file = "/tmp/virsh-usb-storage-attach.xml";
    fs::write(temp_file, &xml_content).context("Failed to write temporary XML file")?;

    let result = run_command(&["virsh", "attach-device", vm_name, temp_file, "--live"]);
    let _ = fs::remove_file(temp_file);
    result?;

    println!(
        "{} Successfully attached storage drive {} to {}",
        style("✓").green().bold(),
        style(drive_name).cyan(),
        style(vm_name).yellow()
    );

    Ok(())
}

fn detach_virtual_drive(vm_name: &str, drive_name: &str) -> Result<()> {
    let drives = load_virtual_drives()?;
    drives
        .iter()
        .find(|d| d.name == drive_name)
        .ok_or_else(|| anyhow!("No storage drive named '{}'", drive_name))?;

    if !check_vm_running(vm_name)? {
        return Err(anyhow!("VM '{}' is not running", vm_name));
    }

    let image_path_str = get_vol_path(drive_name).with_context(|| {
        format!(
            "Storage drive '{}' not found in libvirt storage pool. Try: virsh vol-list default",
            drive_name
        )
    })?;

    let attachments = get_attached_virtual_devices(vm_name)?;
    let attachment = attachments
        .iter()
        .find(|a| a.source_file == image_path_str)
        .ok_or_else(|| {
            anyhow!(
                "Storage drive '{}' is not attached to VM '{}'",
                drive_name,
                vm_name
            )
        })?;

    let xml_content = format!(
        "<disk type='file' device='disk'>\n  <driver name='qemu' type='qcow2'/>\n  <source file='{}'/>\n  <target dev='{}' bus='usb'/>\n</disk>\n",
        image_path_str, attachment.target_dev
    );

    let temp_file = "/tmp/virsh-usb-storage-detach.xml";
    fs::write(temp_file, &xml_content).context("Failed to write temporary XML file")?;

    let result = run_command(&["virsh", "detach-device", vm_name, temp_file, "--live"]);
    let _ = fs::remove_file(temp_file);
    result?;

    println!(
        "{} Successfully detached storage drive {} from {}",
        style("✓").green().bold(),
        style(drive_name).cyan(),
        style(vm_name).yellow()
    );

    Ok(())
}

fn show_virtual_status(vm_name: &str, drive_name: &str) -> Result<()> {
    let drives = load_virtual_drives()?;
    let drive = drives
        .iter()
        .find(|d| d.name == drive_name)
        .ok_or_else(|| anyhow!("No storage drive named '{}'", drive_name))?;

    let vm_running = check_vm_running(vm_name)?;
    println!(
        "{} VM ({}): {}",
        style("🖥").cyan(),
        style(vm_name).yellow(),
        if vm_running {
            style("Running").green()
        } else {
            style("Not running").red()
        }
    );

    match get_vol_path(drive_name) {
        Ok(image_path_str) => println!(
            "{} Storage Drive ({}): {} at {}",
            style("💾").cyan(),
            style(drive_name).cyan(),
            style(&drive.size).green(),
            style(&image_path_str).dim()
        ),
        Err(_) => println!(
            "{} Storage Drive ({}): {}",
            style("💾").cyan(),
            style(drive_name).cyan(),
            style("Image missing from storage pool").red()
        ),
    }

    if vm_running {
        let attached = is_virtual_drive_attached(vm_name, drive)?;
        println!(
            "{} Attachment Status: {}",
            style("🔗").cyan(),
            if attached {
                style("Attached to VM").green()
            } else {
                style("Not attached to VM").yellow()
            }
        );
    }

    Ok(())
}

// ============================================================
// USB/IP HID daemon infrastructure
// ============================================================

// USB/IP protocol constants
const USBIP_VERSION: u16 = 0x0111;
const OP_REQ_DEVLIST: u16 = 0x8005;
const OP_REP_DEVLIST: u16 = 0x0005;
const OP_REQ_IMPORT: u16 = 0x8003;
const OP_REP_IMPORT: u16 = 0x0003;
const USBIP_CMD_SUBMIT: u32 = 0x00000001;
const USBIP_CMD_UNLINK: u32 = 0x00000002;
const USBIP_RET_SUBMIT: u32 = 0x00000003;
const USBIP_RET_UNLINK: u32 = 0x00000004;
const USBIP_DIR_OUT: u32 = 0;

// Virtual device bus/device numbers
const HID_BUSNUM: u32 = 1;
const HID_DEVNUM: u32 = 1;
const HID_BUSID: &str = "1-1";
const HID_SPEED: u32 = 2; // USB_SPEED_FULL

/// Strip optional `0x`/`0X` prefix and lowercase.
fn normalize_hex_id(s: &str) -> String {
    s.to_lowercase().trim_start_matches("0x").to_string()
}

fn is_hid_daemon_running(name: &str) -> bool {
    let Ok(pid_file) = hid_pid_file(name) else {
        return false;
    };
    let Ok(content) = fs::read_to_string(pid_file) else {
        return false;
    };
    let Ok(pid) = content.trim().parse::<u32>() else {
        return false;
    };
    PathBuf::from(format!("/proc/{}", pid)).exists()
}

fn read_hid_port(name: &str) -> Result<u16> {
    let port_file = hid_port_file(name)?;
    let content = fs::read_to_string(&port_file)
        .context("Daemon port file not found — daemon not running?")?;
    content
        .trim()
        .parse::<u16>()
        .context("Invalid port in daemon port file")
}

fn cleanup_hid_state_files(name: &str) {
    let _ = hid_pid_file(name).map(fs::remove_file);
    let _ = hid_port_file(name).map(fs::remove_file);
    let _ = hid_sock_file(name).map(fs::remove_file);
    let _ = hid_vhci_port_file(name).map(fs::remove_file);
}

fn stop_hid_daemon(name: &str) {
    if let Ok(pid_file) = hid_pid_file(name)
        && let Ok(content) = fs::read_to_string(&pid_file)
        && let Ok(pid) = content.trim().parse::<u32>()
    {
        let _ = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status();
    }
    cleanup_hid_state_files(name);
}

/// Build a 18-byte USB device descriptor.
fn build_device_descriptor(vid: u16, pid: u16) -> Vec<u8> {
    let mut d = vec![
        18u8, // bLength
        0x01, // bDescriptorType = DEVICE
        0x00, 0x02, // bcdUSB = 2.00 (LE)
        0x00, // bDeviceClass
        0x00, // bDeviceSubClass
        0x00, // bDeviceProtocol
        64,   // bMaxPacketSize0
    ];
    d.extend_from_slice(&vid.to_le_bytes());
    d.extend_from_slice(&pid.to_le_bytes());
    d.extend_from_slice(&0x0100u16.to_le_bytes()); // bcdDevice
    d.push(1); // iManufacturer
    d.push(2); // iProduct
    d.push(0); // iSerialNumber
    d.push(1); // bNumConfigurations
    d
}

fn build_lang_id_descriptor() -> Vec<u8> {
    vec![4, 0x03, 0x09, 0x04] // English US
}

fn build_string_descriptor(s: &str) -> Vec<u8> {
    let utf16: Vec<u16> = s.encode_utf16().collect();
    let len = 2 + utf16.len() * 2;
    let mut d = vec![len as u8, 0x03];
    for c in utf16 {
        d.extend_from_slice(&c.to_le_bytes());
    }
    d
}

/// Handle a USB control request. Returns response bytes for IN requests, empty vec for OUT ACKs.
/// The device a HID daemon serves.
struct EmulatedDevice {
    vid: u16,
    pid: u16,
    name: String,
    profile: HidProfile,
}

/// Handle a USB control request. Returns response bytes for IN requests, empty vec for OUT ACKs.
fn handle_control_request(setup: &[u8; 8], data_out: &[u8], dev: &EmulatedDevice) -> Vec<u8> {
    let bm_request_type = setup[0];
    let b_request = setup[1];
    let w_value = u16::from_le_bytes([setup[2], setup[3]]);
    let w_length = u16::from_le_bytes([setup[6], setup[7]]) as usize;

    let direction_in = (bm_request_type & 0x80) != 0;
    let req_type = (bm_request_type >> 5) & 0x03; // 0=standard, 1=class, 2=vendor

    if direction_in {
        match (req_type, b_request) {
            // GET_DESCRIPTOR
            (0, 0x06) => {
                let desc_type = (w_value >> 8) as u8;
                let desc_index = (w_value & 0xFF) as u8;
                let data: Vec<u8> = match desc_type {
                    0x01 => build_device_descriptor(dev.vid, dev.pid),
                    0x02 => dev.profile.config_descriptor(),
                    0x03 => match desc_index {
                        0 => build_lang_id_descriptor(),
                        1 => build_string_descriptor("virsh-usb"),
                        2 => build_string_descriptor(&dev.name),
                        _ => return vec![],
                    },
                    0x22 => dev.profile.report_descriptor().to_vec(),
                    _ => return vec![],
                };
                let len = data.len().min(w_length);
                data[..len].to_vec()
            }
            // GET_CONFIGURATION (bConfigurationValue)
            (0, 0x08) => vec![1u8],
            // GET_REPORT (HID class): an all-zero report carrying the requested ID
            (1, 0x01) => {
                let mut report = vec![0u8; dev.profile.in_report_len().min(w_length)];
                let report_id = (w_value & 0xFF) as u8;
                if let Some(first) = report.first_mut()
                    && report_id != 0
                {
                    *first = report_id;
                }
                report
            }
            // GET_IDLE
            (1, 0x02) => vec![0u8; 1.min(w_length)],
            _ => vec![],
        }
    } else {
        // SET_REPORT carries host-to-device data; everything else (SET_ADDRESS,
        // SET_CONFIGURATION, SET_IDLE, SET_PROTOCOL, ...) is just ACKed.
        if req_type == 1 && b_request == 0x09 {
            eprintln!("SET_REPORT: {}", dev.profile.describe_output(data_out));
        }
        vec![]
    }
}

/// Clear the endpoint halt (EP_HALTED) flag for an endpoint on a USB device.
///
/// This calls USBDEVFS_CLEAR_HALT which sends a CLEAR_FEATURE(ENDPOINT_HALT)
/// control transfer to the device AND calls usb_reset_endpoint() in the kernel
/// to clear the endpoint's halt state bits.  This must be done before QEMU
/// claims the device so that its first INTERRUPT IN submission does not
/// encounter a stale EP_HALTED flag from the earlier host usbhid probe phase.
fn clear_ep_halt(bus: &str, dev: &str, endpoint: u32) {
    // USBDEVFS_CLEAR_HALT = _IOR('U', 21, unsigned int) = 0x80045515
    const USBDEVFS_CLEAR_HALT: libc::c_ulong = 0x80045515;
    let device_path = format!("/dev/bus/usb/{}/{}", bus, dev);
    let Ok(file) = std::fs::OpenOptions::new().write(true).open(&device_path) else {
        return;
    };
    unsafe {
        libc::ioctl(
            file.as_raw_fd(),
            USBDEVFS_CLEAR_HALT as _,
            &endpoint as *const u32,
        );
    }
}

/// Build the 312-byte USB/IP device info block (path + busid + fields).
fn usbip_device_info(vid: u16, pid: u16) -> Vec<u8> {
    let mut d = Vec::new();
    // path (256 bytes)
    let path = "/sys/devices/platform/vhci_hcd.0/usb1/1-1";
    let mut path_buf = [0u8; 256];
    let bytes = path.as_bytes();
    path_buf[..bytes.len().min(255)].copy_from_slice(&bytes[..bytes.len().min(255)]);
    d.extend_from_slice(&path_buf);
    // busid (32 bytes)
    let mut busid_buf = [0u8; 32];
    busid_buf[..HID_BUSID.len()].copy_from_slice(HID_BUSID.as_bytes());
    d.extend_from_slice(&busid_buf);
    d.extend_from_slice(&HID_BUSNUM.to_be_bytes());
    d.extend_from_slice(&HID_DEVNUM.to_be_bytes());
    d.extend_from_slice(&HID_SPEED.to_be_bytes());
    d.extend_from_slice(&vid.to_be_bytes());
    d.extend_from_slice(&pid.to_be_bytes());
    d.extend_from_slice(&0x0100u16.to_be_bytes()); // bcdDevice
    d.push(0x00); // bDeviceClass
    d.push(0x00); // bDeviceSubClass
    d.push(0x00); // bDeviceProtocol
    d.push(1); // bConfigurationValue
    d.push(1); // bNumConfigurations
    d.push(1); // bNumInterfaces
    d
}

fn send_devlist_reply(stream: &mut TcpStream, vid: u16, pid: u16) -> Result<()> {
    let mut buf = Vec::new();
    buf.extend_from_slice(&USBIP_VERSION.to_be_bytes());
    buf.extend_from_slice(&OP_REP_DEVLIST.to_be_bytes());
    buf.extend_from_slice(&0u32.to_be_bytes()); // status
    buf.extend_from_slice(&1u32.to_be_bytes()); // num_exported_devices
    buf.extend_from_slice(&usbip_device_info(vid, pid));
    // Interface info (1 interface × 4 bytes)
    buf.extend_from_slice(&[0x03, 0x00, 0x00, 0x00]); // class=HID, subclass=None, proto=None
    stream.write_all(&buf)?;
    Ok(())
}

fn send_import_reply(stream: &mut TcpStream, vid: u16, pid: u16) -> Result<()> {
    let mut buf = Vec::new();
    buf.extend_from_slice(&USBIP_VERSION.to_be_bytes());
    buf.extend_from_slice(&OP_REP_IMPORT.to_be_bytes());
    buf.extend_from_slice(&0u32.to_be_bytes()); // status
    buf.extend_from_slice(&usbip_device_info(vid, pid));
    stream.write_all(&buf)?;
    Ok(())
}

/// A parsed 48-byte USB/IP command header.
struct UsbipHeader {
    command: u32,
    seqnum: u32,
    devid: u32,
    direction: u32,
    ep: u32,
    /// `transfer_buffer_length` for CMD_SUBMIT, the seqnum to cancel for CMD_UNLINK.
    arg: u32,
    setup: [u8; 8],
}

fn read_usbip_header(stream: &mut TcpStream) -> Option<UsbipHeader> {
    let mut hdr = [0u8; 48];
    stream.read_exact(&mut hdr).ok()?;
    let word = |i: usize| u32::from_be_bytes(hdr[i..i + 4].try_into().unwrap());
    Some(UsbipHeader {
        command: word(0),
        seqnum: word(4),
        devid: word(8),
        direction: word(12),
        ep: word(16),
        arg: if word(0) == USBIP_CMD_UNLINK {
            word(20)
        } else {
            word(24)
        },
        setup: hdr[40..48].try_into().unwrap(),
    })
}

/// Reply to a CMD_SUBMIT. `data` is the IN payload (empty for OUT); `actual_length`
/// is how many bytes were transferred in either direction.
fn send_ret_submit(
    stream: &mut TcpStream,
    req: &UsbipHeader,
    data: &[u8],
    actual_length: usize,
) -> bool {
    let mut ret = Vec::with_capacity(48 + data.len());
    ret.extend_from_slice(&USBIP_RET_SUBMIT.to_be_bytes());
    ret.extend_from_slice(&req.seqnum.to_be_bytes());
    ret.extend_from_slice(&req.devid.to_be_bytes());
    ret.extend_from_slice(&req.direction.to_be_bytes());
    ret.extend_from_slice(&req.ep.to_be_bytes());
    ret.extend_from_slice(&0u32.to_be_bytes()); // status
    ret.extend_from_slice(&(actual_length as u32).to_be_bytes());
    ret.extend_from_slice(&0u32.to_be_bytes()); // start_frame
    ret.extend_from_slice(&0u32.to_be_bytes()); // num_packets
    ret.extend_from_slice(&0u32.to_be_bytes()); // error_count
    ret.extend_from_slice(&req.setup);
    ret.extend_from_slice(data);
    stream.write_all(&ret).is_ok()
}

fn send_ret_unlink(stream: &mut TcpStream, req: &UsbipHeader) -> bool {
    let mut ret = [0u8; 48];
    ret[0..4].copy_from_slice(&USBIP_RET_UNLINK.to_be_bytes());
    ret[4..8].copy_from_slice(&req.seqnum.to_be_bytes());
    ret[8..12].copy_from_slice(&req.devid.to_be_bytes());
    ret[12..16].copy_from_slice(&req.direction.to_be_bytes());
    ret[16..20].copy_from_slice(&req.ep.to_be_bytes());
    stream.write_all(&ret).is_ok()
}

/// USB/IP transfer loop. Holds interrupt IN submissions pending until report
/// data arrives — matching how a real HID device NAKs idle polls.
fn handle_usb_transfers(
    stream: &mut TcpStream,
    dev: &EmulatedDevice,
    report_queue: Arc<Mutex<VecDeque<Vec<u8>>>>,
    notify_read_fd: i32,
) {
    let mut pending: Option<UsbipHeader> = None;

    loop {
        if let Some(pend) = &pending {
            // Interrupt IN is parked: wait for injected data or a new command.
            let mut pfds = [
                libc::pollfd {
                    fd: stream.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: notify_read_fd,
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            if unsafe { libc::poll(pfds.as_mut_ptr(), 2, -1) } <= 0 {
                continue; // EINTR or transient error — retry
            }

            if pfds[1].revents & libc::POLLIN != 0 {
                let mut drain = [0u8; 64];
                unsafe { libc::read(notify_read_fd, drain.as_mut_ptr() as _, drain.len()) };
                if let Some(report) = report_queue.lock().unwrap().pop_front() {
                    if !send_ret_submit(stream, pend, &report, report.len()) {
                        break;
                    }
                    pending = None;
                }
                continue;
            }

            if pfds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) == 0 {
                continue;
            }
        }

        let Some(req) = read_usbip_header(stream) else {
            break;
        };
        match req.command {
            USBIP_CMD_UNLINK => {
                if pending.as_ref().is_some_and(|p| p.seqnum == req.arg) {
                    pending = None;
                }
                if !send_ret_unlink(stream, &req) {
                    break;
                }
            }
            USBIP_CMD_SUBMIT => {
                let mut out = Vec::new();
                if req.direction == USBIP_DIR_OUT && req.arg > 0 {
                    out.resize(req.arg as usize, 0);
                    if stream.read_exact(&mut out).is_err() {
                        break;
                    }
                }
                let ok = if req.ep == 0 {
                    let resp = handle_control_request(&req.setup, &out, dev);
                    let actual = if req.direction == USBIP_DIR_OUT {
                        out.len()
                    } else {
                        resp.len()
                    };
                    send_ret_submit(stream, &req, &resp, actual)
                } else if req.direction == USBIP_DIR_OUT {
                    eprintln!("output: {}", dev.profile.describe_output(&out));
                    send_ret_submit(stream, &req, &[], out.len())
                } else if pending.is_some() {
                    // Only one interrupt IN is parked at a time; extras wait for an unlink.
                    true
                } else {
                    let report = report_queue.lock().unwrap().pop_front();
                    match report {
                        Some(report) => send_ret_submit(stream, &req, &report, report.len()),
                        None => {
                            pending = Some(req);
                            true
                        }
                    }
                };
                if !ok {
                    break;
                }
            }
            _ => break,
        }
    }
}

/// Main entry point for the USB/IP HID daemon process.
fn run_hid_daemon(
    dev: EmulatedDevice,
    sock_path: &str,
    pid_file_path: &str,
    port_file_path: &str,
) -> Result<()> {
    // Bind TCP listener on a random port
    let tcp_listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let port = tcp_listener.local_addr()?.port();

    // Unix socket for report injection IPC
    let sock_path_buf = PathBuf::from(sock_path);
    if sock_path_buf.exists() {
        let _ = fs::remove_file(&sock_path_buf);
    }
    let unix_listener = UnixListener::bind(&sock_path_buf)
        .with_context(|| format!("Failed to bind {}", sock_path_buf.display()))?;

    // The parent polls for the port file to know both listeners are ready.
    fs::write(pid_file_path, format!("{}", std::process::id()))?;
    fs::write(port_file_path, format!("{}", port))?;

    // Shared report queue + pipe pair for waking the transfer loop.
    let report_queue: Arc<Mutex<VecDeque<Vec<u8>>>> = Arc::new(Mutex::new(VecDeque::new()));

    let mut pipe_fds = [0i32; 2];
    if unsafe { libc::pipe2(pipe_fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(anyhow!("Failed to create notification pipe"));
    }
    let (notify_read_fd, notify_write_fd) = (pipe_fds[0], pipe_fds[1]);

    // Thread: accept encoded reports, back to back, over the Unix socket.
    let report_len = dev.profile.in_report_len();
    let queue_ipc = Arc::clone(&report_queue);
    std::thread::spawn(move || {
        for mut stream in unix_listener.incoming().flatten() {
            let queue = Arc::clone(&queue_ipc);
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = stream.read_to_end(&mut buf);
                if buf.is_empty() || buf.len() % report_len != 0 {
                    eprintln!(
                        "ignoring {} injected byte(s): not a multiple of the {}-byte report",
                        buf.len(),
                        report_len
                    );
                    return;
                }
                queue
                    .lock()
                    .unwrap()
                    .extend(buf.chunks(report_len).map(<[u8]>::to_vec));
                // Wake the transfer loop.
                unsafe { libc::write(notify_write_fd, [1u8].as_ptr() as _, 1) };
            });
        }
    });

    // Main loop: handle TCP connections sequentially
    for stream in tcp_listener.incoming() {
        let Ok(mut stream) = stream else { continue };

        // Read 8-byte OP request header
        let mut header = [0u8; 8];
        if stream.read_exact(&mut header).is_err() {
            continue;
        }
        let code = u16::from_be_bytes([header[2], header[3]]);

        match code {
            OP_REQ_DEVLIST => {
                let _ = send_devlist_reply(&mut stream, dev.vid, dev.pid);
            }
            OP_REQ_IMPORT => {
                // Read 32-byte busid
                let mut busid_buf = [0u8; 32];
                if stream.read_exact(&mut busid_buf).is_err() {
                    continue;
                }
                let busid = std::str::from_utf8(&busid_buf)
                    .unwrap_or("")
                    .trim_end_matches('\0');

                if busid == HID_BUSID {
                    if send_import_reply(&mut stream, dev.vid, dev.pid).is_ok() {
                        handle_usb_transfers(
                            &mut stream,
                            &dev,
                            Arc::clone(&report_queue),
                            notify_read_fd,
                        );
                    }
                } else {
                    // Reject with error status
                    let mut buf = Vec::new();
                    buf.extend_from_slice(&USBIP_VERSION.to_be_bytes());
                    buf.extend_from_slice(&OP_REP_IMPORT.to_be_bytes());
                    buf.extend_from_slice(&1u32.to_be_bytes()); // status = error
                    let _ = stream.write_all(&buf);
                }
            }
            _ => {}
        }
    }

    Ok(())
}

/// Find the vhci_hcd sysfs directory (handles both old and new paths).
fn find_vhci_sysfs_dir() -> Result<PathBuf> {
    let base = PathBuf::from("/sys/bus/platform/drivers/vhci_hcd");
    for candidate in &["vhci_hcd.0", "vhci_hcd"] {
        let p = base.join(candidate);
        if p.exists() {
            return Ok(p);
        }
    }
    Err(anyhow!(
        "vhci_hcd sysfs directory not found — is the vhci-hcd module loaded?\n  Try: sudo modprobe vhci-hcd"
    ))
}

/// Find a free vhci_hcd port (returns port number as u32).
fn find_free_vhci_port() -> Result<u32> {
    let vhci_dir = find_vhci_sysfs_dir()?;
    let status_path = vhci_dir.join("status");
    let content = fs::read_to_string(&status_path).context("Failed to read vhci_hcd status")?;

    for line in content.lines().skip(1) {
        let parts: Vec<&str> = line.split_whitespace().collect();
        // Format: "hub port sta spd dev sockfd local_busid"
        // hub = "hs" or "ss", port = hex, sta = hex status
        if parts.len() >= 3
            && parts[0] == "hs"
            && let (Ok(port), Ok(status)) = (
                u32::from_str_radix(parts[1], 16),
                u32::from_str_radix(parts[2], 16),
            )
            && status == 0x04
        {
            // VDEV_ST_NULL = available
            return Ok(port);
        }
    }
    Err(anyhow!("No free vhci_hcd ports available"))
}

/// Attach the socket FD to vhci_hcd so the device appears on the host USB bus.
fn attach_vhci(vhci_dir: &Path, rhport: u32, sockfd: i32) -> Result<()> {
    let devid = (HID_BUSNUM << 16) | HID_DEVNUM;
    let cmd = format!("{} {} {} {}\n", rhport, sockfd, devid, HID_SPEED);
    fs::write(vhci_dir.join("attach"), &cmd).with_context(|| {
        let attach_path = vhci_dir.join("attach");
        let perms = fs::metadata(&attach_path)
            .map(|m| format!("{:o}", <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::mode(&m.permissions())))
            .unwrap_or_else(|_| "unknown".to_string());
        format!(
            "Failed to write to vhci_hcd attach ({})\n  \
             Permissions: {}\n  \
             Make sure your user is in the 'plugdev' group and the udev rule is installed:\n  \
             sudo usermod -aG plugdev $USER\n  \
             echo 'SUBSYSTEM==\"platform\", DRIVER==\"vhci_hcd\", RUN+=\"/bin/sh -c \\'chown root:plugdev /sys%p/attach /sys%p/detach && chmod 0660 /sys%p/attach /sys%p/detach\\'\"' | sudo tee /etc/udev/rules.d/99-virsh-usb.rules",
            attach_path.display(), perms
        )
    })?;
    Ok(())
}

/// Detach the vhci port used by this HID device.
fn detach_vhci(name: &str) -> Result<()> {
    let port_file = hid_vhci_port_file(name)?;
    if !port_file.exists() {
        return Ok(());
    }
    let content = fs::read_to_string(&port_file)?;
    let port: u32 = content
        .trim()
        .parse()
        .context("Invalid vhci port in state file")?;

    let vhci_dir = find_vhci_sysfs_dir()?;
    fs::write(vhci_dir.join("detach"), format!("{}\n", port))
        .context("Failed to write to vhci_hcd detach")?;
    let _ = fs::remove_file(&port_file);
    Ok(())
}

// ============================================================
// HID device lifecycle
// ============================================================

fn is_hid_device_attached(vm_name: &str, device: &HidDevice) -> Result<bool> {
    if !is_hid_daemon_running(&device.name) {
        return Ok(false);
    }
    let vid = normalize_hex_id(&device.vid);
    let pid = normalize_hex_id(&device.pid);
    is_device_attached(vm_name, &vid, &pid)
}

fn create_hid_device(
    name: &str,
    profile: HidProfile,
    vid: Option<&str>,
    pid: Option<&str>,
) -> Result<()> {
    let defaults = profile.default_ids();
    let (Some(vid), Some(pid)) = (vid.or(defaults.map(|d| d.0)), pid.or(defaults.map(|d| d.1)))
    else {
        return Err(anyhow!("--vid and --pid are required for a raw HID device"));
    };
    if name.is_empty() {
        return Err(anyhow!("Device name cannot be empty"));
    }
    let name = sanitize_device_name(name);
    if name.is_empty() {
        return Err(anyhow!("Device name is empty after sanitization"));
    }
    let name = name.as_str();

    let mut devices = load_hid_devices()?;
    if devices.iter().any(|d| d.name == name) {
        return Err(anyhow!("An HID device named '{}' already exists", name));
    }
    let drives = load_virtual_drives()?;
    if drives.iter().any(|d| d.name == name) {
        return Err(anyhow!(
            "A storage drive named '{}' already exists. Device names must be unique across all types.",
            name
        ));
    }

    devices.push(HidDevice {
        name: name.to_string(),
        vid: vid.to_string(),
        pid: pid.to_string(),
        profile,
    });
    save_hid_devices(&devices)?;

    println!(
        "{} Created {} HID device {} ({}:{})",
        style("✓").green().bold(),
        profile.name(),
        style(name).cyan(),
        vid,
        pid
    );

    Ok(())
}

fn delete_hid_device(name: &str) -> Result<()> {
    let mut devices = load_hid_devices()?;
    let idx = devices
        .iter()
        .position(|d| d.name == name)
        .ok_or_else(|| anyhow!("No HID device named '{}'", name))?;

    let running_vms = run_command(&["virsh", "list", "--name"]).unwrap_or_default();
    for vm in running_vms.lines().map(str::trim).filter(|s| !s.is_empty()) {
        if is_hid_device_attached(vm, &devices[idx]).unwrap_or(false) {
            return Err(anyhow!(
                "HID device '{}' is currently attached to VM '{}'. Detach it first.",
                name,
                vm
            ));
        }
    }

    // Clean up any leftover state files
    cleanup_hid_state_files(name);

    devices.remove(idx);
    save_hid_devices(&devices)?;

    println!(
        "{} Deleted HID device {}",
        style("✓").green().bold(),
        style(name).cyan()
    );

    Ok(())
}

fn list_hid_devices() -> Result<()> {
    let devices = load_hid_devices()?;

    if devices.is_empty() {
        println!("No HID devices found. Create one with:");
        println!("  virsh-usb hid create <name> --vid <vid> --pid <pid>");
        println!("  virsh-usb hid create <name> --profile hid-pos");
        return Ok(());
    }

    let running_vms: Vec<String> = run_command(&["virsh", "list", "--name"])
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect();

    println!("Virtual USB HID Devices:");
    println!();

    for device in &devices {
        let mut attachment: Option<String> = None;
        for vm in &running_vms {
            if is_hid_device_attached(vm, device).unwrap_or(false) {
                attachment = Some(vm.clone());
                break;
            }
        }

        let daemon_status = if is_hid_daemon_running(&device.name) {
            style("daemon active").green().to_string()
        } else {
            style("daemon inactive").dim().to_string()
        };

        let status = if let Some(vm) = attachment {
            style(format!("attached to: {}", vm)).green().to_string()
        } else {
            style("not attached").dim().to_string()
        };

        println!(
            "  {:<20} {}:{:<6} {:<8} {}  {}",
            style(&device.name).cyan(),
            device.vid,
            device.pid,
            device.profile,
            daemon_status,
            status,
        );
        println!();
    }

    Ok(())
}

fn attach_hid_device(vm_name: &str, device_name: &str) -> Result<()> {
    let devices = load_hid_devices()?;
    let device = devices
        .iter()
        .find(|d| d.name == device_name)
        .ok_or_else(|| anyhow!("No HID device named '{}'", device_name))?;

    if !check_vm_running(vm_name)? {
        return Err(anyhow!("VM '{}' is not running", vm_name));
    }

    if is_hid_device_attached(vm_name, device)? {
        println!(
            "HID device '{}' is already attached to {}",
            device_name, vm_name
        );
        return Ok(());
    }

    let vid = normalize_hex_id(&device.vid);
    let pid = normalize_hex_id(&device.pid);

    // Load the vhci-hcd kernel module
    run_command(&["modprobe", "vhci-hcd"])
        .context("Failed to load vhci-hcd module — make sure it's available")?;

    // Start the USB/IP daemon if not already running
    if !is_hid_daemon_running(device_name) {
        let pid_file = hid_pid_file(device_name)?;
        let port_file = hid_port_file(device_name)?;
        let sock_file = hid_sock_file(device_name)?;

        let exe = fs::read_link("/proc/self/exe").context("Failed to find current executable")?;

        let log_path = format!("/tmp/virsh-usb-hid-{}.log", device_name);
        let log_file = std::fs::File::create(&log_path)
            .unwrap_or_else(|_| std::fs::File::open("/dev/null").unwrap());

        let child = Command::new(&exe)
            .args([
                "hid-daemon",
                "--name",
                device_name,
                "--vid",
                &device.vid,
                "--pid",
                &device.pid,
                "--profile",
                device.profile.name(),
                "--socket-path",
                sock_file.to_str().unwrap(),
                "--pid-file",
                pid_file.to_str().unwrap(),
                "--port-file",
                port_file.to_str().unwrap(),
            ])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(log_file)
            .spawn()
            .context("Failed to spawn HID daemon")?;
        drop(child); // daemon is independent; parent will be reparented to init

        // Wait up to 5s for port file to appear
        let started = (0..50).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(100));
            hid_port_file(device_name)
                .ok()
                .map(|f| f.exists())
                .unwrap_or(false)
        });
        if !started {
            let log = fs::read_to_string(&log_path).unwrap_or_default();
            return Err(anyhow!(
                "HID daemon failed to start within 5 seconds\n  {}: {}",
                log_path,
                log.trim()
            ));
        }
    }

    // Everything from here on must clean up the daemon on failure.
    let result = (|| -> Result<()> {
        // Connect to the daemon and perform USB/IP IMPORT handshake
        let port = read_hid_port(device_name)?;
        let stream = TcpStream::connect(format!("127.0.0.1:{}", port))
            .context("Failed to connect to HID daemon")?;

        // Send OP_REQ_IMPORT
        let mut import_req = Vec::new();
        import_req.extend_from_slice(&USBIP_VERSION.to_be_bytes());
        import_req.extend_from_slice(&OP_REQ_IMPORT.to_be_bytes());
        import_req.extend_from_slice(&0u32.to_be_bytes());
        let mut busid_buf = [0u8; 32];
        busid_buf[..HID_BUSID.len()].copy_from_slice(HID_BUSID.as_bytes());
        import_req.extend_from_slice(&busid_buf);
        (&stream)
            .write_all(&import_req)
            .context("Failed to send IMPORT request")?;

        // Read OP_REP_IMPORT header (8 bytes)
        let mut rep_hdr = [0u8; 8];
        (&stream)
            .read_exact(&mut rep_hdr)
            .context("Failed to read IMPORT reply")?;
        let status = u32::from_be_bytes([rep_hdr[4], rep_hdr[5], rep_hdr[6], rep_hdr[7]]);
        if status != 0 {
            return Err(anyhow!("USB/IP daemon rejected IMPORT (status={})", status));
        }
        // Read and discard 312-byte device info
        let mut dev_info = [0u8; 312];
        (&stream)
            .read_exact(&mut dev_info)
            .context("Failed to read device info")?;

        // Find a free vhci port and attach via sysfs
        let vhci_dir = find_vhci_sysfs_dir()?;
        let rhport = find_free_vhci_port()?;

        // Store vhci port for detach
        fs::write(hid_vhci_port_file(device_name)?, format!("{}", rhport))?;

        // Hand the socket FD to the kernel; it takes its own reference via fget()
        let sockfd = stream.into_raw_fd();
        let attach_result = attach_vhci(&vhci_dir, rhport, sockfd);
        // Close our userspace copy (kernel still holds its reference)
        drop(unsafe { TcpStream::from_raw_fd(sockfd) });
        attach_result?;

        // Wait up to 5s for device to appear on the host USB bus (sysfs)
        let mut usb_loc: Option<(String, String)> = None;
        for _ in 0..50 {
            std::thread::sleep(std::time::Duration::from_millis(100));
            if let Ok(Some(loc)) = find_usb_device(&vid, &pid) {
                usb_loc = Some(loc);
                break;
            }
        }
        let Some((usb_bus, usb_dev)) = usb_loc else {
            let _ = detach_vhci(device_name);
            return Err(anyhow!(
                "Device {}:{} did not appear on the host USB bus after vhci attachment",
                device.vid,
                device.pid
            ));
        };

        // Wait for udev rules to finish processing (unbind host kernel drivers,
        // set device file permissions for QEMU access).  Suppress output — a
        // timeout here is non-fatal; we proceed and let virsh sort it out.
        let _ = Command::new("udevadm")
            .args(["settle", "--timeout=3"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();

        // Clear the EP_HALTED flag on the interrupt IN endpoint before handing
        // the device to QEMU.  The initial host usbhid probe phase leaves the
        // endpoint in a halted state that persists across driver changes.  QEMU
        // uses USBDEVFS_SUBMITURB (not USBDEVFS_CLEAR_HALT) for the CLEAR_FEATURE
        // control transfer the guest sends, so the kernel never calls
        // usb_reset_endpoint() and the stale EP_HALTED bit blocks every
        // INTERRUPT IN URB before it reaches vhci_hcd, resulting in an infinite
        // CLEAR_FEATURE loop.  Calling USBDEVFS_CLEAR_HALT here sends the control
        // transfer to the daemon (which ACKs it) and has the kernel clear the bit.
        clear_ep_halt(&usb_bus, &usb_dev, 0x81);

        // Pass through to the guest via virsh hostdev
        attach_device(vm_name, &vid, &pid)
    })();

    if result.is_err() {
        stop_hid_daemon(device_name);
    }

    result
}

fn detach_hid_device(vm_name: &str, device_name: &str) -> Result<()> {
    let devices = load_hid_devices()?;
    let device = devices
        .iter()
        .find(|d| d.name == device_name)
        .ok_or_else(|| anyhow!("No HID device named '{}'", device_name))?;

    if !check_vm_running(vm_name)? {
        return Err(anyhow!("VM '{}' is not running", vm_name));
    }

    let vid = normalize_hex_id(&device.vid);
    let pid = normalize_hex_id(&device.pid);

    if !is_device_attached(vm_name, &vid, &pid)? && !is_hid_daemon_running(device_name) {
        println!(
            "HID device '{}' is not attached to {}",
            device_name, vm_name
        );
        return Ok(());
    }

    // Detach from guest
    if is_device_attached(vm_name, &vid, &pid)? {
        detach_device(vm_name, &vid, &pid)?;
    }

    // Detach vhci port
    detach_vhci(device_name)?;

    // Stop daemon
    stop_hid_daemon(device_name);

    println!(
        "{} Detached HID device {} from {}",
        style("✓").green().bold(),
        style(device_name).cyan(),
        style(vm_name).yellow(),
    );

    Ok(())
}

fn show_hid_status(vm_name: &str, device_name: &str) -> Result<()> {
    let devices = load_hid_devices()?;
    let device = devices
        .iter()
        .find(|d| d.name == device_name)
        .ok_or_else(|| anyhow!("No HID device named '{}'", device_name))?;

    let vm_running = check_vm_running(vm_name)?;
    println!(
        "{} VM ({}): {}",
        style("🖥").cyan(),
        style(vm_name).yellow(),
        if vm_running {
            style("Running").green()
        } else {
            style("Not running").red()
        }
    );

    println!(
        "{} HID Device ({}): {}:{}  daemon: {}",
        style("⌨").cyan(),
        style(device_name).cyan(),
        device.vid,
        device.pid,
        if is_hid_daemon_running(device_name) {
            style("active").green()
        } else {
            style("inactive").dim()
        }
    );

    if vm_running {
        let attached = is_hid_device_attached(vm_name, device)?;
        println!(
            "{} Attachment Status: {}",
            style("🔗").cyan(),
            if attached {
                style("Attached to VM").green()
            } else {
                style("Not attached to VM").yellow()
            }
        );
    }

    Ok(())
}

// ============================================================
// HID input injection
// ============================================================

/// Look up an HID device that is attached to a running VM.
fn attached_hid_device(vm_name: &str, device_name: &str) -> Result<HidDevice> {
    if !check_vm_running(vm_name)? {
        return Err(anyhow!("VM '{}' is not running", vm_name));
    }

    let device = load_hid_devices()?
        .into_iter()
        .find(|d| d.name == device_name)
        .ok_or_else(|| anyhow!("No HID device named '{}'", device_name))?;

    if !is_hid_device_attached(vm_name, &device)? {
        return Err(anyhow!(
            "HID device '{}' is not attached to VM '{}'. Attach it first.",
            device_name,
            vm_name
        ));
    }
    Ok(device)
}

/// Hand encoded input reports to the device's daemon.
fn inject_reports(device_name: &str, reports: &[Vec<u8>]) -> Result<()> {
    let sock_file = hid_sock_file(device_name)?;
    let mut stream =
        UnixStream::connect(&sock_file).context("Failed to connect to HID daemon socket")?;
    stream
        .write_all(&reports.concat())
        .context("Failed to send reports to HID daemon")
}

fn hid_type(vm_name: &str, device_name: &str, text: &str, no_enter: bool) -> Result<()> {
    let device = attached_hid_device(vm_name, device_name)?;
    if device.profile != HidProfile::Raw {
        return Err(anyhow!(
            "HID device '{}' is a {} device; use `virsh-usb hid scan` instead",
            device_name,
            device.profile
        ));
    }

    let mut payload = text.to_string();
    if !no_enter {
        payload.push('\r');
    }
    inject_reports(
        device_name,
        &hid_profile::encode_raw_reports(payload.as_bytes()),
    )?;

    println!(
        "{} Typed {} character(s) via {} to {}",
        style("✓").green().bold(),
        text.chars().count(),
        style(device_name).cyan(),
        style(vm_name).yellow()
    );

    Ok(())
}

fn hid_scan(vm_name: &str, device_name: &str, data: &str, aim: &str) -> Result<()> {
    if data.is_empty() {
        return Err(anyhow!("Scan data cannot be empty"));
    }
    let aim = hid_profile::parse_aim_id(aim)?;
    let device = attached_hid_device(vm_name, device_name)?;

    let reports = device.profile.encode(data.as_bytes(), &aim);
    if device.profile == HidProfile::HidPos && reports.len() > 1 {
        eprintln!(
            "{} {} bytes span {} reports; readers that expect a single report (like VxMark) will see only the first",
            style("⚠").yellow(),
            data.len(),
            reports.len()
        );
    }
    inject_reports(device_name, &reports)?;

    println!(
        "{} Scanned {} byte(s) via {} to {}",
        style("✓").green().bold(),
        data.len(),
        style(device_name).cyan(),
        style(vm_name).yellow()
    );

    Ok(())
}

/// Resolve the VM and HID device for `hid type`/`hid scan`, prompting for whichever is missing.
fn resolve_hid_target(vm: Option<&str>, device: Option<&str>) -> Result<(String, String)> {
    let vm_name = match vm {
        Some(v) => v.to_string(),
        None => {
            let selected = select_vm()?;
            let _ = save_last_vm(&selected);
            selected
        }
    };
    let device_name = match device {
        Some(d) => d.to_string(),
        None => {
            let devices = load_hid_devices()?;
            if devices.is_empty() {
                return Err(anyhow!(
                    "No HID devices found. Create one with: virsh-usb hid create <name> --vid <vid> --pid <pid>"
                ));
            }
            let display: Vec<String> = devices
                .iter()
                .map(|d| format!("{} ({}:{}, {})", d.name, d.vid, d.pid, d.profile))
                .collect();
            let selection = Select::new("Select a HID device:", display.clone())
                .prompt()
                .context("Failed to select HID device")?;
            let idx = display.iter().position(|s| s == &selection).unwrap();
            devices[idx].name.clone()
        }
    };
    Ok((vm_name, device_name))
}

// ============================================================
// Unified interactive device selection
// ============================================================

fn select_device(vm_name: Option<&str>, filter_attached: bool) -> Result<DeviceChoice> {
    let mut usb_devices = match get_all_usb_devices() {
        Ok(devices) => devices,
        Err(e) => {
            eprintln!(
                "{} Could not enumerate host USB devices: {:#}",
                style("⚠").yellow(),
                e
            );
            Vec::new()
        }
    };
    let attached_usb = vm_name
        .map(|vm| get_attached_devices(vm).unwrap_or_default())
        .unwrap_or_default();
    for d in &mut usb_devices {
        d.attached = attached_usb
            .iter()
            .any(|(v, p)| v == &d.vendor_id && p == &d.product_id);
    }

    let virtual_drives = load_virtual_drives()?;
    let virtual_attachments = vm_name
        .map(|vm| get_attached_virtual_devices(vm).unwrap_or_default())
        .unwrap_or_default();

    let hid_devices = load_hid_devices()?;

    // Filter HID device VID/PIDs out of the real USB list to avoid duplicates
    let hid_vid_pids: Vec<(String, String)> = hid_devices
        .iter()
        .map(|d| (normalize_hex_id(&d.vid), normalize_hex_id(&d.pid)))
        .collect();
    usb_devices.retain(|d| {
        !hid_vid_pids
            .iter()
            .any(|(v, p)| v == &d.vendor_id && p == &d.product_id)
    });

    let mut choices: Vec<DeviceChoice> = vec![];

    if filter_attached {
        for d in usb_devices {
            if d.attached {
                choices.push(DeviceChoice::RealUsb(d));
            }
        }
        for drive in virtual_drives {
            let Ok(image_path_str) = get_vol_path(&drive.name) else {
                continue;
            };
            let is_attached = virtual_attachments
                .iter()
                .any(|a| a.source_file == image_path_str);
            if is_attached {
                choices.push(DeviceChoice::Storage(drive, true));
            }
        }
        for device in hid_devices {
            let is_attached = is_hid_daemon_running(&device.name)
                && attached_usb.iter().any(|(v, p)| {
                    v == &normalize_hex_id(&device.vid) && p == &normalize_hex_id(&device.pid)
                });
            if is_attached {
                choices.push(DeviceChoice::Hid(device, true));
            }
        }
    } else {
        for d in usb_devices {
            choices.push(DeviceChoice::RealUsb(d));
        }
        for drive in virtual_drives {
            let is_attached = match get_vol_path(&drive.name) {
                Ok(image_path_str) => virtual_attachments
                    .iter()
                    .any(|a| a.source_file == image_path_str),
                Err(_) => false,
            };
            choices.push(DeviceChoice::Storage(drive, is_attached));
        }
        for device in hid_devices {
            let is_attached = is_hid_daemon_running(&device.name)
                && attached_usb.iter().any(|(v, p)| {
                    v == &normalize_hex_id(&device.vid) && p == &normalize_hex_id(&device.pid)
                });
            choices.push(DeviceChoice::Hid(device, is_attached));
        }
        choices.push(DeviceChoice::CreateNewStorage);
        choices.push(DeviceChoice::CreateNewHid);
    }

    if choices.is_empty() {
        return Err(anyhow!(
            "{}",
            if filter_attached {
                "No devices are currently attached to the VM"
            } else {
                "No USB devices found and no virtual devices exist."
            }
        ));
    }

    let prompt = if filter_attached {
        format!("{} Select a device to detach", style("🔌").yellow())
    } else {
        format!("{} Select a device", style("🔌").cyan())
    };

    Select::new(&prompt, choices)
        .with_starting_cursor(0)
        .prompt()
        .context("Failed to select device")
}

// ============================================================
// Shell completion
// ============================================================

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum DeviceKind {
    All,
    Storage,
    Hid,
}

/// Fish lines appended to the clap-generated script so `--vm`, `--device`
/// and the storage/HID `delete` names complete against live values.
///
/// `--device` on the top-level commands accepts anything (a host vid:pid or a
/// virtual device name); under `hid type`/`hid scan` only HID device names make sense.
/// For `attach`/`detach` the candidates depend on what is attached to the VM,
/// so `__virsh_usb_vm_arg` forwards a `--vm` already on the command line.
const FISH_DYNAMIC_COMPLETIONS: &str = r#"
# --- dynamic values (appended by virsh-usb) ---
function __virsh_usb_vm_arg
    # Echo "--vm <name>" (one token per line) if the command line has one.
    set -l tokens (commandline -opc)
    for i in (seq (count $tokens))
        switch $tokens[$i]
            case --vm
                if set -q tokens[(math $i + 1)]
                    printf '%s\n' --vm $tokens[(math $i + 1)]
                end
                return
            case '--vm=*'
                printf '%s\n' --vm (string replace -- '--vm=' '' $tokens[$i])
                return
        end
    end
end
complete -c virsh-usb -l vm -x -a "(virsh list --all --name 2>/dev/null)"
complete -c virsh-usb -n "__fish_seen_subcommand_from attach" -l device -x -a "(virsh-usb complete-devices --for attach (__virsh_usb_vm_arg) 2>/dev/null)"
complete -c virsh-usb -n "__fish_seen_subcommand_from detach" -l device -x -a "(virsh-usb complete-devices --for detach (__virsh_usb_vm_arg) 2>/dev/null)"
complete -c virsh-usb -n "not __fish_seen_subcommand_from attach detach storage hid" -l device -x -a "(virsh-usb complete-devices 2>/dev/null)"
complete -c virsh-usb -n "__fish_seen_subcommand_from storage; and __fish_seen_subcommand_from delete" -x -a "(virsh-usb complete-devices --kind storage 2>/dev/null)"
complete -c virsh-usb -n "__fish_seen_subcommand_from hid; and __fish_seen_subcommand_from delete" -x -a "(virsh-usb complete-devices --kind hid 2>/dev/null)"
complete -c virsh-usb -n "__fish_seen_subcommand_from hid; and __fish_seen_subcommand_from type" -l device -x -a "(virsh-usb complete-devices --kind hid 2>/dev/null)"
complete -c virsh-usb -n "__fish_seen_subcommand_from hid; and __fish_seen_subcommand_from scan" -l device -x -a "(virsh-usb complete-devices --kind hid 2>/dev/null)"
"#;

/// Write a completion script for `shell` to stdout.
///
/// clap_complete honors `hide` on argument values but not on subcommands, so
/// the script is generated from a copy of the root command that simply omits
/// them (the HID daemon and the completion helpers themselves).
fn print_completions(shell: clap_complete::Shell) -> Result<()> {
    let full = Cli::command();
    let mut cmd = clap::Command::new("virsh-usb")
        .args(full.get_arguments().cloned())
        .subcommands(full.get_subcommands().filter(|c| !c.is_hide_set()).cloned());
    if let Some(about) = full.get_about() {
        cmd = cmd.about(about.clone());
    }

    let mut script = Vec::new();
    clap_complete::generate(shell, &mut cmd, "virsh-usb", &mut script);
    if shell == clap_complete::Shell::Fish {
        script.extend_from_slice(FISH_DYNAMIC_COMPLETIONS.as_bytes());
    }

    std::io::stdout().write_all(&script)?;
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum CompletePurpose {
    Attach,
    Detach,
}

/// What is currently attached to `vm_name`, for filtering completions.
struct AttachedState {
    /// (vendor_id, product_id) of USB hostdevs, lowercase.
    usb: Vec<(String, String)>,
    /// Image paths of USB disks.
    disk_sources: Vec<String>,
}

impl AttachedState {
    fn load(vm_name: &str) -> Self {
        Self {
            usb: get_attached_devices(vm_name).unwrap_or_default(),
            disk_sources: get_attached_virtual_devices(vm_name)
                .unwrap_or_default()
                .into_iter()
                .map(|a| a.source_file)
                .collect(),
        }
    }

    fn has_usb(&self, vid: &str, pid: &str) -> bool {
        let (vid, pid) = (normalize_hex_id(vid), normalize_hex_id(pid));
        self.usb.iter().any(|(v, p)| *v == vid && *p == pid)
    }

    fn has_drive(&self, drive: &VirtualDrive) -> bool {
        // Match on the image file name rather than `virsh vol-path` so this
        // costs no extra virsh round trip per drive on every tab press.
        let file_name = format!("{}.qcow2", drive.name);
        self.disk_sources.iter().any(|s| {
            Path::new(s)
                .file_name()
                .is_some_and(|f| f == file_name.as_str())
        })
    }

    fn has_hid(&self, device: &HidDevice) -> bool {
        is_hid_daemon_running(&device.name) && self.has_usb(&device.vid, &device.pid)
    }
}

/// Print `name<TAB>description` lines for the shell to offer as completions.
///
/// With a `purpose`, candidates are filtered by their attachment state on the
/// VM (`vm` if given, else the last one used): `detach` lists only attached
/// devices, `attach` lists everything and marks the attached ones, since
/// re-attaching is how a stale libvirt registration gets refreshed. With no
/// VM to consult, the unfiltered list is printed rather than nothing.
fn complete_devices(
    kind: DeviceKind,
    purpose: Option<CompletePurpose>,
    vm: Option<&str>,
) -> Result<()> {
    let vm = vm.map(str::to_string).or_else(load_last_vm);
    let state = match (purpose, vm) {
        (Some(_), Some(vm)) => Some(AttachedState::load(vm.trim())),
        _ => None,
    };

    // (name, description, attached?) — `attached` is None when unknown.
    let mut candidates: Vec<(String, String, Option<bool>)> = Vec::new();
    if kind == DeviceKind::All {
        for d in get_all_usb_devices().unwrap_or_default() {
            let attached = state
                .as_ref()
                .map(|s| s.has_usb(&d.vendor_id, &d.product_id));
            candidates.push((
                format!("{}:{}", d.vendor_id, d.product_id),
                d.name,
                attached,
            ));
        }
    }
    if matches!(kind, DeviceKind::All | DeviceKind::Storage) {
        for d in load_virtual_drives().unwrap_or_default() {
            let attached = state.as_ref().map(|s| s.has_drive(&d));
            candidates.push((
                d.name.clone(),
                format!("virtual storage ({})", d.size),
                attached,
            ));
        }
    }
    if matches!(kind, DeviceKind::All | DeviceKind::Hid) {
        for d in load_hid_devices().unwrap_or_default() {
            let attached = state.as_ref().map(|s| s.has_hid(&d));
            candidates.push((
                d.name.clone(),
                format!("virtual HID {} ({}:{})", d.profile, d.vid, d.pid),
                attached,
            ));
        }
    }

    let lines: Vec<String> = candidates
        .into_iter()
        .filter(|(_, _, attached)| {
            purpose != Some(CompletePurpose::Detach) || *attached == Some(true)
        })
        .map(|(name, desc, attached)| {
            if purpose == Some(CompletePurpose::Attach) && attached == Some(true) {
                format!("{name}\t{desc} (attached)")
            } else {
                format!("{name}\t{desc}")
            }
        })
        .collect();

    // The shell may stop reading early; a closed pipe is not worth an error.
    let _ = std::io::stdout().write_all(lines.join("\n").as_bytes());
    Ok(())
}

// ============================================================
// Entry point
// ============================================================

fn main() -> Result<()> {
    let cli = Cli::parse();

    // Internal: shell completion support
    match &cli.command {
        Commands::Completions { shell } => return print_completions(*shell),
        Commands::CompleteDevices { kind, purpose } => {
            return complete_devices(*kind, *purpose, cli.vm.as_deref());
        }
        _ => {}
    }

    // Internal: HID daemon mode
    if let Commands::HidDaemon {
        name,
        vid,
        pid,
        profile,
        socket_path,
        pid_file,
        port_file,
    } = &cli.command
    {
        let parse_id = |s: &str, what: &str| {
            u16::from_str_radix(&normalize_hex_id(s), 16).with_context(|| format!("Invalid {what}"))
        };
        let dev = EmulatedDevice {
            vid: parse_id(vid, "VID")?,
            pid: parse_id(pid, "PID")?,
            name: name.clone(),
            profile: *profile,
        };
        return run_hid_daemon(dev, socket_path, pid_file, port_file);
    }

    // Handle storage subcommands — no VM needed
    if let Commands::Storage { action } = &cli.command {
        return match action {
            StorageCommands::Create { name, size } => create_virtual_drive(name, size),
            StorageCommands::List => list_virtual_drives(),
            StorageCommands::Delete { name } => delete_virtual_drive(name),
        };
    }

    // Handle HID subcommands
    if let Commands::Hid { action } = &cli.command {
        return match action {
            HidCommands::Create {
                name,
                profile,
                vid,
                pid,
            } => create_hid_device(name, *profile, vid.as_deref(), pid.as_deref()),
            HidCommands::List => list_hid_devices(),
            HidCommands::Delete { name } => delete_hid_device(name),
            HidCommands::Type {
                text,
                vm,
                device,
                no_enter,
            } => {
                let (vm_name, device_name) = resolve_hid_target(vm.as_deref(), device.as_deref())?;
                hid_type(&vm_name, &device_name, text, *no_enter)
            }
            HidCommands::Scan {
                data,
                vm,
                device,
                aim,
            } => {
                let (vm_name, device_name) = resolve_hid_target(vm.as_deref(), device.as_deref())?;
                hid_scan(&vm_name, &device_name, data, aim)
            }
        };
    }

    // Get VM name (from CLI or interactively)
    let vm = match cli.vm {
        Some(v) => v,
        None => select_vm()?,
    };
    let _ = save_last_vm(&vm);

    let filter_attached = matches!(cli.command, Commands::Detach);

    // Resolve what device the user wants to operate on
    enum SelectedDevice {
        RealUsb {
            vendor_id: String,
            product_id: String,
        },
        Storage {
            name: String,
        },
        Hid {
            name: String,
        },
    }

    let selected = if let Some(device_spec) = cli.device {
        // vid:pid format → real USB
        let parts: Vec<&str> = device_spec.splitn(2, ':').collect();
        let looks_like_vid_pid = parts.len() == 2
            && !parts[0].is_empty()
            && !parts[1].is_empty()
            && parts[0]
                .trim_start_matches("0x")
                .chars()
                .all(|c| c.is_ascii_hexdigit())
            && parts[1]
                .trim_start_matches("0x")
                .chars()
                .all(|c| c.is_ascii_hexdigit());

        if looks_like_vid_pid {
            SelectedDevice::RealUsb {
                vendor_id: normalize_hex_id(parts[0]),
                product_id: normalize_hex_id(parts[1]),
            }
        } else {
            // Named device: check storage and HID first (exact match), then USB by name
            let drives = load_virtual_drives()?;
            let hid_devices = load_hid_devices()?;
            let is_storage = drives.iter().any(|d| d.name == device_spec);
            let is_hid = hid_devices.iter().any(|d| d.name == device_spec);

            if is_storage && is_hid {
                return Err(anyhow!(
                    "Ambiguous device name '{}': matches both a storage drive and an HID device",
                    device_spec
                ));
            } else if is_storage {
                SelectedDevice::Storage { name: device_spec }
            } else if is_hid {
                SelectedDevice::Hid { name: device_spec }
            } else {
                let (vendor_id, product_id) =
                    find_device_by_name(&device_spec, Some(&vm), filter_attached)?;
                SelectedDevice::RealUsb {
                    vendor_id,
                    product_id,
                }
            }
        }
    } else {
        // Interactive selection from the combined list
        let choice = select_device(Some(&vm), filter_attached)?;
        match choice {
            DeviceChoice::RealUsb(dev) => SelectedDevice::RealUsb {
                vendor_id: dev.vendor_id,
                product_id: dev.product_id,
            },
            DeviceChoice::Storage(drive, _) => SelectedDevice::Storage { name: drive.name },
            DeviceChoice::Hid(device, _) => SelectedDevice::Hid { name: device.name },
            DeviceChoice::CreateNewStorage => {
                let raw = inquire::Text::new("Name for the new storage drive:")
                    .prompt()
                    .context("Failed to get drive name")?;
                let name = sanitize_device_name(&raw);
                if name != raw {
                    println!("Note: name sanitized to '{}'", style(&name).cyan());
                }
                let size = inquire::Text::new("Size (e.g. 4G, 8G, 16G):")
                    .with_default("4G")
                    .prompt()
                    .context("Failed to get drive size")?;
                create_virtual_drive(&name, &size)?;
                SelectedDevice::Storage { name }
            }
            DeviceChoice::CreateNewHid => {
                let raw = inquire::Text::new("Name for the new HID device:")
                    .prompt()
                    .context("Failed to get device name")?;
                let name = sanitize_device_name(&raw);
                if name != raw {
                    println!("Note: name sanitized to '{}'", style(&name).cyan());
                }
                let profile = Select::new("Profile:", vec![HidProfile::Raw, HidProfile::HidPos])
                    .prompt()
                    .context("Failed to get profile")?;
                let (default_vid, default_pid) = profile.default_ids().unwrap_or_default();
                let vid = inquire::Text::new("Vendor ID (e.g. 0x0c2e):")
                    .with_default(default_vid)
                    .prompt()
                    .context("Failed to get vendor ID")?;
                let pid = inquire::Text::new("Product ID (e.g. 0x0b61):")
                    .with_default(default_pid)
                    .prompt()
                    .context("Failed to get product ID")?;
                create_hid_device(&name, profile, Some(&vid), Some(&pid))?;
                SelectedDevice::Hid { name }
            }
        }
    };

    match (&cli.command, selected) {
        (
            Commands::Attach,
            SelectedDevice::RealUsb {
                vendor_id,
                product_id,
            },
        ) => attach_device(&vm, &vendor_id, &product_id)?,
        (
            Commands::Detach,
            SelectedDevice::RealUsb {
                vendor_id,
                product_id,
            },
        ) => detach_device(&vm, &vendor_id, &product_id)?,
        (
            Commands::Status,
            SelectedDevice::RealUsb {
                vendor_id,
                product_id,
            },
        ) => show_status(&vm, &vendor_id, &product_id)?,
        (Commands::Attach, SelectedDevice::Storage { name }) => attach_virtual_drive(&vm, &name)?,
        (Commands::Detach, SelectedDevice::Storage { name }) => detach_virtual_drive(&vm, &name)?,
        (Commands::Status, SelectedDevice::Storage { name }) => show_virtual_status(&vm, &name)?,
        (Commands::Attach, SelectedDevice::Hid { name }) => attach_hid_device(&vm, &name)?,
        (Commands::Detach, SelectedDevice::Hid { name }) => detach_hid_device(&vm, &name)?,
        (Commands::Status, SelectedDevice::Hid { name }) => show_hid_status(&vm, &name)?,
        (Commands::Storage { .. }, _)
        | (Commands::Hid { .. }, _)
        | (Commands::HidDaemon { .. }, _)
        | (Commands::Completions { .. }, _)
        | (Commands::CompleteDevices { .. }, _) => {
            unreachable!()
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hid_device_stored_without_profile_loads_as_raw() {
        let devices: Vec<HidDevice> =
            serde_json::from_str(r#"[{"name":"old","vid":"0c2e","pid":"0b61"}]"#).unwrap();
        assert_eq!(devices[0].profile, HidProfile::Raw);
    }

    #[test]
    fn hid_device_profile_round_trips() {
        let device = HidDevice {
            name: "pos".into(),
            vid: "0c2e".into(),
            pid: "10d3".into(),
            profile: HidProfile::HidPos,
        };
        let json = serde_json::to_string(&device).unwrap();
        assert!(json.contains(r#""profile":"hid-pos""#));
        let back: HidDevice = serde_json::from_str(&json).unwrap();
        assert_eq!(back.profile, HidProfile::HidPos);
    }
}

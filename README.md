# virsh-usb

A command-line tool for managing USB device attachment to virsh (libvirt/KVM) VMs with an intuitive interactive interface.

## Features

- Attach and detach physical USB devices to/from running VMs
- Create and manage named virtual USB flash drives (qcow2-backed)
- Create and manage virtual USB HID devices with configurable VID/PID: a raw vendor-defined device, or a HID POS barcode scanner
- Send text or barcode scans into VMs through those devices
- Interactive selection of VMs and devices — physical, storage, and HID in one list
- Search physical devices by name or vendor:product ID
- Shows device attachment status
- Remembers your last used VM
- Color-coded output for better readability

## Prerequisites

- Linux system with libvirt/KVM installed
- `virsh` command-line tool
- `lsusb` (from `usbutils`) is optional: devices that lack USB string descriptors are named from systemd's hardware database via `udevadm`, with `lsusb` as a last resort
- `vhci-hcd` kernel module (for virtual HID devices)
- Rust toolchain (for building from source)

## Installation

### From Source

```bash
cargo build --release
sudo cp target/release/virsh-usb /usr/local/bin/
```

### Shell Completions

The binary generates its own completion scripts. For fish, which also gets
live completion of VM names, host USB devices and virtual device names:

```bash
virsh-usb completions fish > ~/.config/fish/completions/virsh-usb.fish
```

`bash` and `zsh` are accepted too; the Nix package installs all three.

### Permissions

Add yourself to the `libvirt` group for virsh access:

```bash
sudo usermod -aG libvirt $USER
```

For virtual HID devices, also add yourself to `plugdev` and install the udev rules:

```bash
sudo usermod -aG plugdev $USER

sudo tee /etc/udev/rules.d/99-virsh-usb.rules > /dev/null <<'EOF'
# Allow plugdev group to attach/detach vhci_hcd devices
SUBSYSTEM=="platform", DRIVER=="vhci_hcd", RUN+="/bin/sh -c 'chown root:plugdev /sys%p/attach /sys%p/detach && chmod 0660 /sys%p/attach /sys%p/detach'"
# Allow kvm group (libvirt-qemu) write access to vhci_hcd USB device files
SUBSYSTEM=="usb", ENV{DEVTYPE}=="usb_device", ENV{ID_PATH}=="platform-vhci_hcd*", GROUP="kvm", MODE="0660"
# Auto-unbind host kernel drivers from vhci_hcd interfaces so QEMU can claim them
ACTION=="bind", SUBSYSTEM=="usb", ENV{DEVTYPE}=="usb_interface", ENV{ID_PATH}=="platform-vhci_hcd*", RUN+="/bin/sh -c 'echo %k > /sys/bus/usb/drivers/usbhid/unbind 2>/dev/null; echo %k > /sys/bus/usb/drivers/hid-generic/unbind 2>/dev/null'"
EOF

sudo udevadm control --reload-rules

echo vhci-hcd | sudo tee /etc/modules-load.d/virsh-usb.conf
```

Log out and back in for group changes to take effect.

On NixOS, import this flake's `nixosModules.default` instead. It loads `vhci-hcd` at boot and gives the `libvirtd` group (`programs.virsh-usb.virtualDevices.group`) write access to the vhci_hcd attach and detach files.

## Usage

### Physical USB Devices

```bash
# Attach a USB device (interactive mode)
virsh-usb attach

# Detach a USB device (interactive mode)
virsh-usb detach

# Check status of a USB device
virsh-usb status

# Specify VM and device by vendor:product ID
virsh-usb --vm myvm --device 0dd4:4105 attach

# Specify VM and search device by name
virsh-usb --vm myvm --device PaperHandler attach
```

### Virtual USB Flash Drives

Virtual drives are qcow2 disk images stored in libvirt's default storage pool (`/var/lib/libvirt/images/`). The guest OS sees them as USB mass storage devices and can format and mount them normally.

```bash
# Create a virtual drive (default size: 4G)
virsh-usb storage create MyDrive
virsh-usb storage create MyDrive --size 8G

# List all virtual drives and their attachment status
virsh-usb storage list

# Delete a virtual drive (must be detached first)
virsh-usb storage delete MyDrive

# Attach/detach non-interactively
virsh-usb --vm myvm --device MyDrive attach
virsh-usb --vm myvm --device MyDrive detach
```

### Virtual USB HID Devices

Virtual HID devices are emulated in userspace and appear to the guest as real USB HID devices with your chosen VID/PID. Each device has a profile that decides what it presents:

- `raw` (default): a vendor-defined HID device (usage page 0xFF00) with one 8-byte input report. Text sent to it arrives on the guest's hidraw node as zero-padded 8-byte chunks. It is not a keyboard, so nothing is typed into the guest's focused window.
- `hid-pos`: a HID POS barcode scanner (usage page 0x8C) laid out like a Honeywell CM4680SR, defaulting to its VID/PID `0c2e:10d3`. Each scan is a 64-byte input report: report ID `0x02`, payload length, a 3-byte AIM symbology ID, up to 56 payload bytes, Honeywell's code ID and modifier, and a "more reports follow" flag. Longer payloads are split across reports. Writes from the guest (configuration commands sent via SET_REPORT or the interrupt OUT endpoint) are accepted and logged.

```bash
# Create a raw device
virsh-usb hid create MyDevice --vid 0x1234 --pid 0x5678

# Create a barcode scanner (VID/PID default to 0c2e:10d3)
virsh-usb hid create Scanner --profile hid-pos

# List all virtual HID devices
virsh-usb hid list

# Delete a virtual HID device
virsh-usb hid delete MyDevice

# Send text to a raw device (appends a carriage return by default)
virsh-usb hid type "Hello, world!"
virsh-usb hid type "scan data" --no-enter

# Send a barcode scan to a hid-pos device (AIM ID defaults to ]Q1, QR Code)
virsh-usb hid scan '{"bId":"1_en","pId":"xkd0mbksmae2"}' --vm myvm --device Scanner
virsh-usb hid scan 012345678905 --aim ']E0' --device Scanner
```

Attach and detach HID devices using the standard commands:

```bash
virsh-usb --vm myvm --device Scanner attach
virsh-usb --vm myvm --device Scanner detach
```

Readers in the guest still need access to the hidraw node. For VxMark, install the udev rules from `apps/mark/backend/scripts/setup_udev_rules.sh` in the guest and make sure the reading user is in `plugdev`.

The daemon log, including any writes from the guest, is at `/tmp/virsh-usb-hid-<name>.log`.

### Interactive Mode

When you run commands without device flags, the tool prompts you interactively:

1. **VM Selection**: Choose from a list of all your VMs (defaults to last used)
2. **Device Selection**: Choose from a flat list of all device types

```
[USB]     0dd4:4105 - PaperHandler (Bus 003 Device 006)
[USB]     046d:c52b - Logitech USB Receiver (Bus 001 Device 003) [attached]
[STORAGE] MyDrive (8G)
[STORAGE] BackupDrive (16G) [attached]
[HID]     Scanner (0c2e:10d3, hid-pos)
[HID]     MyDevice (1234:5678, raw) [attached]
+ Create new storage drive...
+ Create new HID device...
```

- **Attach**: shows all devices; options to create new storage or HID devices inline
- **Detach**: shows only devices currently attached to the VM

## How It Works

### Physical USB Passthrough

Uses `virsh attach-device` / `virsh detach-device` with a USB hostdev XML definition. Device information is read directly from sysfs (`/sys/bus/usb/devices`), so `lsusb` is not required.

### Virtual Storage Drives

Creates qcow2 disk images via `virsh vol-create-as` and attaches them as USB mass storage (`bus='usb'`) using `virsh attach-device`.

### Virtual HID Devices

Uses the USB/IP protocol and the `vhci-hcd` kernel module:

1. A daemon process implements a USB/IP server that emulates the device's profile (descriptors, report format, host writes) with the configured VID/PID
2. The main process performs the USB/IP IMPORT handshake, then passes the socket to `vhci_hcd` via sysfs
3. The device appears on the host USB bus (visible in sysfs and `lsusb`) with the correct VID/PID
4. `virsh attach-device` passes it through to the guest VM
5. `virsh-usb hid type` and `hid scan` encode the input as the profile's reports and send them to the daemon over a Unix socket; the daemon answers the guest's interrupt IN polls with them

Daemon state files are stored in `~/.local/share/virsh-usb/`.

## Configuration

### libvirt connection

All `virsh` calls go to `qemu:///system` by default, since that is where
system VMs and the default storage pool live. Plain `virsh` would otherwise
default to `qemu:///session`, which has its own separate (usually empty) set of
domains. To use a different connection, set `VIRSH_DEFAULT_CONNECT_URI` (or
`LIBVIRT_DEFAULT_URI`) and it is honored instead:

```bash
VIRSH_DEFAULT_CONNECT_URI=qemu:///session virsh-usb attach
```

### Files

The tool stores data in:

- `~/.config/virsh-usb/last_vm` — last selected VM
- `~/.local/share/virsh-usb/drives.json` — virtual drive metadata
- `~/.local/share/virsh-usb/hid-devices.json` — virtual HID device metadata (devices stored without a `profile` are `raw`)
- `~/.local/share/virsh-usb/hid-<name>.*` — daemon state files (pid, port, socket, vhci port)

Virtual drive images are stored in libvirt's default storage pool, typically `/var/lib/libvirt/images/`.

## Troubleshooting

### "VM is not running"
The VM must be running (not paused or stopped) to attach or detach devices.

### "USB device not found"
Make sure the USB device is physically connected to your host. Run `lsusb` or `ls /sys/bus/usb/devices` to verify. If the interactive picker prints a warning about enumerating host devices, `/sys/bus/usb` is not readable on your system.

### "Permission denied" / libvirt access errors
Ensure your user is in the `libvirt` group (see Permissions above).

### Virtual drive not found in storage pool
If you see an error about a missing volume, check what's in the default pool:
```bash
virsh vol-list default
```

### HID device: "vhci_hcd sysfs directory not found"
The `vhci-hcd` module is not loaded. Load it manually:
```bash
sudo modprobe vhci-hcd
```
To load it automatically at boot, see the installation instructions above.

### HID device: "Failed to write to vhci_hcd attach"
Your user needs write access to the vhci_hcd sysfs files. Set that up as described in the Permissions section, then reload the module:
```bash
sudo modprobe -r vhci-hcd && sudo modprobe vhci-hcd
```

## License

MIT License — see LICENSE file for details.

## Author

Brian Donovan

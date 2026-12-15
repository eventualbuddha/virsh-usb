# NixOS module for the host side of virsh-usb's virtual HID devices. Import it
# as this flake's `nixosModules.default`. The binary itself comes from
# nix/home-manager.nix.
{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.programs.virsh-usb;
  coreutils = "${pkgs.coreutils}/bin";
in

{
  options.programs.virsh-usb = {
    # Defaults on: importing the module is the opt-in.
    virtualDevices.enable = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = "Load vhci-hcd and let a group attach virtual USB devices to it.";
    };

    virtualDevices.group = lib.mkOption {
      type = lib.types.str;
      default = "libvirtd";
      description = "Group allowed to attach and detach vhci_hcd ports.";
    };
  };

  config = lib.mkIf cfg.virtualDevices.enable {
    boot.kernelModules = [ "vhci-hcd" ];

    services.udev.extraRules = ''
      SUBSYSTEM=="platform", DRIVER=="vhci_hcd", RUN+="${coreutils}/chgrp ${cfg.virtualDevices.group} /sys%p/attach /sys%p/detach", RUN+="${coreutils}/chmod 0660 /sys%p/attach /sys%p/detach"
    '';
  };
}

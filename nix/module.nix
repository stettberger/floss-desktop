# NixOS module: run Floss instead of BlueZ.
#
# Floss consists of btmanagerd (org.chromium.bluetooth.Manager, one instance)
# and btadapterd (org.chromium.bluetooth, one instance per HCI), which
# btmanagerd starts itself via `systemctl start btadapterd@<virt>_<real>`.
# btadapterd opens the controller exclusively through HCI_CHANNEL_USER, so
# bluetoothd must not run at the same time.
flossPkgs:
{ config, lib, pkgs, ... }:

let
  cfg = config.services.floss;
  stateDir = "/var/lib/bluetooth";
in
{
  options.services.floss = {
    enable = lib.mkEnableOption "the Floss Bluetooth stack instead of BlueZ";

    package = lib.mkOption {
      type = lib.types.package;
      default = flossPkgs.${pkgs.stdenv.hostPlatform.system}.floss;
      defaultText = lib.literalExpression "floss";
      description = "The Floss package.";
    };

    migrateBluezPairings = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = ''
        On the first start, import pairings stored by BlueZ under
        ${stateDir}/<adapter>/<device>/info into Floss' bt_config.conf.
        Floss only runs its migration when it is switched from BlueZ to
        Floss, so this marks the daemon as "bluez" once and then switches it
        to Floss via the Manager D-Bus API.
      '';
    };

    sysprops = lib.mkOption {
      type = with lib.types; attrsOf (oneOf [ str int bool ]);
      default = { };
      example = { "bluetooth.core.le.min_connection_interval" = 6; };
      description = ''
        Floss sysprop overrides, written to
        ${stateDir}/sysprops.conf.d/nixos.conf (controller quirks etc.).
      '';
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [{
      assertion = !config.hardware.bluetooth.enable;
      message = "services.floss replaces BlueZ: set hardware.bluetooth.enable = false.";
    }];

    environment.systemPackages = [ cfg.package ];
    services.dbus.packages = [ cfg.package ];
    systemd.packages = [ cfg.package ];

    users.groups.bluetooth = { };

    systemd.tmpfiles.rules = [
      "d ${stateDir} 0700 root root -"
      "d ${stateDir}/sysprops.conf.d 0755 root root -"
      "d /run/bluetooth 0755 root root -"
    ];

    environment.etc."floss/sysprops.conf" = lib.mkIf (cfg.sysprops != { }) {
      text = lib.concatStringsSep "\n"
        (lib.mapAttrsToList (k: v:
          "${k}=${if lib.isBool v then lib.boolToString v else toString v}") cfg.sysprops) + "\n";
    };

    systemd.services.btmanagerd = {
      wantedBy = [ "bluetooth.target" ];
      # btmanagerd calls `systemctl` to start/stop btadapterd@ instances.
      path = [ config.systemd.package ];
      unitConfig.Conflicts = [ "bluetooth.service" ];
      preStart = lib.optionalString (cfg.sysprops != { }) ''
        ln -sf /etc/floss/sysprops.conf ${stateDir}/sysprops.conf.d/nixos.conf
      '' + lib.optionalString cfg.migrateBluezPairings ''
        if [ ! -e ${stateDir}/.nixos-floss-migrated ] && \
           [ -n "$(find ${stateDir} -mindepth 3 -maxdepth 3 -name info -print -quit)" ]; then
          echo bluez > ${stateDir}/bluetooth-daemon.current
          touch ${stateDir}/.nixos-floss-migrate-pending
        fi
      '';
      postStart = lib.optionalString cfg.migrateBluezPairings ''
        if [ -e ${stateDir}/.nixos-floss-migrate-pending ]; then
          ${pkgs.systemd}/bin/busctl --system call org.chromium.bluetooth.Manager \
            /org/chromium/bluetooth/Manager org.chromium.bluetooth.Manager \
            SetFlossEnabled b true
          rm ${stateDir}/.nixos-floss-migrate-pending
          touch ${stateDir}/.nixos-floss-migrated
        fi
      '';
    };

    systemd.services."btadapterd@" = {
      unitConfig.Conflicts = [ "bluetooth.service" ];
    };
  };
}

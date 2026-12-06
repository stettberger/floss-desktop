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

    bluezShim = {
      enable = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = ''
          Run floss-bluez-shim, which owns org.bluez and serves the BlueZ
          D-Bus API on top of Floss, so that GNOME, KDE, blueman,
          bluetoothctl and UPower keep working.
        '';
      };
      package = lib.mkOption {
        type = lib.types.package;
        default = flossPkgs.${pkgs.stdenv.hostPlatform.system}.floss-bluez-shim;
        defaultText = lib.literalExpression "floss-bluez-shim";
        description = "The shim package.";
      };
    };

    audio = {
      enable = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = ''
          Run floss-pipewire in every user session that runs PipeWire. It
          offers each headset Floss connects as a PipeWire sink and feeds
          Floss' A2DP PCM socket. Users who play audio over Bluetooth must
          be in the group `bluetooth-audio`, which owns the socket.
        '';
      };
      package = lib.mkOption {
        type = lib.types.package;
        default = flossPkgs.${pkgs.stdenv.hostPlatform.system}.floss-pipewire;
        defaultText = lib.literalExpression "floss-pipewire";
        description = "The floss-pipewire package.";
      };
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
    systemd.packages = [ cfg.package ];

    users.groups.bluetooth = { };
    # Floss' codec service (MMC: AAC); owns org.chromium.mmc.CodecManager.
    users.users.mmc_service = { isSystemUser = true; group = "mmc_service"; };
    users.groups.mmc_service = { };
    # Floss gives its PCM sockets to this group if it exists
    # (audio_hal_interface/a2dp_encoding_uipc.cc).
    users.groups.bluetooth-audio = lib.mkIf cfg.audio.enable { };

    systemd.tmpfiles.rules = [
      "d ${stateDir} 0700 root root -"
      "d ${stateDir}/sysprops.conf.d 0755 root root -"
      # Floss' device quirks; it looks for them only here.
      "L+ ${stateDir}/interop_database.conf - - - - ${cfg.package.src}/system/conf/interop_database.conf"
      "d /run/bluetooth 0755 root root -"
    ] ++ lib.optionals cfg.audio.enable [
      # Floss creates the sockets but not the directory.
      "d /run/bluetooth/audio 2770 root bluetooth-audio -"
    ];

    # Floss only reads keys under a [Sysprops] section
    # (sysprop/src/system_properties_chromeos.cc).
    environment.etc."floss/sysprops.conf" = lib.mkIf (cfg.sysprops != { }) {
      text = "[Sysprops]\n" + lib.concatStringsSep "\n"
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
          # Floss migrates every adapter directory, each pass overwriting
          # bt_config.conf in HashMap order (mgmt/src/migrate.rs): with
          # directories of old adapters, which pairings survive is random.
          # Keep only the present controller's directory in place.
          addr=$(${pkgs.bluez}/bin/btmgmt --index 0 info 2>/dev/null \
                 | ${pkgs.gawk}/bin/awk '$1 == "addr" { print toupper($2); exit }')
          if [ -n "$addr" ] && [ -d "${stateDir}/$addr" ]; then
            for d in ${stateDir}/*:*; do
              [ "$(basename "$d")" = "$addr" ] && continue
              mkdir -p /var/lib/bluetooth-other-adapters
              mv "$d" /var/lib/bluetooth-other-adapters/
            done
          fi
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

    # The package brings Floss' policies, MMC's included (mmc_service owns
    # its name, root and bluetooth may call it).
    services.dbus.packages = [ cfg.package ] ++ lib.optional cfg.audio.enable
      # btadapterd (root) calls back into floss-pipewire, a user's
      # connection; the default policy forbids method calls to it.
      (pkgs.writeTextDir "share/dbus-1/system.d/floss-pipewire.conf" ''
        <!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-BUS Bus Configuration 1.0//EN"
         "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
        <busconfig>
          <policy user="root">
            <allow send_interface="org.chromium.bluetooth.BluetoothMediaCallback"/>
            <allow send_interface="org.chromium.bluetooth.SocketManagerCallback"/>
            <allow send_interface="org.chromium.bluetooth.BluetoothCallback"/>
          </policy>
        </busconfig>
      '')
      ++ lib.optional cfg.bluezShim.enable
      (pkgs.writeTextDir "share/dbus-1/system.d/floss-bluez-shim.conf" ''
        <!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-BUS Bus Configuration 1.0//EN"
         "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
        <busconfig>
          <policy user="root">
            <allow own="org.bluez"/>
            <allow send_destination="org.bluez"/>
            <allow send_interface="org.bluez.Agent1"/>
          </policy>
          <policy context="default">
            <allow send_destination="org.bluez"/>
          </policy>
        </busconfig>
      '');

    systemd.services.floss-bluez-shim = lib.mkIf cfg.bluezShim.enable {
      description = "BlueZ D-Bus API on top of Floss";
      # Not bluetooth.target: a unit wanted by a target is ordered before it,
      # btmanagerd after it, and After=btmanagerd would close a cycle.
      wantedBy = [ "multi-user.target" ];
      after = [ "btmanagerd.service" ];
      requires = [ "btmanagerd.service" ];
      serviceConfig = {
        Type = "dbus";
        BusName = "org.bluez";
        ExecStart = lib.getExe cfg.bluezShim.package;
        Restart = "on-failure";
        ProtectSystem = "strict";
        ProtectHome = true;
        PrivateTmp = true;
        NoNewPrivileges = true;
        StateDirectory = "floss-bluez-shim";
      };
      unitConfig.Conflicts = [ "bluetooth.service" ];
    };

    systemd.user.services.floss-pipewire = lib.mkIf cfg.audio.enable {
      description = "PipeWire sinks for Bluetooth headsets on Floss";
      wantedBy = [ "pipewire.service" ];
      after = [ "pipewire.service" ];
      bindsTo = [ "pipewire.service" ];
      # Not for the display manager's session.
      unitConfig.ConditionUser = "!@system";
      serviceConfig = {
        ExecStart = lib.getExe cfg.audio.package;
        Restart = "on-failure";
        RestartSec = 2;
      };
    };

    # btadapterd asks it for an AAC encoder when a headset takes AAC; without
    # it, Floss stays with SBC.
    systemd.services.floss-mmc = {
      description = "Floss media codecs (MMC)";
      wantedBy = [ "bluetooth.target" ];
      before = [ "btmanagerd.service" ];
      unitConfig.Conflicts = [ "bluetooth.service" ];
      serviceConfig = {
        Type = "dbus";
        BusName = "org.chromium.mmc.CodecManager";
        ExecStart = "${cfg.package}/libexec/bluetooth/mmc_service";
        User = "mmc_service";
        Group = "mmc_service";
        # Codec sockets; btadapterd connects to them as group mmc_service.
        RuntimeDirectory = "mmc/sockets";
        RuntimeDirectoryMode = "0770";
        Restart = "on-failure";
        ProtectSystem = "strict";
        ProtectHome = true;
        PrivateTmp = true;
        PrivateDevices = true;
        PrivateNetwork = true;
        NoNewPrivileges = true;
      };
    };

    systemd.services."btadapterd@" = {
      unitConfig.Conflicts = [ "bluetooth.service" ];
      # The MMC codec sockets are mmc_service:mmc_service 0770, and the unit
      # drops CAP_DAC_OVERRIDE, so root alone does not get in (as on ChromeOS,
      # the group does).
      serviceConfig.SupplementaryGroups = [ "mmc_service" ];
    };
  };
}

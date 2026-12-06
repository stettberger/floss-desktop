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
  # Until 6.12.2026 the two parts were called floss-bluez-shim and
  # floss-pipewire.
  imports = [
    (lib.mkRenamedOptionModule [ "services" "floss" "bluezShim" "enable" ] [ "services" "floss" "desktopSystem" "enable" ])
    (lib.mkRenamedOptionModule [ "services" "floss" "bluezShim" "package" ] [ "services" "floss" "desktopSystem" "package" ])
    (lib.mkRenamedOptionModule [ "services" "floss" "audio" "enable" ] [ "services" "floss" "desktopUser" "enable" ])
    (lib.mkRenamedOptionModule [ "services" "floss" "audio" "package" ] [ "services" "floss" "desktopUser" "package" ])
  ];

  options.services.floss = {
    enable = lib.mkEnableOption "the Floss Bluetooth stack instead of BlueZ";

    package = lib.mkOption {
      type = lib.types.package;
      default = flossPkgs.${pkgs.stdenv.hostPlatform.system}.floss;
      defaultText = lib.literalExpression "floss";
      description = "The Floss package.";
    };

    desktopSystem = {
      enable = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = ''
          Run floss-desktop-system, which owns org.bluez and serves the BlueZ
          D-Bus API on top of Floss, so that GNOME, KDE, blueman,
          bluetoothctl and UPower keep working.
        '';
      };
      package = lib.mkOption {
        type = lib.types.package;
        default = flossPkgs.${pkgs.stdenv.hostPlatform.system}.floss-desktop-system;
        defaultText = lib.literalExpression "floss-desktop-system";
        description = "The floss-desktop-system package.";
      };
    };

    desktopUser = {
      enable = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = ''
          Run floss-desktop-user in every user session that runs PipeWire. It
          offers each headset Floss connects as a PipeWire sink and feeds
          Floss' A2DP PCM socket, and it serves file transfer with phones
          (org.bluez.obex) in place of obexd. Users who play audio over
          Bluetooth must be in the group `bluetooth-audio`, which owns the
          socket.
        '';
      };
      package = lib.mkOption {
        type = lib.types.package;
        default = flossPkgs.${pkgs.stdenv.hostPlatform.system}.floss-desktop-user;
        defaultText = lib.literalExpression "floss-desktop-user";
        description = "The floss-desktop-user package.";
      };
    };

    phoneAudio = lib.mkOption {
      type = lib.types.bool;
      default = cfg.desktopUser.enable;
      defaultText = lib.literalExpression "config.services.floss.desktopUser.enable";
      description = ''
        Let phones use this machine as speaker and hands-free set: music
        from the phone (A2DP sink, beside the source role for headsets) and
        calls (HFP hands-free, beside the audio gateway role). floss-desktop-user
        plays the phone's music and the caller as PipeWire playback streams
        named after the phone, sends the default microphone during calls,
        reports the phone's battery level and shows incoming calls.
      '';
    };

    echoCancel = lib.mkOption {
      type = lib.types.bool;
      default = cfg.phoneAudio && config.services.pipewire.enable;
      defaultText = lib.literalExpression
        "config.services.floss.phoneAudio && config.services.pipewire.enable";
      description = ''
        Echo cancellation for calls through a phone, for calls on the
        machine's own speakers and microphone. Adds a PipeWire echo-cancel
        node pair (WebRTC AEC; floss_echo_cancel_sink and
        floss_echo_cancel_source, both following the default devices);
        floss-desktop-user routes the call's playback and microphone
        through them. Without it, calls use the default devices directly.
      '';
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
    users.groups.bluetooth-audio = lib.mkIf cfg.desktopUser.enable { };

    systemd.tmpfiles.rules = [
      "d ${stateDir} 0700 root root -"
      "d ${stateDir}/sysprops.conf.d 0755 root root -"
      # Floss' device quirks; it looks for them only here.
      "L+ ${stateDir}/interop_database.conf - - - - ${cfg.package.src}/system/conf/interop_database.conf"
      "d /run/bluetooth 0755 root root -"
    ] ++ lib.optionals cfg.desktopUser.enable [
      # Floss creates the sockets but not the directory.
      "d /run/bluetooth/audio 2770 root bluetooth-audio -"
    ];

    # The pair floss-desktop-user's call streams target (pw.rs). Not a
    # default device (low priority); the capture side is passive, so the
    # microphone stays closed until a call uses the source. Noise
    # suppression and gain control stay off: only the echo goes.
    services.pipewire.extraConfig.pipewire."60-floss-echo-cancel" = lib.mkIf cfg.echoCancel {
      "context.modules" = [
        {
          name = "libpipewire-module-echo-cancel";
          args = {
            "library.name" = "aec/libspa-aec-webrtc";
            "aec.args" = {
              "webrtc.noise_suppression" = false;
              "webrtc.gain_control" = false;
              "webrtc.extended_filter" = true;
            };
            "capture.props" = {
              "node.name" = "floss_echo_cancel.capture";
              "node.passive" = true;
            };
            "source.props" = {
              "node.name" = "floss_echo_cancel_source";
              "node.description" = "Echo-cancelled microphone (calls)";
              "priority.session" = 1;
              "priority.driver" = 1;
            };
            "sink.props" = {
              "node.name" = "floss_echo_cancel_sink";
              "node.description" = "Echo-cancelled speakers (calls)";
              "priority.session" = 1;
              "priority.driver" = 1;
            };
            "playback.props" = {
              "node.name" = "floss_echo_cancel.playback";
              "node.passive" = true;
            };
          };
        }
      ];
    };

    services.floss.sysprops = lib.mkIf cfg.phoneAudio {
      "bluetooth.profile.a2dp.sink.enabled" = lib.mkDefault true;
      "bluetooth.profile.hfp.hf.enabled" = lib.mkDefault true;
    };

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
    services.dbus.packages = [ cfg.package ] ++ lib.optional cfg.desktopUser.enable
      # btadapterd (root) calls back into floss-desktop-user, a user's
      # connection; the default policy forbids method calls to it.
      (pkgs.writeTextDir "share/dbus-1/system.d/floss-desktop-user.conf" ''
        <!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-BUS Bus Configuration 1.0//EN"
         "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
        <busconfig>
          <policy user="root">
            <allow send_interface="org.chromium.bluetooth.BluetoothMediaCallback"/>
            <allow send_interface="org.chromium.bluetooth.SocketManagerCallback"/>
            <allow send_interface="org.chromium.bluetooth.BluetoothCallback"/>
            <allow send_interface="org.chromium.bluetooth.BatteryProviderCallback"/>
          </policy>
        </busconfig>
      '')
      ++ lib.optional cfg.desktopSystem.enable
      (pkgs.writeTextDir "share/dbus-1/system.d/floss-desktop-system.conf" ''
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

    systemd.services.floss-desktop-system = lib.mkIf cfg.desktopSystem.enable {
      description = "Floss on the desktop, system part: the BlueZ D-Bus API";
      # Not bluetooth.target: a unit wanted by a target is ordered before it,
      # btmanagerd after it, and After=btmanagerd would close a cycle.
      wantedBy = [ "multi-user.target" ];
      after = [ "btmanagerd.service" ];
      requires = [ "btmanagerd.service" ];
      serviceConfig = {
        Type = "dbus";
        BusName = "org.bluez";
        ExecStart = lib.getExe cfg.desktopSystem.package;
        Restart = "on-failure";
        ProtectSystem = "strict";
        ProtectHome = true;
        PrivateTmp = true;
        NoNewPrivileges = true;
        StateDirectory = "floss-desktop-system";
      };
      unitConfig.Conflicts = [ "bluetooth.service" ];
    };

    systemd.user.services.floss-desktop-user = lib.mkIf cfg.desktopUser.enable {
      description = "Floss on the desktop, user part: audio, file transfer";
      wantedBy = [ "pipewire.service" ];
      after = [ "pipewire.service" ];
      bindsTo = [ "pipewire.service" ];
      # Not for the display manager's session.
      unitConfig.ConditionUser = "!@system";
      serviceConfig = {
        ExecStart = lib.getExe cfg.desktopUser.package;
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

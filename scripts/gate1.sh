#!/usr/bin/env bash
# Gate 1: Floss + floss-bluez-shim on this (non-NixOS) machine's real
# controller, without installing anything.
#
#   scripts/gate1.sh up      build (as you), then via sudo: back up
#                            /var/lib/bluetooth, block bluetoothd, start
#                            Floss and the shim from the Nix store; then,
#                            as you, floss-pipewire (headsets as PipeWire
#                            sinks) as a transient user unit
#   scripts/gate1.sh down    via sudo: stop them, restore /var/lib/bluetooth,
#                            remove everything "up" added
#   scripts/gate1.sh update  while up: build again and restart everything
#                            on the new builds; keeps /var/lib/bluetooth,
#                            so pairings made under Floss stay
#   scripts/gate1.sh status  (as you) what runs, what org.bluez shows
#
# What "up" touches:
#   /run/systemd/system/{btmanagerd,btadapterd@,floss-bluez-shim,floss-mmc}.service
#   /run/bluetooth/audio                            (Floss' PCM sockets; group
#                                                    of the calling user)
#   systemctl mask --runtime bluetooth.service     (both gone after a reboot)
#   systemctl --user mask --runtime obex.service   (floss-pipewire takes
#                                                    org.bluez.obex)
#   /etc/dbus-1/system.d/floss-gate1-*.conf         (D-Bus reads no /run)
#   /var/lib/bluetooth                              (Floss writes its config
#                                                    there; backed up first)
#   /var/lib/floss-gate1/                           (backup, shim state,
#                                                    pairings of absent adapters)
# "down" removes all of it and restores /var/lib/bluetooth from the backup.
# It does not start bluetoothd; `systemctl start bluetooth` does that.
set -euo pipefail

STATE=/var/lib/floss-gate1
BACKUP=$STATE/var-lib-bluetooth.tar
UNITS=/run/systemd/system
POLICY=/etc/dbus-1/system.d
here=$(cd "$(dirname "$0")/.." && pwd)

die() { echo "gate1: $*" >&2; exit 1; }
say() { echo "gate1: $*"; }

as_root() {
    # Build as the calling user (root's Nix may differ), then come back as root
    # with the store paths.
    local cmd=$1
    [ "$(id -u)" -eq 0 ] && die "run as your user; the script calls sudo itself"
    say "building Floss and the shim"
    local floss shim audio src
    floss=$(nix build --no-link --print-out-paths "$here#floss")
    shim=$(nix build --no-link --print-out-paths "$here#floss-bluez-shim")
    audio=$(nix build --no-link --print-out-paths "$here#floss-pipewire")
    src=$(nix build --no-link --print-out-paths "$here#floss.src")
    # Ask for the password first: floss-pipewire stays up until sudo works.
    sudo -v
    [ "$cmd" != up ] && systemctl --user stop floss-pipewire.service 2>/dev/null || true
    sudo "$here/scripts/gate1.sh" "_$cmd" "$floss" "$shim" "$(id -gn)" "$src"
    if [ "$cmd" = down ]; then
        systemctl --user unmask --runtime obex.service 2>/dev/null || true
    else
        # obexd cannot work under Floss (kernel sockets, bluetoothd's
        # ProfileManager1); floss-pipewire serves org.bluez.obex instead.
        systemctl --user mask --runtime --now obex.service 2>/dev/null || true
        say "starting floss-pipewire in your session"
        systemctl --user reset-failed floss-pipewire.service 2>/dev/null || true
        systemd-run --user --quiet --unit=floss-pipewire -p Restart=on-failure \
            -p RestartSec=2 "$audio/bin/floss-pipewire"
        say "its log: journalctl --user -u floss-pipewire -f"
    fi
}

stop_floss() {
    systemctl stop floss-bluez-shim.service btmanagerd.service 2>/dev/null || true
    systemctl stop 'btadapterd@*.service' 2>/dev/null || true
    systemctl stop floss-mmc.service 2>/dev/null || true
}

# D-Bus policies, units and the audio directory for these store paths.
install_floss() {
    local floss=$1 shim=$2 group=$3 src=$4
    # Floss' device quirks, from its source; it looks for them only in
    # /var/lib/bluetooth ('down' restores the backup, dropping the link).
    if [ -f "$src/system/conf/interop_database.conf" ]; then
        ln -sfn "$src/system/conf/interop_database.conf" /var/lib/bluetooth/interop_database.conf
    fi
    say "D-Bus policies"
    install -m 0644 "$floss/share/dbus-1/system.d/org.chromium.bluetooth.conf" \
        "$POLICY/floss-gate1-org.chromium.bluetooth.conf"
    cat > "$POLICY/floss-gate1-shim.conf" <<'EOF'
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
EOF
    # Floss (root) calls back into floss-pipewire, a user's connection; the
    # default policy forbids method calls to it.
    cat > "$POLICY/floss-gate1-audio.conf" <<'EOF'
<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-BUS Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <policy user="root">
    <allow send_interface="org.chromium.bluetooth.BluetoothMediaCallback"/>
    <allow send_interface="org.chromium.bluetooth.SocketManagerCallback"/>
    <allow send_interface="org.chromium.bluetooth.BluetoothCallback"/>
  </policy>
</busconfig>
EOF
    # MMC: Floss' out-of-process codecs (AAC). Root here, so gate1 needs no
    # system user; the NixOS module runs it as its own user.
    cat > "$POLICY/floss-gate1-mmc.conf" <<'EOF'
<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-BUS Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <policy user="root">
    <allow own="org.chromium.mmc.CodecManager"/>
    <allow send_destination="org.chromium.mmc.CodecManager"/>
  </policy>
</busconfig>
EOF
    busctl call org.freedesktop.DBus /org/freedesktop/DBus org.freedesktop.DBus ReloadConfig

    say "units in $UNITS"
    for u in btmanagerd.service btadapterd@.service; do
        sed 's/^\[Unit\]$/[Unit]\nConflicts=bluetooth.service/' \
            "$floss/lib/systemd/system/$u" > "$UNITS/$u"
    done
    cat > "$UNITS/floss-bluez-shim.service" <<EOF
[Unit]
Description=BlueZ D-Bus API on top of Floss (gate1)
After=btmanagerd.service
Requires=btmanagerd.service
Conflicts=bluetooth.service

[Service]
Type=dbus
BusName=org.bluez
ExecStart=$shim/bin/floss-bluez-shim
Environment=RUST_LOG=floss_bluez_shim=debug,info
Environment=STATE_DIRECTORY=$STATE/shim
Restart=on-failure
EOF
    cat > "$UNITS/floss-mmc.service" <<EOF
[Unit]
Description=Floss media codecs (MMC, gate1)
Conflicts=bluetooth.service

[Service]
Type=dbus
BusName=org.chromium.mmc.CodecManager
ExecStart=$floss/libexec/bluetooth/mmc_service
RuntimeDirectory=mmc/sockets
Restart=on-failure
EOF
    install -d -m 0700 "$STATE/shim"
    install -d -m 0755 /run/bluetooth
    # Floss creates its PCM sockets here with mode 0770 and gives them to
    # group bluetooth-audio if that exists; otherwise the setgid directory
    # passes on its group, the calling user's.
    getent group bluetooth-audio >/dev/null && group=bluetooth-audio
    install -d -m 2770 -o root -g "$group" /run/bluetooth/audio
    systemctl daemon-reload
}

do_up() {
    local floss=$1 shim=$2 group=$3 src=$4
    [ -x "$floss/libexec/bluetooth/btmanagerd" ] || die "no btmanagerd in $floss"
    [ -x "$shim/bin/floss-bluez-shim" ] || die "no shim in $shim"
    [ -e "$BACKUP" ] && die "$BACKUP exists: already up? Run 'down' first."
    compgen -G '/sys/class/bluetooth/hci*' >/dev/null || die "no Bluetooth controller"

    say "blocking bluetoothd (runtime mask, until down or reboot)"
    systemctl mask --runtime bluetooth.service
    systemctl stop bluetooth.service 2>/dev/null || true

    say "backing up /var/lib/bluetooth to $BACKUP"
    install -d -m 0700 "$STATE"
    tar -C /var/lib -cpf "$BACKUP" bluetooth

    # Floss' migration (mgmt/src/migrate.rs) handles every adapter directory
    # under /var/lib/bluetooth, each one overwriting bt_config.conf, in
    # HashMap order: with directories of old adapters, which pairings survive
    # is random. Leave only the present controller's directory for it; down
    # restores the others with the backup.
    local addr
    addr=$(btmgmt --index 0 info 2>/dev/null | awk '$1 == "addr" { print toupper($2); exit }')
    if [ -n "$addr" ] && [ -d "/var/lib/bluetooth/$addr" ]; then
        install -d -m 0700 "$STATE/other-adapters"
        for d in /var/lib/bluetooth/*:*; do
            [ "$(basename "$d")" = "$addr" ] && continue
            say "setting aside pairings of adapter $(basename "$d") (not present)"
            mv "$d" "$STATE/other-adapters/"
        done
    else
        say "warning: controller address unknown, migrating all adapter directories"
    fi

    # btadapterd takes the controller through HCI_CHANNEL_USER, which the
    # kernel refuses while the device is up.
    for h in /sys/class/bluetooth/hci*; do
        btmgmt --index "${h##*hci}" power off >/dev/null 2>&1 || true
    done

    install_floss "$floss" "$shim" "$group" "$src"

    # Pairings stored by BlueZ: Floss imports them only when it is switched
    # from BlueZ to Floss (see nix/module.nix).
    local migrate=
    if [ -n "$(find /var/lib/bluetooth -mindepth 3 -maxdepth 3 -name info -print -quit)" ]; then
        echo bluez > /var/lib/bluetooth/bluetooth-daemon.current
        migrate=1
    fi

    say "starting the codec service and btmanagerd"
    systemctl start floss-mmc.service
    systemctl start btmanagerd.service
    if [ -n "$migrate" ]; then
        say "importing BlueZ pairings (SetFlossEnabled)"
        busctl --system call org.chromium.bluetooth.Manager /org/chromium/bluetooth/Manager \
            org.chromium.bluetooth.Manager SetFlossEnabled b true || say "migration call failed"
    fi
    say "starting the shim"
    systemctl start floss-bluez-shim.service
    say "up. Logs: journalctl -u btmanagerd -u 'btadapterd@*' -u floss-bluez-shim -f"
    say "back to before: scripts/gate1.sh down"
}

do_down() {
    say "stopping Floss and the shim"
    stop_floss
    rm -f "$UNITS/btmanagerd.service" "$UNITS/btadapterd@.service" "$UNITS/floss-bluez-shim.service" \
        "$UNITS/floss-mmc.service"
    rm -rf /run/bluetooth/audio
    systemctl daemon-reload
    systemctl reset-failed 'btadapterd@*' btmanagerd floss-bluez-shim floss-mmc 2>/dev/null || true

    rm -f "$POLICY/floss-gate1-org.chromium.bluetooth.conf" "$POLICY/floss-gate1-shim.conf" \
        "$POLICY/floss-gate1-audio.conf" "$POLICY/floss-gate1-mmc.conf"
    busctl call org.freedesktop.DBus /org/freedesktop/DBus org.freedesktop.DBus ReloadConfig

    if [ -e "$BACKUP" ]; then
        say "restoring /var/lib/bluetooth"
        local keep
        keep=$STATE/floss-wrote-$(date +%Y%m%d-%H%M%S).tar
        tar -C /var/lib -cpf "$keep" bluetooth   # what Floss left, for a look
        rm -rf /var/lib/bluetooth
        tar -C /var/lib -xpf "$BACKUP"
        mv "$BACKUP" "$STATE/var-lib-bluetooth.restored-$(date +%Y%m%d-%H%M%S).tar"
        rm -rf "$STATE/other-adapters"   # restored with the backup
        say "kept: $keep and the restored backup in $STATE"
    else
        say "no backup at $BACKUP; /var/lib/bluetooth left as it is"
    fi

    systemctl unmask --runtime bluetooth.service
    say "down. bluetoothd is not started; 'sudo systemctl start bluetooth' if you want it."
}

# New builds while up: swap the units over to them and restart, keeping
# /var/lib/bluetooth and with it the pairings made under Floss.
do_update() {
    local floss=$1 shim=$2 group=$3 src=$4
    [ -x "$floss/libexec/bluetooth/btmanagerd" ] || die "no btmanagerd in $floss"
    [ -x "$shim/bin/floss-bluez-shim" ] || die "no shim in $shim"
    [ -e "$BACKUP" ] || die "not up; use 'up'"
    say "stopping Floss and the shim"
    stop_floss
    install_floss "$floss" "$shim" "$group" "$src"
    say "starting the codec service, btmanagerd and the shim"
    systemctl start floss-mmc.service
    systemctl start btmanagerd.service
    systemctl start floss-bluez-shim.service
    say "updated to $floss"
}

do_status() {
    systemctl --no-pager --lines=0 status btmanagerd 'btadapterd@*' floss-bluez-shim floss-mmc bluetooth 2>/dev/null \
        | grep -E '^[●○×]|Active:' || true
    systemctl --user --no-pager --lines=0 status floss-pipewire 2>/dev/null \
        | grep -E '^[●○×]|Active:' || true
    pw-cli ls Node 2>/dev/null | grep -A0 'floss_output' || true
    rfkill list bluetooth || true
    busctl --system tree org.bluez 2>/dev/null || echo "org.bluez: not on the bus"
}

case "${1:-}" in
    up) as_root up ;;
    down) as_root down ;;
    update) as_root update ;;
    status) do_status ;;
    _up) [ "$(id -u)" -eq 0 ] || die "internal"; do_up "$2" "$3" "$4" "${5:-}" ;;
    _down) [ "$(id -u)" -eq 0 ] || die "internal"; do_down ;;
    _update) [ "$(id -u)" -eq 0 ] || die "internal"; do_update "$2" "$3" "$4" "${5:-}" ;;
    *) sed -n '2,15p' "$0" | sed 's/^# \{0,1\}//'; exit 2 ;;
esac

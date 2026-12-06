# Test script for differential.nix (runs in the NixOS test driver).
import json
import os

machines_ = {"bluez": bluez, "floss": floss}  # noqa: F821 (driver globals)
PEER = "/org/bluez/hci0/dev_F0_F0_F0_F0_F0_01"
ADAPTER = "/org/bluez/hci0"

# Properties clients act on: a mismatch here fails the test.
CORE = {
    "org.bluez.Adapter1": ["Address", "AddressType", "Alias", "Powered", "Discoverable",
                           "Pairable", "Discovering"],
    "org.bluez.Device1": ["Address", "AddressType", "Name", "Alias", "Paired", "Bonded",
                          "Trusted", "Blocked", "Connected", "Adapter"],
}
# Known gaps of the shim, listed in the report but not failing the test.
KNOWN_GAP_PATH = ("/service",)  # GATT objects (service/char/desc): not in the shim yet
# Change with radio conditions or timing; never compared by value.
VOLATILE = {"RSSI", "TxPower", "ManufacturerData", "ServiceData", "AdvertisingFlags"}


def unwrap(v):
    """busctl --json=short gives {"type": .., "data": ..} for variants."""
    if isinstance(v, dict) and set(v) == {"type", "data"}:
        return unwrap(v["data"])
    if isinstance(v, list):
        return [unwrap(x) for x in v]
    if isinstance(v, dict):
        return {k: unwrap(x) for k, x in v.items()}
    return v


def snapshot(m):
    out = m.succeed(
        "busctl --system --json=short call org.bluez / org.freedesktop.DBus.ObjectManager GetManagedObjects"
    )
    objs = unwrap(json.loads(out)["data"][0])
    # Standard interfaces bluetoothd lists and zbus does not (or vice versa)
    # say nothing about the BlueZ API.
    skip = {"org.freedesktop.DBus.Introspectable", "org.freedesktop.DBus.Properties",
            "org.freedesktop.DBus.Peer"}
    return {p: {i: props for i, props in ifaces.items() if i not in skip} for p, ifaces in objs.items()}


def step(name, cmd, timeout=60):
    """Runs cmd on both machines and records whether it worked."""
    results = {}
    for n, m in machines_.items():
        status, out = m.execute(f"timeout {timeout} sh -c {json.dumps(cmd)}")
        results[n] = (status, out.strip())
    return results


def diagnose(m):
    print(m.execute(
        "btmgmt --index 0 info; timeout 10 btmgmt --index 0 find -l; "
        "journalctl -u bluetooth -u floss-desktop-system -u bumble-vhci --no-pager | tail -40"
    )[1])


def expect(label, cmd, timeout=30, fails=False):
    """Waits on each machine; records a miss instead of aborting."""
    for n, m in machines_.items():
        try:
            if fails:
                m.wait_until_fails(cmd, timeout=timeout)
            else:
                m.wait_until_succeeds(cmd, timeout=timeout)
        except Exception:
            report.append(f"  {n}: expected within {timeout}s, did not happen: {label}")
            core_failures.append(f"{n}: {label}")


def wait_both(cmd, timeout=60):
    for m in machines_.values():
        try:
            m.wait_until_succeeds(cmd, timeout=timeout)
        except Exception:
            diagnose(m)
            raise


report = []
core_failures = []


def compare(label, results=None):
    report.append(f"\n=== {label} ===")
    if results:
        for n, (status, out) in results.items():
            report.append(f"  {n}: exit {status}" + (f": {out[:200]}" if out else ""))
        if (results["bluez"][0] == 0) != (results["floss"][0] == 0):
            core_failures.append(f"{label}: bluez exit {results['bluez'][0]}, floss exit {results['floss'][0]}")
    a, b = snapshot(bluez), snapshot(floss)  # noqa: F821
    for path in sorted(set(a) | set(b)):
        if path not in b:
            report.append(f"  only bluez: {path} {sorted(a[path])}")
            if any(g in path for g in KNOWN_GAP_PATH):
                continue
            if path.startswith(ADAPTER):
                core_failures.append(f"{label}: {path} missing on floss")
            continue
        if path not in a:
            report.append(f"  only floss: {path} {sorted(b[path])}")
            if path.startswith(ADAPTER):
                core_failures.append(f"{label}: {path} only on floss")
            continue
        for iface in sorted(set(a[path]) | set(b[path])):
            if iface not in b[path] or iface not in a[path]:
                side = "bluez" if iface in a[path] else "floss"
                report.append(f"  {path}: interface {iface} only on {side}")
                if iface in CORE:
                    core_failures.append(f"{label}: {path} {iface} only on {side}")
                continue
            pa, pb = a[path][iface], b[path][iface]
            for prop in sorted(set(pa) | set(pb)):
                if prop not in pb or prop not in pa:
                    side = "bluez" if prop in pa else "floss"
                    val = pa.get(prop, pb.get(prop))
                    report.append(f"  {path} {iface}.{prop} only on {side} ({json.dumps(val)[:80]})")
                    if prop in CORE.get(iface, []):
                        core_failures.append(f"{label}: {iface}.{prop} only on {side}")
                elif prop not in VOLATILE and pa[prop] != pb[prop]:
                    report.append(f"  {path} {iface}.{prop}: bluez={json.dumps(pa[prop])[:80]} "
                                  f"floss={json.dumps(pb[prop])[:80]}")
                    if prop in CORE.get(iface, []):
                        core_failures.append(f"{label}: {iface}.{prop} bluez={pa[prop]} floss={pb[prop]}")


start_all()
bluez.wait_for_unit("bluetooth.service")  # noqa: F821
floss.wait_for_unit("floss-desktop-system.service")  # noqa: F821
wait_both(f"busctl --system introspect org.bluez {ADAPTER}")

adapter = "busctl --system {} org.bluez " + ADAPTER + " org.bluez.Adapter1 {}"
device = "busctl --system {} org.bluez " + PEER + " org.bluez.Device1 {}"

try:
    r = step("power on", "bluetoothctl power on")
    wait_both(adapter.format("get-property", "Powered") + " | grep -q true", timeout=120)
    compare("powered on", r)
    r = step("alias", "bluetoothctl system-alias difftest")
    wait_both(adapter.format("get-property", "Alias") + " | grep -q difftest")
    compare("alias set", r)

    # Discovery belongs to the D-Bus client that started it (bluetoothd stops it
    # when that client leaves), so scan from a client that stays.
    r = step("agent", "systemctl start test-agent")
    expect("agent registered", "grep -q registered /run/test-agent.log")
    compare("agent registered", r)

    r = step("discovery", "systemd-run --unit=scan bluetoothctl --timeout 300 scan on")
    wait_both(device.format("get-property", "Name") + " | grep -q bumble-peer")
    compare("peer discovered (discovering)", r)
    # bluetoothd scans as long as the client wants; Floss' own discovery
    # ends by itself after a while.
    floss.sleep(40)  # noqa: F821
    expect("still discovering while the client stays",
           adapter.format("get-property", "Discovering") + " | grep -q true", timeout=5)
    compare("40 s later, client still there")
    r = step("stop discovery by ending the client", "systemctl stop scan")
    expect("discovery stops when its client leaves",
           adapter.format("get-property", "Discovering") + " | grep -q false", timeout=20)
    compare("discovery client gone", r)

    r = step("pair", device.format("--timeout=60 call", "Pair"), timeout=70)
    compare("after Pair()", r)
    calls = {n: m.succeed("grep -v registered /run/test-agent.log || true").split()
             for n, m in machines_.items()}
    report.append(f"  agent calls: bluez={calls['bluez']} floss={calls['floss']}")
    # Known: bluetoothd asks RequestAuthorization for Just Works it started
    # itself (Linux >= 6.10 hands that to user space); Floss pairs without
    # asking and the shim never sees a question. Reported, not failed.

    r = step("trust", device.format("set-property", "Trusted b true"))
    compare("after Trusted=true", r)

    r = step("disconnect", device.format("call", "Disconnect"))
    expect("disconnected", device.format("get-property", "Connected") + " | grep -q false")
    compare("after Disconnect()", r)

    r = step("remove", adapter.format("call", f"RemoveDevice o {PEER}"))
    # bluetoothd answers Introspect for any path; ask the object itself.
    expect("device object gone", device.format("get-property", "Address"), fails=True)
    compare("after RemoveDevice()", r)

    r = step("power off", "bluetoothctl power off")
    expect("powered off", adapter.format("get-property", "Powered") + " | grep -q false")
    compare("powered off", r)

finally:
    text = "\n".join(report)
    text += "\n\n=== core differences ===\n" + ("\n".join(core_failures) or "none") + "\n"
    print(text)
    out = os.environ.get("out")
    if out:
        with open(os.path.join(out, "differential-report.txt"), "w") as f:
            f.write(text)
    with open("differential-report.txt", "w") as f:
        f.write(text)
assert not core_failures, "core differences, see report"

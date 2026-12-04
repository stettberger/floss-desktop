# floss

BlueZ auf dem Linux-Desktop durch Floss (Android/ChromeOS-Bluetooth-Stack)
ersetzen.

Bausteine:

- `upstream/` – Floss-Quellen (Checkout, nicht eingecheckt)
- `shim/` – `org.bluez` → `org.chromium.bluetooth` (Rust, zbus)
- `spa-floss/` – PipeWire-SPA-Plugin für Audio über Floss
- `nix/` – Derivation und NixOS-Modul

Plan und Checkliste: [PLAN.md](PLAN.md).

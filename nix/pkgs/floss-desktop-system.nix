# Floss on the desktop, system part (../../system): org.bluez on Floss.
{ lib, rustPlatform, dbus }:

rustPlatform.buildRustPackage {
  pname = "floss-desktop-system";
  version = "0.1.0";
  src = lib.cleanSource ../../system;
  cargoLock.lockFile = ../../system/Cargo.lock;
  # The tests start a private dbus-daemon.
  nativeCheckInputs = [ dbus ];
  meta = {
    description = "BlueZ D-Bus API (org.bluez) on top of the Floss Bluetooth stack";
    license = lib.licenses.asl20;
    mainProgram = "floss-desktop-system";
  };
}

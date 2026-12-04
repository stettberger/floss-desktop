# Our org.bluez → Floss shim (../../shim).
{ lib, rustPlatform, dbus }:

rustPlatform.buildRustPackage {
  pname = "floss-bluez-shim";
  version = "0.1.0";
  src = lib.cleanSource ../../shim;
  cargoLock.lockFile = ../../shim/Cargo.lock;
  # The tests start a private dbus-daemon.
  nativeCheckInputs = [ dbus ];
  meta = {
    description = "BlueZ D-Bus API (org.bluez) on top of the Floss Bluetooth stack";
    license = lib.licenses.asl20;
    mainProgram = "floss-bluez-shim";
  };
}

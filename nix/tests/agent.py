"""A BlueZ agent for the VM tests: registers as default agent (capability
from argv[1], default NoInputNoOutput), accepts everything and appends each
call to /run/test-agent.log, so tests can compare which questions the stack
asked. Passkeys go to /run/test-agent-values.log ("DisplayPasskey 123456"),
so a test can hand them to the remote device."""

import sys

import dbus
import dbus.service
from dbus.mainloop.glib import DBusGMainLoop
from gi.repository import GLib

LOG = "/run/test-agent.log"
VALUES = "/run/test-agent-values.log"
PATH = "/test/agent"


def log(line):
    with open(LOG, "a") as f:
        f.write(line + "\n")
    print(line, flush=True)


def value(line):
    with open(VALUES, "a") as f:
        f.write(line + "\n")


class Agent(dbus.service.Object):
    @dbus.service.method("org.bluez.Agent1", in_signature="", out_signature="")
    def Release(self):
        log("Release")

    @dbus.service.method("org.bluez.Agent1", in_signature="os", out_signature="")
    def AuthorizeService(self, device, uuid):
        log(f"AuthorizeService {uuid}")

    @dbus.service.method("org.bluez.Agent1", in_signature="o", out_signature="s")
    def RequestPinCode(self, device):
        log("RequestPinCode")
        return "0000"

    @dbus.service.method("org.bluez.Agent1", in_signature="o", out_signature="u")
    def RequestPasskey(self, device):
        log("RequestPasskey")
        return dbus.UInt32(0)

    @dbus.service.method("org.bluez.Agent1", in_signature="ouq", out_signature="")
    def DisplayPasskey(self, device, passkey, entered):
        log("DisplayPasskey")
        value(f"DisplayPasskey {int(passkey):06d} {device}")

    @dbus.service.method("org.bluez.Agent1", in_signature="os", out_signature="")
    def DisplayPinCode(self, device, pincode):
        log("DisplayPinCode")

    @dbus.service.method("org.bluez.Agent1", in_signature="ou", out_signature="")
    def RequestConfirmation(self, device, passkey):
        log("RequestConfirmation")
        value(f"RequestConfirmation {int(passkey):06d} {device}")

    @dbus.service.method("org.bluez.Agent1", in_signature="o", out_signature="")
    def RequestAuthorization(self, device):
        log("RequestAuthorization")

    @dbus.service.method("org.bluez.Agent1", in_signature="", out_signature="")
    def Cancel(self):
        log("Cancel")


def main():
    DBusGMainLoop(set_as_default=True)
    bus = dbus.SystemBus()
    Agent(bus, PATH)
    manager = dbus.Interface(bus.get_object("org.bluez", "/org/bluez"), "org.bluez.AgentManager1")
    manager.RegisterAgent(PATH, sys.argv[1] if len(sys.argv) > 1 else "NoInputNoOutput")
    manager.RequestDefaultAgent(PATH)
    log("registered")
    GLib.MainLoop().run()


if __name__ == "__main__":
    main()

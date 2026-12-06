"""A serial port profile registered through org.bluez.ProfileManager1, as a
BlueZ program would (cf. BlueZ' test/test-profile), for the ProfileManager1
VM test.

On every connection it writes "ping from floss" and logs each line it gets
back to LOG ("got: ..."); RequestDisconnection closes the connection.
"""

import os

import dbus
import dbus.mainloop.glib
import dbus.service
from gi.repository import GLib

LOG = "/run/spp-profile.log"
SPP = "00001101-0000-1000-8000-00805f9b34fb"


def log(msg):
    with open(LOG, "a") as f:
        f.write(msg + "\n")
    print(msg, flush=True)


class Profile(dbus.service.Object):
    def __init__(self, bus, path):
        super().__init__(bus, path)
        self.conns = {}

    @dbus.service.method("org.bluez.Profile1", in_signature="", out_signature="")
    def Release(self):
        log("release")

    @dbus.service.method("org.bluez.Profile1", in_signature="oha{sv}", out_signature="")
    def NewConnection(self, device, fd, props):
        fd = fd.take()
        log(f"connection from {device}")
        os.write(fd, b"ping from floss\n")

        def on_data(_source, _cond):
            try:
                data = os.read(fd, 1024)
            except OSError:
                data = b""
            if not data:
                log(f"closed {device}")
                self.conns.pop(str(device), None)
                os.close(fd)
                return False
            for line in data.decode(errors="replace").splitlines():
                log(f"got: {line}")
            return True

        watch = GLib.io_add_watch(fd, GLib.IO_IN | GLib.IO_HUP | GLib.IO_ERR, on_data)
        self.conns[str(device)] = (fd, watch)

    @dbus.service.method("org.bluez.Profile1", in_signature="o", out_signature="")
    def RequestDisconnection(self, device):
        log(f"disconnect {device}")
        conn = self.conns.pop(str(device), None)
        if conn:
            GLib.source_remove(conn[1])
            os.close(conn[0])


def main():
    dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
    bus = dbus.SystemBus()
    Profile(bus, "/test/spp")
    manager = dbus.Interface(bus.get_object("org.bluez", "/org/bluez"), "org.bluez.ProfileManager1")
    manager.RegisterProfile("/test/spp", SPP, {
        "Name": "Test serial",
        "RequireAuthentication": dbus.Boolean(True),
    })
    log("registered")
    GLib.MainLoop().run()


if __name__ == "__main__":
    main()

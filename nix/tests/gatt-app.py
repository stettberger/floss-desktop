"""A BlueZ GATT server application and LE advertisement (as in BlueZ'
test/example-gatt-server and example-advertisement), written with dbus-fast.

Service APP_SERVICE with one characteristic APP_CHAR (read, write,
notify): reads give "server", writes are logged, and while notifications
are on its Value changes to "n1", "n2", ... twice a second. Everything it
sees goes to LOG."""

import asyncio

from dbus_fast import BusType, Message, MessageType, Variant
from dbus_fast.aio import MessageBus
from dbus_fast.service import PropertyAccess, ServiceInterface, dbus_property, method

APP_SERVICE = "12345678-1234-5678-1234-56789abcfe00"
APP_CHAR = "12345678-1234-5678-1234-56789abcfe01"
LOG = "/run/gatt-app.log"


def log(line):
    print(line, flush=True)
    with open(LOG, "a") as f:
        f.write(line + "\n")


class Service(ServiceInterface):
    def __init__(self):
        super().__init__("org.bluez.GattService1")

    @dbus_property(access=PropertyAccess.READ)
    def UUID(self) -> "s":
        return APP_SERVICE

    @dbus_property(access=PropertyAccess.READ)
    def Primary(self) -> "b":
        return True


class Characteristic(ServiceInterface):
    def __init__(self):
        super().__init__("org.bluez.GattCharacteristic1")
        self.value = b"server"
        self.task = None

    @dbus_property(access=PropertyAccess.READ)
    def UUID(self) -> "s":
        return APP_CHAR

    @dbus_property(access=PropertyAccess.READ)
    def Service(self) -> "o":
        return "/app/service0"

    @dbus_property(access=PropertyAccess.READ)
    def Flags(self) -> "as":
        return ["read", "write", "notify"]

    @dbus_property(access=PropertyAccess.READ)
    def Value(self) -> "ay":
        return self.value

    @method()
    def ReadValue(self, options: "a{sv}") -> "ay":
        log(f"read by {options.get('device').value if 'device' in options else '?'}")
        return b"server"

    @method()
    def WriteValue(self, value: "ay", options: "a{sv}"):
        kind = options["type"].value if "type" in options else "?"
        log(f"written {bytes(value).decode(errors='replace')} ({kind})")

    @method()
    def StartNotify(self):
        log("start_notify")

        async def tick():
            n = 0
            while True:
                await asyncio.sleep(0.5)
                n += 1
                self.value = f"n{n}".encode()
                self.emit_properties_changed({"Value": self.value})

        self.task = asyncio.get_running_loop().create_task(tick())

    @method()
    def StopNotify(self):
        log("stop_notify")
        if self.task:
            self.task.cancel()


class ObjectManager(ServiceInterface):
    """What bluetoothd reads at RegisterApplication."""

    def __init__(self):
        super().__init__("org.freedesktop.DBus.ObjectManager")

    @method()
    def GetManagedObjects(self) -> "a{oa{sa{sv}}}":
        return {
            "/app/service0": {
                "org.bluez.GattService1": {"UUID": Variant("s", APP_SERVICE), "Primary": Variant("b", True)},
            },
            "/app/service0/char0": {
                "org.bluez.GattCharacteristic1": {
                    "UUID": Variant("s", APP_CHAR),
                    "Service": Variant("o", "/app/service0"),
                    "Flags": Variant("as", ["read", "write", "notify"]),
                },
            },
        }


class Advertisement(ServiceInterface):
    def __init__(self):
        super().__init__("org.bluez.LEAdvertisement1")

    @dbus_property(access=PropertyAccess.READ)
    def Type(self) -> "s":
        return "peripheral"

    @dbus_property(access=PropertyAccess.READ)
    def ServiceUUIDs(self) -> "as":
        return [APP_SERVICE]

    @dbus_property(access=PropertyAccess.READ)
    def LocalName(self) -> "s":
        return "floss-app"

    @method()
    def Release(self):
        log("advertisement released")


async def call(bus, path, iface, member, signature, body):
    reply = await bus.call(
        Message(destination="org.bluez", path=path, interface=iface, member=member, signature=signature, body=body)
    )
    if reply.message_type == MessageType.ERROR:
        raise RuntimeError(f"{member}: {reply.error_name} {reply.body}")


async def main():
    open(LOG, "w").close()
    bus = await MessageBus(bus_type=BusType.SYSTEM).connect()
    service, char = Service(), Characteristic()
    bus.export("/app/service0", service)
    bus.export("/app/service0/char0", char)
    bus.export("/app", ObjectManager())
    bus.export("/adv0", Advertisement())
    await call(bus, "/org/bluez/hci0", "org.bluez.GattManager1", "RegisterApplication", "oa{sv}", ["/app", {}])
    log("application registered")
    await call(bus, "/org/bluez/hci0", "org.bluez.LEAdvertisingManager1", "RegisterAdvertisement", "oa{sv}", ["/adv0", {}])
    log("advertisement registered")
    await asyncio.get_running_loop().create_future()


asyncio.run(main())

"""GATT client test through org.bluez with an unmodified bleak: find the
Bumble peer, connect, read, write (with and without response), get
notifications (StartNotify, and AcquireNotify as bleak offers it), and a
write through AcquireWrite's socket. Prints one line per step; exits
non-zero on failure."""

import asyncio
import os
import sys

from bleak import BleakClient, BleakScanner

PEER = "F0:F0:F0:F0:F0:01"
RW = "12345678-1234-5678-1234-56789abcdef1"
NOTIFY = "12345678-1234-5678-1234-56789abcdef2"


async def main():
    device = await BleakScanner.find_device_by_address(PEER, timeout=60)
    if device is None:
        sys.exit("peer not found")
    print("found", device, flush=True)
    async with BleakClient(device, timeout=60) as client:
        print("connected, services:", [s.uuid for s in client.services], flush=True)
        value = await client.read_gatt_char(RW)
        print("read", value.decode(), flush=True)
        assert value == b"hello", value
        await client.write_gatt_char(RW, b"floss", response=True)
        value = await client.read_gatt_char(RW)
        print("read after write", value.decode(), flush=True)
        assert value == b"floss", value
        await client.write_gatt_char(RW, b"command", response=False)
        print("wrote without response", flush=True)

        got = asyncio.Queue()
        await client.start_notify(NOTIFY, lambda _, data: got.put_nowait(bytes(data)))
        for _ in range(3):
            value = await asyncio.wait_for(got.get(), 20)
            print("notified", value.decode(), flush=True)
            assert value.startswith(b"tick "), value
        await client.stop_notify(NOTIFY)
        print("notifications stopped", flush=True)

        # The same over AcquireNotify's socket.
        await client.start_notify(
            NOTIFY, lambda _, data: got.put_nowait(bytes(data)), bluez={"use_start_notify": False})
        for _ in range(3):
            value = await asyncio.wait_for(got.get(), 20)
            print("acquired notification", value.decode(), flush=True)
            assert value.startswith(b"tick "), value
        await client.stop_notify(NOTIFY)
        print("acquired notifications stopped", flush=True)

        # AcquireWrite: each packet on the socket is a write without response.
        from dbus_fast import BusType, Message, MessageType
        from dbus_fast.aio import MessageBus
        bus = await MessageBus(bus_type=BusType.SYSTEM, negotiate_unix_fd=True).connect()
        path = client.services.get_characteristic(RW).obj[0]
        reply = await bus.call(Message(destination="org.bluez", path=path,
                                       interface="org.bluez.GattCharacteristic1", member="AcquireWrite",
                                       signature="a{sv}", body=[{}]))
        assert reply.message_type == MessageType.METHOD_RETURN, reply.body
        fd, mtu = reply.unix_fds[reply.body[0]], reply.body[1]
        print("acquired write, mtu", mtu, flush=True)
        os.write(fd, b"acquired")
        await asyncio.sleep(2)
        os.close(fd)
        bus.disconnect()
    print("disconnected", flush=True)


asyncio.run(main())

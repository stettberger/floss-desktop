"""GATT client test through org.bluez with an unmodified bleak: find the
Bumble peer, connect, read, write (with and without response), get
notifications. Prints one line per step; exits non-zero on failure."""

import asyncio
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
    print("disconnected", flush=True)


asyncio.run(main())

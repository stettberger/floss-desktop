"""Emulated phone with internet sharing for the Floss PAN VM test.

    python3 bumble-nap.py <path of bumble-vhci.py>

Same setup as bumble-vhci.py (whose controller fixes it loads): a controller
for Floss on /dev/vhci, and on the same virtual link a BR/EDR phone,
"bumble-phone" at NAP_ADDRESS, that offers a PAN network access point (NAP)
and a serial port (SPP) for the ProfileManager1 test: it answers every
line on an RFCOMM link with "pong from phone", and connects to Floss' own
serial port when SPP_CONNECT is written.

Bumble has no BNEP, so this is a minimal NAP side of BNEP 1.0 on L2CAP PSM
15: it accepts the PANU's setup and filter requests and bridges Ethernet
frames to the TAP interface TAP_NAME, which the test moves into a network
namespace with an address and a DHCP server, the phone's network.
"""

import asyncio
import fcntl
import importlib.util
import logging
import os
import struct
import sys

spec = importlib.util.spec_from_file_location("bumble_vhci", sys.argv[1])
vhci = importlib.util.module_from_spec(spec)
spec.loader.exec_module(vhci)

import bumble.logging  # noqa: E402
from bumble import controller, core, hci, l2cap, link, rfcomm, sdp, smp  # noqa: E402
from bumble.device import Device, DeviceConfiguration  # noqa: E402

logger = logging.getLogger("bumble-nap")

NAP_ADDRESS = "F0:F0:F0:F0:F0:04"
NAP_NAME = "bumble-phone"
TAP_NAME = "nap0"
FRAMES = "/run/bumble-nap-frames"
SPP_CONNECT = "/run/bumble-spp-connect"
FLOSS_ADDRESS = "F0:F0:F0:F0:F0:00"
SPP_UUID = "00001101-0000-1000-8000-00805F9B34FB"

BNEP_PSM = 0x000F
BNEP_MTU = 1691
# BNEP packet types (BNEP 1.0, 2.4) and control types (2.6).
GENERAL_ETHERNET = 0x00
CONTROL = 0x01
COMPRESSED_ETHERNET = 0x02
COMPRESSED_SRC_ONLY = 0x03
COMPRESSED_DST_ONLY = 0x04
CONTROL_NOT_UNDERSTOOD = 0x00
SETUP_REQUEST = 0x01
SETUP_RESPONSE = 0x02
FILTER_NET_TYPE_SET = 0x03
FILTER_NET_TYPE_RESPONSE = 0x04
FILTER_MULTI_ADDR_SET = 0x05
FILTER_MULTI_ADDR_RESPONSE = 0x06

TUNSETIFF = 0x400454CA
IFF_TAP = 0x0002
IFF_NO_PI = 0x1000


def open_tap(name):
    fd = os.open("/dev/net/tun", os.O_RDWR | os.O_NONBLOCK)
    fcntl.ioctl(fd, TUNSETIFF, struct.pack("16sH22x", name.encode(), IFF_TAP | IFF_NO_PI))
    return fd


def mac(address):
    """Bumble keeps addresses little-endian; Ethernet is big-endian."""
    return bytes(reversed(bytes(address)))


def nap_sdp_record(handle):
    D, A = sdp.DataElement, sdp.ServiceAttribute
    return [
        A(sdp.SDP_SERVICE_RECORD_HANDLE_ATTRIBUTE_ID, D.unsigned_integer_32(handle)),
        A(sdp.SDP_BROWSE_GROUP_LIST_ATTRIBUTE_ID, D.sequence([D.uuid(sdp.SDP_PUBLIC_BROWSE_ROOT)])),
        A(sdp.SDP_SERVICE_CLASS_ID_LIST_ATTRIBUTE_ID, D.sequence([D.uuid(core.BT_NAP_SERVICE)])),
        A(
            sdp.SDP_PROTOCOL_DESCRIPTOR_LIST_ATTRIBUTE_ID,
            D.sequence([
                D.sequence([D.uuid(core.BT_L2CAP_PROTOCOL_ID), D.unsigned_integer_16(BNEP_PSM)]),
                D.sequence([
                    D.uuid(core.BT_BNEP_PROTOCOL_ID),
                    D.unsigned_integer_16(0x0100),
                    D.sequence([D.unsigned_integer_16(t) for t in (0x0800, 0x0806, 0x86DD)]),
                ]),
            ]),
        ),
        A(
            sdp.SDP_BLUETOOTH_PROFILE_DESCRIPTOR_LIST_ATTRIBUTE_ID,
            D.sequence([D.sequence([D.uuid(core.BT_NAP_SERVICE), D.unsigned_integer_16(0x0100)])]),
        ),
        A(0x030A, D.unsigned_integer_16(0x0001)),  # security description: service-level
        A(0x030B, D.unsigned_integer_16(0x0005)),  # NetAccessType: other
        A(0x030C, D.unsigned_integer_32(1_000_000)),  # MaxNetAccessRate
    ]


class Bnep:
    """One PANU connected to the NAP."""

    def __init__(self, channel, tap, counts):
        self.channel = channel
        self.tap = tap
        self.counts = counts
        self.up = False
        self.peer = mac(channel.connection.peer_address)
        self.local = mac(hci.Address(NAP_ADDRESS))
        channel.sink = self.on_pdu

    def control(self, data):
        """Handles one control packet; returns its length."""
        kind = data[0]
        if kind == SETUP_REQUEST:
            size = data[1]
            dst = int.from_bytes(data[2 : 2 + size], "big")
            src = int.from_bytes(data[2 + size : 2 + 2 * size], "big")
            logger.info("nap: BNEP setup %04x -> %04x", src, dst)
            ok = size in (2, 4, 16) and (dst & 0xFFFF) == 0x1116 and (src & 0xFFFF) == 0x1115
            self.channel.send_pdu(bytes([CONTROL, SETUP_RESPONSE]) + (b"\x00\x00" if ok else b"\x00\x04"))
            self.up = self.up or ok
            return 2 + 2 * size
        if kind in (FILTER_NET_TYPE_SET, FILTER_MULTI_ADDR_SET):
            n = int.from_bytes(data[1:3], "big")
            reply = FILTER_NET_TYPE_RESPONSE if kind == FILTER_NET_TYPE_SET else FILTER_MULTI_ADDR_RESPONSE
            logger.info("nap: BNEP filter %d (%d bytes), accepted", kind, n)
            self.channel.send_pdu(bytes([CONTROL, reply, 0x00, 0x00]))
            return 3 + n
        if kind in (SETUP_RESPONSE, FILTER_NET_TYPE_RESPONSE, FILTER_MULTI_ADDR_RESPONSE):
            return 3
        if kind == CONTROL_NOT_UNDERSTOOD:
            return 2
        logger.warning("nap: BNEP control type %d not understood", kind)
        self.channel.send_pdu(bytes([CONTROL, CONTROL_NOT_UNDERSTOOD, kind]))
        return len(data)

    def extensions(self, pdu, off):
        """Walks extension headers from `off`; returns where the payload starts."""
        while True:
            kind, length = pdu[off], pdu[off + 1]
            if kind & 0x7F == 0:
                self.control(pdu[off + 2 : off + 2 + length])
            off += 2 + length
            if not kind & 0x80:
                return off

    def on_pdu(self, pdu):
        kind, ext = pdu[0] & 0x7F, pdu[0] & 0x80
        if kind == CONTROL:
            off = 1 + self.control(pdu[1:])
            if ext:
                self.extensions(pdu, off)
            return
        if kind == GENERAL_ETHERNET:
            dst, src, proto, off = pdu[1:7], pdu[7:13], pdu[13:15], 15
        elif kind == COMPRESSED_ETHERNET:
            dst, src, proto, off = self.local, self.peer, pdu[1:3], 3
        elif kind == COMPRESSED_SRC_ONLY:
            dst, src, proto, off = self.local, pdu[1:7], pdu[7:9], 9
        elif kind == COMPRESSED_DST_ONLY:
            dst, src, proto, off = pdu[1:7], self.peer, pdu[7:9], 9
        else:
            logger.warning("nap: BNEP packet type %d dropped", kind)
            return
        if ext:
            off = self.extensions(pdu, off)
        if not self.up:
            logger.warning("nap: frame before setup dropped")
            return
        os.write(self.tap, dst + src + proto + pdu[off:])
        self.counts["rx"] += 1
        self.save()

    def send_frame(self, frame):
        if not self.up or len(frame) < 14:
            return
        # Always the general form: the frames come from the phone's network.
        self.channel.send_pdu(bytes([GENERAL_ETHERNET]) + frame)
        self.counts["tx"] += 1
        self.save()

    def save(self):
        with open(FRAMES, "w") as f:
            f.write(f"{self.counts['rx']} {self.counts['tx']}\n")


async def phone(shared):
    ctrl = controller.Controller("phone", link=shared, public_address=NAP_ADDRESS)
    F = hci.LmpFeatureMask
    # BR/EDR only and without Secure Connections, like the headset in
    # bumble-vhci.py: otherwise Floss tries key derivation (CTKD) over
    # BR/EDR, Bumble refuses and Floss drops the bond.
    ctrl.lmp_features = (
        F.EXTENDED_FEATURES
        | F.ENCRYPTION
        | F.EXTENDED_INQUIRY_RESPONSE
        | F.SECURE_SIMPLE_PAIRING_CONTROLLER_SUPPORT
        | F.SECURE_SIMPLE_PAIRING_HOST_SUPPORT
    )
    config = DeviceConfiguration(
        name=NAP_NAME,
        address=hci.Address(NAP_ADDRESS),
        classic_enabled=True,
        classic_sc_enabled=False,
        class_of_device=0x5A020C,  # phone, smartphone; networking, telephony
    )
    dev = Device.from_config_with_hci(config, ctrl, ctrl)
    dev.sdp_service_records = {0x00010001: nap_sdp_record(0x00010001)}
    await dev.power_on()
    dev.l2cap_channel_manager.deregister_fixed_channel(smp.SMP_BR_CID)
    await dev.set_discoverable(True)
    await dev.set_connectable(True)

    tap = open_tap(TAP_NAME)
    counts = {"rx": 0, "tx": 0}
    with open(FRAMES, "w") as f:
        f.write("0 0\n")
    sessions = []

    def on_tap():
        try:
            frame = os.read(tap, 4096)
        except BlockingIOError:
            return
        for s in sessions:
            s.send_frame(frame)

    asyncio.get_running_loop().add_reader(tap, on_tap)

    def on_channel(channel):
        logger.info("nap: L2CAP BNEP channel from %s", channel.connection.peer_address)
        s = Bnep(channel, tap, counts)
        sessions.append(s)

        def on_close():
            logger.info("nap: BNEP channel closed")
            sessions.remove(s)

        channel.on("close", on_close)

    dev.create_l2cap_server(l2cap.ClassicChannelSpec(psm=BNEP_PSM, mtu=BNEP_MTU), on_channel)
    serial_port(dev)
    logger.info("phone %s (%s): NAP ready, network on %s", NAP_ADDRESS, NAP_NAME, TAP_NAME)
    return dev


def serial_port(dev):
    """SPP both ways: answers what arrives, and opens Floss' SPP on demand."""

    def attach(dlc, how):
        def on_data(data):
            logger.info("spp: got %r (%s)", bytes(data), how)
            dlc.write(b"pong from phone\n")

        dlc.sink = on_data

    server = rfcomm.Server(dev)
    channel = server.listen(lambda dlc: attach(dlc, "incoming"))
    dev.sdp_service_records[0x00010002] = rfcomm.make_service_sdp_records(
        0x00010002, channel, core.UUID(SPP_UUID))
    logger.info("spp: serial port on RFCOMM channel %d", channel)

    async def connect_on_demand():
        while True:
            await asyncio.sleep(0.2)
            try:
                os.unlink(SPP_CONNECT)
            except FileNotFoundError:
                continue
            try:
                conn = dev.find_connection_by_bd_addr(
                    hci.Address(FLOSS_ADDRESS), transport=core.PhysicalTransport.BR_EDR)
                if conn is None:
                    conn = await dev.connect(FLOSS_ADDRESS, transport=core.PhysicalTransport.BR_EDR)
                    await conn.authenticate()
                    await conn.encrypt()
                ch = await rfcomm.find_rfcomm_channel_with_uuid(conn, SPP_UUID)
                logger.info("spp: Floss offers the serial port on channel %s", ch)
                client = rfcomm.Client(conn)
                mux = await client.start()
                dlc = await mux.open_dlc(ch)
                attach(dlc, "outgoing")
                logger.info("spp: connected to Floss")
                # Close the multiplexer again, so that Floss can open its
                # own for the next test step.
                await asyncio.sleep(5)
                await client.shutdown()
                logger.info("spp: closed")
            except Exception:
                logger.exception("spp: connecting to Floss failed")

    asyncio.get_event_loop().create_task(connect_on_demand())


async def main():
    shared = link.LocalLink()
    source, sink = vhci.open_vhci()
    controller.Controller(
        "floss", host_source=source, host_sink=sink, link=shared, public_address="F0:F0:F0:F0:F0:00"
    )
    dev = await phone(shared)  # noqa: F841 (keeps it alive)
    await asyncio.get_running_loop().create_future()


if __name__ == "__main__":
    bumble.logging.setup_basic_logging()
    asyncio.run(main())

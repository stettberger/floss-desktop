"""Emulated Bluetooth for the Floss VM tests: a controller for Floss on
/dev/vhci and an advertising peer device on the same virtual link.

Bumble 0.0.236 does not answer HCI commands it does not know when they are
not parsed as HCI_SyncCommand, such as Android vendor commands
(LE_GET_VENDOR_CAPABILITIES, 0xfd53). The reply is dropped and Floss' controller
start stalls. A real controller answers with Command Complete and status
"Unknown HCI Command"; do the same here.
"""

import asyncio
import dataclasses
import logging
import os

import bumble.logging
from bumble import controller, hci, link
from bumble.core import AdvertisingData
from bumble.device import Device
from bumble.transport.common import ParserSource

logger = logging.getLogger("bumble-vhci")

_orig = controller.Controller.on_hci_command_packet
_orig_unsupported = controller.Controller.on_hci_command


def _zero(field):
    t = field.type if isinstance(field.type, str) else getattr(field.type, "__name__", "")
    if "bytes" in t:
        return b""
    if "list" in t:
        return []
    if "Address" in t:
        return hci.Address.ANY
    return 0


def on_hci_command(self, command):
    """Sync commands Bumble does not implement (mostly Write ... and Read
    ... of settings the Linux kernel and Floss touch during init): report
    success with zeroed return parameters instead of failing the init."""
    rp = getattr(type(command), "return_parameters_class", None)
    if rp is not None:
        try:
            values = {f.name: _zero(f) for f in dataclasses.fields(rp) if f.name != "status"}
            result = rp(status=hci.HCI_ErrorCode.SUCCESS, **values)
            logger.info("--- faking success for %s", command.name)
            return result
        except Exception as e:  # unknown field types: keep Bumble's answer
            logger.warning("--- cannot fake %s: %s", command.name, e)
    return _orig_unsupported(self, command)


controller.Controller.on_hci_command = on_hci_command


def on_hci_inquiry_command(self, command):
    """Bumble has no BR/EDR inquiry. Floss starts every discovery with one and
    aborts on anything but Command Status, so run an empty inquiry: accept
    it, find nothing, complete after (at most 5 s of) its duration."""
    self.send_hci_packet(
        hci.HCI_Command_Status_Event(
            status=hci.HCI_COMMAND_STATUS_PENDING,
            num_hci_command_packets=1,
            command_opcode=command.op_code,
        )
    )

    async def complete():
        await asyncio.sleep(min(command.inquiry_length * 1.28, 5.0))
        self.send_hci_packet(hci.HCI_Inquiry_Complete_Event(status=hci.HCI_SUCCESS))

    asyncio.get_running_loop().create_task(complete())


controller.Controller.on_hci_inquiry_command = on_hci_inquiry_command


def on_hci_command_packet(self, command):
    handler = getattr(self, f"on_{command.name.lower()}", None)
    if handler is None and not isinstance(command, hci.HCI_SyncCommand):
        _orig_unsupported(self, command)  # logs the unsupported command
        self.send_hci_packet(
            hci.HCI_Command_Complete_Event(
                num_hci_command_packets=1,
                command_opcode=command.op_code,
                return_parameters=hci.HCI_StatusReturnParameters(
                    hci.HCI_ErrorCode.UNKNOWN_HCI_COMMAND_ERROR
                ),
            )
        )
        return
    _orig(self, command)


controller.Controller.on_hci_command_packet = on_hci_command_packet

# Bumble's default controller is LE-only; Floss requires a dual-mode
# controller with Secure Simple Pairing (btm_sec_dev_reset asserts it).
F = hci.LmpFeatureMask
controller.Controller.lmp_features = (
    F.LE_SUPPORTED_CONTROLLER
    | F.EXTENDED_FEATURES
    | F.ENCRYPTION
    | F.RSSI_WITH_INQUIRY_RESULTS
    | F.EXTENDED_INQUIRY_RESPONSE
    | F.SIMULTANEOUS_LE_AND_BR_EDR_TO_SAME_DEVICE_CAPABLE_CONTROLLER
    | F.SECURE_SIMPLE_PAIRING_CONTROLLER_SUPPORT
    | F.SECURE_SIMPLE_PAIRING_HOST_SUPPORT
    | F.LE_SUPPORTED_HOST
)


class VhciSource(ParserSource):
    pass


class VhciSink:
    def __init__(self, fd):
        self.fd = fd

    def on_packet(self, packet):
        os.write(self.fd, packet)


def open_vhci():
    """/dev/vhci as a Bumble (source, sink).

    Bumble's own vhci transport reads through an asyncio pipe, which takes a
    zero-length read as EOF and closes the file. The kernel produces one when
    a user channel (btadapterd) lets go of the device; closing /dev/vhci then
    unregisters hci0, as if the controller had been unplugged. A real
    controller stays, so treat empty reads as nothing to read."""
    fd = os.open("/dev/vhci", os.O_RDWR | os.O_NONBLOCK)
    source = VhciSource()

    def readable():
        try:
            data = os.read(fd, 4096)
        except BlockingIOError:
            return
        if not data:
            return
        if data[0] == 0xFF:  # vendor packet with the new hci index
            if len(data) == 4:
                logger.info("HCI index %d", data[2] << 8 | data[3])
            return
        source.parser.feed_data(data)

    asyncio.get_running_loop().add_reader(fd, readable)
    os.write(fd, bytes([0xFF, 0x00]))  # HCI_VENDOR_PKT, HCI_PRIMARY
    return source, VhciSink(fd)


PEER_ADDRESS = "F0:F0:F0:F0:F0:01"
PEER_NAME = "bumble-peer"


async def main():
    """One emulated controller attached to the kernel through /dev/vhci
    (hci0, public address F0:F0:F0:F0:F0:00) for Floss, and on the same
    virtual link a Bumble device that advertises over LE as "bumble-peer"
    with public address F0:F0:F0:F0:F0:01.

    Floss runs one btadapterd at a time (all of them would want the bus name
    org.chromium.bluetooth), so a second vhci controller would be useless as
    a peer. Bumble's controller has no HCI_Inquiry, so the peer is found over
    LE only."""
    shared = link.LocalLink()
    source, sink = open_vhci()
    floss_ctrl = controller.Controller(
        "floss", host_source=source, host_sink=sink, link=shared,
        public_address="F0:F0:F0:F0:F0:00",
    )

    peer_ctrl = controller.Controller("peer", link=shared, public_address=PEER_ADDRESS)
    peer = Device.with_hci(PEER_NAME, hci.Address(PEER_ADDRESS), peer_ctrl, peer_ctrl)
    await peer.power_on()
    peer.advertising_data = bytes(
        AdvertisingData([
            (AdvertisingData.FLAGS, bytes([0x06])),
            (AdvertisingData.COMPLETE_LOCAL_NAME, PEER_NAME.encode()),
        ])
    )
    await peer.start_advertising(own_address_type=hci.OwnAddressType.PUBLIC, auto_restart=True)
    logger.info("peer %s advertising as %s", PEER_ADDRESS, PEER_NAME)

    await asyncio.get_running_loop().create_future()


if __name__ == "__main__":
    bumble.logging.setup_basic_logging()
    asyncio.run(main())

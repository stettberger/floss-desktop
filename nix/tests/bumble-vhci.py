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
import sys

import bumble.logging
from bumble import controller, hci, link
from bumble.core import UUID, AdvertisingData, PhysicalTransport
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


def on_hci_read_remote_version_information_command(self, command):
    """Floss asks for this on every new connection; Bumble lacks it."""
    self.send_hci_packet(
        hci.HCI_Command_Status_Event(
            status=hci.HCI_COMMAND_STATUS_PENDING,
            num_hci_command_packets=1,
            command_opcode=command.op_code,
        )
    )
    ok = self.find_connection_by_handle(command.connection_handle) is not None
    self.send_hci_packet(
        hci.HCI_Read_Remote_Version_Information_Complete_Event(
            status=hci.HCI_SUCCESS if ok else hci.HCI_ErrorCode.UNKNOWN_CONNECTION_IDENTIFIER_ERROR,
            connection_handle=command.connection_handle,
            version=hci.HCI_VERSION_BLUETOOTH_CORE_5_0,
            manufacturer_name=0xFFFF,
            subversion=0,
        )
    )


controller.Controller.on_hci_read_remote_version_information_command = (
    on_hci_read_remote_version_information_command
)


# Bumble ignores the LE filter accept list: a pending LE connection only
# matches advertisements from its peer_address. Floss connects through the
# accept list (initiator_filter_policy 1, peer_address unused), so keep the
# list and connect to its newest entry. Enough for tests with one peer.
def _accept_list(self):
    return self.__dict__.setdefault("_accept_list", [])


def _wrap(name, fn):
    orig = getattr(controller.Controller, name)

    def wrapper(self, command):
        fn(self, command)
        return orig(self, command)

    setattr(controller.Controller, name, wrapper)


def _add(self, c):
    if c.address not in _accept_list(self):
        _accept_list(self).append(c.address)


def _remove(self, c):
    if c.address in _accept_list(self):
        _accept_list(self).remove(c.address)


def _connect(self, c):
    if c.initiator_filter_policy == 1 and _accept_list(self):
        c.peer_address = _accept_list(self)[-1]
        logger.info("--- accept-list connection to %s", c.peer_address)
    # "Resolvable or public" (2) without a resolving list means public;
    # Bumble takes anything but PUBLIC as its (unset) random address.
    if c.own_address_type == hci.OwnAddressType.RESOLVABLE_OR_PUBLIC or (
        c.own_address_type == hci.OwnAddressType.RANDOM and bytes(self.random_address) == bytes(6)
    ):
        c.own_address_type = hci.OwnAddressType.PUBLIC


_orig_send_acl = link.LocalLink.send_acl_data


def send_acl_data(self, sender_controller, destination_address, transport, data):
    """Bumble's link sends LE data with the sender's random address as
    source, whatever address the connection was made with; connections over
    a public address then never see their data. Use the connection's own
    address instead."""
    conn = sender_controller.le_connections.get(destination_address)
    if transport == PhysicalTransport.LE and conn is not None:
        dest = self.find_le_controller(destination_address)
        if dest is not None:
            src = conn.self_address
            asyncio.get_running_loop().call_soon(lambda: dest.on_link_acl_data(src, transport, data))
        return
    _orig_send_acl(self, sender_controller, destination_address, transport, data)


link.LocalLink.send_acl_data = send_acl_data

_wrap("on_hci_le_add_device_to_filter_accept_list_command", _add)
_wrap("on_hci_le_remove_device_from_filter_accept_list_command", _remove)
_wrap("on_hci_le_clear_filter_accept_list_command", lambda self, c: _accept_list(self).clear())
_wrap("on_hci_le_create_connection_command", _connect)
_wrap("on_hci_le_extended_create_connection_command", _connect)


def on_hci_command_packet(self, command):
    handler = getattr(self, f"on_{command.name.lower()}", None)
    if handler is None and isinstance(command, hci.HCI_AsyncCommand):
        # Known command answered by an event later: the host waits for
        # Command Status, a Command Complete makes Floss abort.
        _orig_unsupported(self, command)  # logs the unsupported command
        self.send_hci_packet(
            hci.HCI_Command_Status_Event(
                status=hci.HCI_ErrorCode.UNKNOWN_HCI_COMMAND_ERROR,
                num_hci_command_packets=1,
                command_opcode=command.op_code,
            )
        )
        return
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
# (e)SCO with CVSD, for HFP: without the eSCO bits Floss falls back to the
# legacy HCI_Setup_Synchronous_Connection, which Bumble does not implement.
SCO_FEATURES = (
    F.SCO_LINK
    | F.CVSD_SYNCHRONOUS_DATA
    | F.TRANSPARENT_SYNCHRONOUS_DATA
    | F.EXTENDED_SCO_LINK_EV3_PACKETS
    | F.EV4_PACKETS
    | F.EV5_PACKETS
    | F.ENHANCED_DATA_RATE_ESCO_2_MBPS_MODE
    | F.ENHANCED_DATA_RATE_ESCO_3_MBPS_MODE
)
# Floss sets up eSCO with the enhanced commands only when the controller
# lists them; Bumble implements them but leaves them out of the list.
controller.Controller.supported_commands = controller.Controller.supported_commands | {
    hci.HCI_ENHANCED_SETUP_SYNCHRONOUS_CONNECTION_COMMAND,
    hci.HCI_ENHANCED_ACCEPT_SYNCHRONOUS_CONNECTION_REQUEST_COMMAND,
}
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
    | SCO_FEATURES
)


def on_hci_set_connection_encryption_command(self, command):
    """BR/EDR encryption, which Bumble lacks: switch it on for both ends of
    the link, as LMP would after pairing."""
    conn = self.find_classic_connection_by_handle(command.connection_handle)
    if conn is None:
        self._send_hci_command_status(
            hci.HCI_ErrorCode.UNKNOWN_CONNECTION_IDENTIFIER_ERROR, command.op_code
        )
        return
    self._send_hci_command_status(hci.HCI_COMMAND_STATUS_PENDING, command.op_code)
    on = int(command.encryption_enable)
    self.send_hci_packet(
        hci.HCI_Encryption_Change_Event(
            status=hci.HCI_SUCCESS, connection_handle=conn.handle, encryption_enabled=on
        )
    )
    peer = self.link.find_classic_controller(conn.peer_address)
    peer_conn = peer and peer.classic_connections.get(self.public_address)
    if peer_conn is not None:
        peer.send_hci_packet(
            hci.HCI_Encryption_Change_Event(
                status=hci.HCI_SUCCESS, connection_handle=peer_conn.handle, encryption_enabled=on
            )
        )


def on_hci_read_encryption_key_size_command(self, command):
    """Floss drops links whose key is shorter than 7 bytes; the generic
    fake above would report 0."""
    return hci.HCI_Read_Encryption_Key_Size_ReturnParameters(
        status=hci.HCI_SUCCESS, connection_handle=command.connection_handle, key_size=16
    )


_orig_rnr = controller.Controller.on_hci_remote_name_request_command


def on_hci_remote_name_request_command(self, command):
    """A real controller pages the device for a name request and reports
    its host features (SSP, SC) before the name. Without them Floss takes
    the device for a legacy one and waits for a PIN instead of connecting."""
    peer = self.link.find_classic_controller(command.bd_addr)
    result = _orig_rnr(self, command)
    if peer is not None:
        self.send_hci_packet(
            hci.HCI_Remote_Host_Supported_Features_Notification_Event(
                bd_addr=command.bd_addr, host_supported_features=peer.lmp_features_bytes[8:16]
            )
        )
    return result


controller.Controller.on_hci_remote_name_request_command = on_hci_remote_name_request_command


_orig_create_connection = controller.Controller.on_hci_create_connection_command


def on_hci_create_connection_command(self, command):
    """Bumble refuses a BR/EDR Create Connection while an LE connection is
    pending (CONTROLLER_BUSY). Real controllers page while they keep an LE
    background connection armed, and Floss keeps one to every bonded phone
    (its battery GATT client), so a second classic device could not be
    paired. Hide the pending LE connection for the classic page."""
    pending = self.pending_le_connection
    self.pending_le_connection = None
    try:
        return _orig_create_connection(self, command)
    finally:
        self.pending_le_connection = pending


controller.Controller.on_hci_create_connection_command = on_hci_create_connection_command
controller.Controller.on_hci_set_connection_encryption_command = (
    on_hci_set_connection_encryption_command
)
controller.Controller.on_hci_read_encryption_key_size_command = (
    on_hci_read_encryption_key_size_command
)


class VhciSource(ParserSource):
    pass


class VhciSink:
    def __init__(self, fd):
        self.fd = fd

    def on_packet(self, packet):
        os.write(self.fd, packet)


# Bumble's controller sets up (e)SCO links but drops SCO data from its host.
# Pass it to the peer controller's host, as a radio would.
_orig_on_hci_packet = controller.Controller.on_hci_packet


def on_hci_packet(self, packet):
    if not isinstance(packet, hci.HCI_SynchronousDataPacket):
        return _orig_on_hci_packet(self, packet)
    mine = self.find_classic_sco_link_by_handle(packet.connection_handle)
    peer = mine and self.link and self.link.find_classic_controller(mine.peer_address)
    theirs = peer and peer.sco_links.get(self.public_address)
    if theirs:
        peer.send_hci_packet(
            hci.HCI_SynchronousDataPacket(
                connection_handle=theirs.handle,
                packet_status=hci.HCI_SynchronousDataPacket.Status.CORRECTLY_RECEIVED_DATA,
                data_total_length=len(packet.data),
                data=packet.data,
            )
        )


controller.Controller.on_hci_packet = on_hci_packet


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
HEADSET_ADDRESS = "F0:F0:F0:F0:F0:02"
HEADSET_NAME = "bumble-headset"
PACKETS = "/run/bumble-a2dp-packets"
CODEC = "/run/bumble-a2dp-codec"
SCO_RX = "/run/bumble-sco-rx"


async def a2dp_headset(shared, with_hfp=False, with_aac=False):
    """A BR/EDR headset: A2DP sink with SBC. Counts the media packets it
    receives in PACKETS and logs stream start and suspend. With HFP also a
    hands-free unit (see hands_free). With AAC also an AAC endpoint; the
    codec the gateway picks goes to CODEC. AVRCP with absolute volume (see
    avrcp_volume)."""
    from bumble import a2dp, avdtp
    from bumble.device import DeviceConfiguration

    ctrl = controller.Controller("headset", link=shared, public_address=HEADSET_ADDRESS)
    # BR/EDR only, like most headsets: a dual-mode device makes Floss pair
    # over LE as well after BR/EDR, and when that fails it drops the bond.
    ctrl.lmp_features = (
        F.EXTENDED_FEATURES
        | F.ENCRYPTION
        | F.EXTENDED_INQUIRY_RESPONSE
        | F.SECURE_SIMPLE_PAIRING_CONTROLLER_SUPPORT
        | F.SECURE_SIMPLE_PAIRING_HOST_SUPPORT
        | SCO_FEATURES
    )
    config = DeviceConfiguration(
        name=HEADSET_NAME,
        address=hci.Address(HEADSET_ADDRESS),
        classic_enabled=True,
        # Bumble's emulated SSP yields a link key Floss does not take as
        # Secure Connections; Bumble then tries key derivation over BR/EDR
        # (CTKD), Floss refuses it and drops the whole bond. Like many real
        # headsets, pair without Secure Connections.
        classic_sc_enabled=False,
        class_of_device=0x240404,  # audio, wearable headset
    )
    dev = Device.from_config_with_hci(config, ctrl, ctrl)
    dev.sdp_service_records = {0x00010001: a2dp.make_audio_sink_service_sdp_records(0x00010001)}
    if with_hfp:
        hands_free(dev)
    avrcp_volume(dev)
    await dev.power_on()
    # No SMP over BR/EDR: Floss would try to derive LE keys through it
    # (CTKD), which Bumble refuses without Secure Connections, and Floss
    # then drops the bond. Headsets without LE do not offer the channel.
    from bumble import smp

    dev.l2cap_channel_manager.deregister_fixed_channel(smp.SMP_BR_CID)
    await dev.set_discoverable(True)
    await dev.set_connectable(True)

    sbc = a2dp.SbcMediaCodecInformation
    caps = avdtp.MediaCodecCapabilities(
        media_type=avdtp.AVDTP_AUDIO_MEDIA_TYPE,
        media_codec_type=a2dp.CodecType.SBC,
        media_codec_information=sbc(
            sampling_frequency=sbc.SamplingFrequency.SF_44100 | sbc.SamplingFrequency.SF_48000,
            channel_mode=sbc.ChannelMode.JOINT_STEREO | sbc.ChannelMode.STEREO
            | sbc.ChannelMode.DUAL_CHANNEL | sbc.ChannelMode.MONO,
            block_length=sbc.BlockLength.BL_4 | sbc.BlockLength.BL_8
            | sbc.BlockLength.BL_12 | sbc.BlockLength.BL_16,
            subbands=sbc.Subbands.S_4 | sbc.Subbands.S_8,
            allocation_method=sbc.AllocationMethod.LOUDNESS | sbc.AllocationMethod.SNR,
            minimum_bitpool_value=2,
            maximum_bitpool_value=53,
        ),
    )
    aac_info = a2dp.AacMediaCodecInformation
    aac_caps = avdtp.MediaCodecCapabilities(
        media_type=avdtp.AVDTP_AUDIO_MEDIA_TYPE,
        media_codec_type=a2dp.CodecType.MPEG_2_4_AAC,
        media_codec_information=aac_info(
            object_type=aac_info.ObjectType.MPEG_2_AAC_LC,
            sampling_frequency=aac_info.SamplingFrequency.SF_44100 | aac_info.SamplingFrequency.SF_48000,
            channels=aac_info.Channels.MONO | aac_info.Channels.STEREO,
            vbr=0,
            bitrate=320000,
        ),
    )
    count = 0
    with open(PACKETS, "w") as f:
        f.write("0\n")

    def on_connection(server):
        logger.info("a2dp: AVDTP connection")
        attach(server.add_sink(caps), "SBC")
        if with_aac:
            attach(server.add_sink(aac_caps), "AAC")

    def attach(sink, codec):
        def on_configuration():
            logger.info("a2dp: configured for %s", codec)
            with open(CODEC, "w") as f:
                f.write(f"{codec}\n")

        def on_rtp(packet):
            nonlocal count
            count += 1
            if count % 100 == 1:
                logger.info("a2dp: %d media packets", count)
                with open(PACKETS, "w") as f:
                    f.write(f"{count}\n")

        sink.on("configuration", on_configuration)
        sink.on("rtp_packet", on_rtp)
        sink.on("start", lambda: logger.info("a2dp: stream started (%s)", codec))
        sink.on("suspend", lambda: logger.info("a2dp: stream suspended"))

    avdtp.Listener.for_device(dev).on("connection", on_connection)
    logger.info("headset %s (%s): A2DP sink ready", HEADSET_ADDRESS, HEADSET_NAME)
    return dev


PHONE_ADDRESS = "F0:F0:F0:F0:F0:03"
PHONE_NAME = "bumble-phone"
FLOSS_ADDRESS = "F0:F0:F0:F0:F0:00"
PHONE_PLAY = "/run/bumble-phone-play"
PHONE_SENT = "/run/bumble-phone-sent"


async def a2dp_phone(shared):
    """A BR/EDR phone with an A2DP source. Once Floss has bonded with it, a
    path to a raw SBC file (44.1 kHz, joint stereo, 16 blocks, 8 subbands,
    loudness) written to PHONE_PLAY makes it open AVDTP to Floss' sink and
    stream that file in real time; the number of media packets sent goes to
    PHONE_SENT, and the stream is closed at the end of the file."""
    from bumble import a2dp, avdtp, smp
    from bumble.device import DeviceConfiguration

    ctrl = controller.Controller("phone", link=shared, public_address=PHONE_ADDRESS)
    ctrl.lmp_features = (
        F.EXTENDED_FEATURES
        | F.ENCRYPTION
        | F.EXTENDED_INQUIRY_RESPONSE
        | F.SECURE_SIMPLE_PAIRING_CONTROLLER_SUPPORT
        | F.SECURE_SIMPLE_PAIRING_HOST_SUPPORT
        | SCO_FEATURES
    )
    config = DeviceConfiguration(
        name=PHONE_NAME,
        address=hci.Address(PHONE_ADDRESS),
        classic_enabled=True,
        classic_sc_enabled=False,  # see a2dp_headset
        class_of_device=0x5A020C,  # phone, smartphone
    )
    dev = Device.from_config_with_hci(config, ctrl, ctrl)
    dev.sdp_service_records = {0x00010001: a2dp.make_audio_source_service_sdp_records(0x00010001)}
    phone_extra_services(dev)
    phone_obex(dev)
    phone_player(dev)
    await dev.power_on()
    dev.l2cap_channel_manager.deregister_fixed_channel(smp.SMP_BR_CID)
    await dev.set_discoverable(True)
    await dev.set_connectable(True)
    with open(PHONE_SENT, "w") as f:
        f.write("0\n")

    sbc = a2dp.SbcMediaCodecInformation
    caps = avdtp.MediaCodecCapabilities(
        media_type=avdtp.AVDTP_AUDIO_MEDIA_TYPE,
        media_codec_type=a2dp.CodecType.SBC,
        media_codec_information=sbc(
            sampling_frequency=sbc.SamplingFrequency.SF_44100,
            channel_mode=sbc.ChannelMode.JOINT_STEREO,
            block_length=sbc.BlockLength.BL_16,
            subbands=sbc.Subbands.S_8,
            allocation_method=sbc.AllocationMethod.LOUDNESS,
            minimum_bitpool_value=2,
            maximum_bitpool_value=53,
        ),
    )

    # Like a real phone, the AVDTP stream stays configured between songs:
    # suspend at the end of a file, start again for the next.
    av = {"stream": None, "source": None, "protocol": None}

    def pump_for(path):
        f = open(path, "rb")

        async def read(n):
            return f.read(n)

        sent = 0
        packets = a2dp.SbcPacketSource(read, av["protocol"].l2cap_channel.peer_mtu).packets

        async def counted():
            nonlocal sent
            async for packet in packets:
                sent += 1
                if sent % 50 == 1:
                    with open(PHONE_SENT, "w") as out:
                        out.write(f"{sent}\n")
                yield packet
            with open(PHONE_SENT, "w") as out:
                out.write(f"{sent}\n")
            logger.info("phone: file done after %d packets", sent)

        return avdtp.MediaPacketPump(counted())

    async def play(path):
        if av["stream"] is None:
            conn = dev.find_connection_by_bd_addr(hci.Address(FLOSS_ADDRESS), transport=PhysicalTransport.BR_EDR)
            if conn is None:
                logger.info("phone: connecting to %s", FLOSS_ADDRESS)
                conn = await dev.connect(FLOSS_ADDRESS, transport=PhysicalTransport.BR_EDR)
                await conn.authenticate()
                await conn.encrypt()
            protocol = await avdtp.Protocol.connect(conn)
            av["protocol"] = protocol
            await protocol.discover_remote_endpoints()
            sink = protocol.find_remote_sink_by_codec(avdtp.AVDTP_AUDIO_MEDIA_TYPE, a2dp.CodecType.SBC)
            if sink is None:
                logger.error("phone: Floss has no SBC sink")
                return
            pump = pump_for(path)
            source = protocol.add_source(caps, pump)
            stream = await protocol.create_stream(source, sink)
            await stream.open()
            av["stream"], av["source"] = stream, source
        else:
            pump = pump_for(path)
            av["source"].packet_pump = pump
        logger.info("phone: stream open, starting")
        await av["stream"].start()
        dev.phone_set_playing(True)
        await pump.completed.wait()
        await av["stream"].stop()
        dev.phone_set_playing(False)
        logger.info("phone: stream suspended")

    async def watch():
        while True:
            await asyncio.sleep(0.5)
            try:
                path = open(PHONE_PLAY).read().strip()
                os.unlink(PHONE_PLAY)
            except FileNotFoundError:
                continue
            try:
                await play(path)
            except Exception:
                logger.exception("phone: playing failed")

    asyncio.create_task(watch())
    logger.info("phone %s (%s): A2DP source ready", PHONE_ADDRESS, PHONE_NAME)
    return dev


PHONE_CMD = "/run/bumble-phone-cmd"
PHONE_HFP = "/run/bumble-phone-hfp"
PHONE_SCO_RX = "/run/bumble-phone-sco-rx"


def phone_extra_services(dev):
    """The phone's HFP audio gateway (CVSD). Commands, one line written to
    PHONE_CMD at a time:
      hfp               connect HFP to Floss (the phone starts it, as phones do)
      battery N         battery indicator, 0..5
      incoming NUMBER   a call comes in: ring with caller ID every 2 s
      hangup            the far end hangs up
    Events go to PHONE_HFP, one word per line: slc, answered, hung_up, and
    "dialed NUMBER" when the hands-free side dials (the call then alerts
    until it is hung up). The calls are listed for AT+CLCC. When
    the call is answered the phone opens SCO and sends a 600 Hz tone as the
    caller's voice; what it receives goes to PHONE_SCO_RX as in hands_free."""
    import math
    import struct
    from bumble import hfp, rfcomm

    config = hfp.AgConfiguration(
        supported_ag_features=[
            hfp.AgFeature.REJECT_CALL,
            hfp.AgFeature.ENHANCED_CALL_STATUS,
            hfp.AgFeature.EXTENDED_ERROR_RESULT_CODES,
        ],
        supported_ag_indicators=[
            hfp.AgIndicatorState.service(),
            hfp.AgIndicatorState.call(),
            hfp.AgIndicatorState.callsetup(),
            hfp.AgIndicatorState.callheld(),
            hfp.AgIndicatorState.signal(),
            hfp.AgIndicatorState.roam(),
            hfp.AgIndicatorState.battchg(),
        ],
        supported_hf_indicators=[],
        supported_ag_call_hold_operations=[],
        supported_audio_codecs=[hfp.AudioCodec.CVSD],
    )
    # The phone's own record; Floss does not need it to accept the phone.
    dev.sdp_service_records[0x00010003] = hfp.make_ag_sdp_records(0x00010003, 1, config)
    state = {"ag": None, "conn": None, "ringing": False, "dialing": False, "sco": None}
    for path, text in ((PHONE_HFP, ""), (PHONE_SCO_RX, "0 0\n")):
        with open(path, "w") as f:
            f.write(text)

    def event(word):
        logger.info("phone: hfp %s", word)
        with open(PHONE_HFP, "a") as f:
            f.write(word + "\n")

    async def connect_hfp():
        conn = dev.find_connection_by_bd_addr(hci.Address(FLOSS_ADDRESS), transport=PhysicalTransport.BR_EDR)
        if conn is None:
            conn = await dev.connect(FLOSS_ADDRESS, transport=PhysicalTransport.BR_EDR)
            await conn.authenticate()
            await conn.encrypt()
        state["conn"] = conn
        record = await hfp.find_hf_sdp_record(conn)
        if record is None:
            logger.error("phone: Floss offers no hands-free service")
            return
        channel = record[0]
        logger.info("phone: Floss hands-free on RFCOMM channel %d", channel)
        mux = await rfcomm.Client(conn).start()
        # Floss opens PBAP and MAP over this multiplexer.
        PHONE_OBEX["attach"](mux)
        dlc = await mux.open_dlc(channel)
        ag = hfp.AgProtocol(dlc, config)
        state["ag"] = ag
        ag.on("slc_complete", lambda: event("slc"))
        ag.on("answer", lambda: asyncio.create_task(answered()))
        ag.on("hang_up", lambda: asyncio.create_task(ended("hung_up")))
        ag.on("dial", lambda number: asyncio.create_task(dialed(number)))

    def call_info(status, number, incoming):
        return hfp.CallInfo(
            index=1,
            direction=hfp.CallInfoDirection.MOBILE_TERMINATED_CALL if incoming else hfp.CallInfoDirection.MOBILE_ORIGINATED_CALL,
            status=status,
            mode=hfp.CallInfoMode.VOICE,
            multi_party=hfp.CallInfoMultiParty.NOT_IN_CONFERENCE,
            number=number,
            type=145 if number.startswith("+") else 129,
        )

    async def dialed(number):
        ag = state["ag"]
        number = number.rstrip(";")
        state["dialing"] = True
        ag.calls = [call_info(hfp.CallInfoStatus.DIALING, number, False)]
        ag.update_ag_indicator(hfp.AgIndicator.CALL_SETUP, 2)
        event(f"dialed {number}")
        await asyncio.sleep(1)
        if state["dialing"]:
            ag.calls = [call_info(hfp.CallInfoStatus.ALERTING, number, False)]
            ag.update_ag_indicator(hfp.AgIndicator.CALL_SETUP, 3)

    async def ring(number):
        ag = state["ag"]
        state["ringing"] = True
        ag.calls = [call_info(hfp.CallInfoStatus.INCOMING, number, True)]
        ag.update_ag_indicator(hfp.AgIndicator.CALL_SETUP, 1)
        while state["ringing"]:
            ag.send_ring()
            if ag.cli_notification_enabled:
                # Bumble's send_cli_notification leaves the number unquoted,
                # which Floss (rightly, 27.007 7.6) does not parse.
                ag.send_response(f'+CLIP: "{number}",145')
            await asyncio.sleep(2)

    async def answered():
        ag = state["ag"]
        state["ringing"] = False
        for c in ag.calls:
            c.status = hfp.CallInfoStatus.ACTIVE
        ag.update_ag_indicator(hfp.AgIndicator.CALL, 1)
        ag.update_ag_indicator(hfp.AgIndicator.CALL_SETUP, 0)
        event("answered")
        params = hfp.ESCO_PARAMETERS[hfp.DefaultCodecParameters.ESCO_CVSD_S3].asdict()
        cls = hci.HCI_Enhanced_Setup_Synchronous_Connection_Command
        names = {f.name for f in dataclasses.fields(cls)}
        await dev.send_command(
            cls(connection_handle=state["conn"].handle, **{k: v for k, v in params.items() if k in names})
        )

    async def ended(word):
        ag = state["ag"]
        was_ringing = state["ringing"] or state["dialing"]
        state["ringing"] = state["dialing"] = False
        ag.calls = []
        if state["sco"] is not None:
            await dev.send_command(
                hci.HCI_Disconnect_Command(connection_handle=state["sco"], reason=hci.HCI_REMOTE_USER_TERMINATED_CONNECTION_ERROR)
            )
            state["sco"] = None
        if was_ringing:
            ag.update_ag_indicator(hfp.AgIndicator.CALL_SETUP, 0)
        else:
            ag.update_ag_indicator(hfp.AgIndicator.CALL, 0)
        event(word)

    rx = {"bytes": 0, "loud": 0}

    def on_sco_connection(link):
        logger.info("phone: SCO up (handle 0x%04x)", link.handle)
        state["sco"] = link.handle

        def on_packet(packet):
            data = packet.data
            rx["bytes"] += len(data)
            samples = struct.unpack(f"<{len(data) // 2}h", data[: len(data) // 2 * 2])
            rx["loud"] += 2 * sum(1 for x in samples if abs(x) > 300)
            if rx["bytes"] % 8000 < len(data):
                with open(PHONE_SCO_RX, "w") as f:
                    f.write(f"{rx['bytes']} {rx['loud']}\n")

        link.sink = on_packet

        async def voice():
            loop = asyncio.get_running_loop()
            start, n, phase = loop.time(), 0, 0
            while link.handle in dev.sco_links:
                pcm = b""
                for _ in range(60):
                    pcm += struct.pack("<h", int(8000 * math.sin(phase)))
                    phase += 2 * math.pi * 600 / 8000
                dev.host.send_sco_sdu(link.handle, pcm)
                n += 1
                await asyncio.sleep(max(0, start + n * 0.0075 - loop.time()))
            logger.info("phone: SCO gone after %d packets", n)

        asyncio.create_task(voice())

    dev.on("sco_connection", on_sco_connection)

    async def commands():
        while True:
            await asyncio.sleep(0.3)
            try:
                line = open(PHONE_CMD).read().strip()
                os.unlink(PHONE_CMD)
            except FileNotFoundError:
                continue
            logger.info("phone: command %r", line)
            what, _, arg = line.partition(" ")
            try:
                if what == "hfp":
                    await connect_hfp()
                elif what == "battery":
                    state["ag"].update_ag_indicator(hfp.AgIndicator.BATTERY_CHARGE, int(arg))
                elif what == "incoming":
                    asyncio.create_task(ring(arg))
                elif what == "hangup":
                    await ended("hung_up")
                elif what == "sms":
                    # Its own task: the MNS may not answer the OBEX disconnect.
                    asyncio.create_task(PHONE_OBEX["sms"](state["conn"]))
            except Exception:
                logger.exception("phone: %s failed", what)

    asyncio.get_event_loop().create_task(commands())


PHONE_OBEX = {}
PHONE_OBEX_LOG = "/run/bumble-phone-obex.log"
PHONE_CONTACTS = (
    "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Jane Doe\r\nN:Doe;Jane;;;\r\nTEL;TYPE=CELL:+49 531 12345\r\nEND:VCARD\r\n"
    "BEGIN:VCARD\r\nVERSION:3.0\r\nFN:Max Muster\r\nN:Muster;Max;;;\r\nTEL;TYPE=CELL:0170 9876543\r\nEND:VCARD\r\n"
)
PHONE_SMS_HANDLE = "0400000000000001"
PHONE_SMS_TEXT = "Hallo vom Telefon"


def phone_obex(dev):
    """The phone's Phonebook Access (PSE) and Message Access (MSE) servers,
    over RFCOMM, with two contacts and one SMS in the inbox. The command
    "sms" (PHONE_CMD) connects to Floss' notification server (MNS) and
    reports that SMS as new. What the servers are asked goes to
    PHONE_OBEX_LOG, one line each."""
    import struct
    from bumble import core, rfcomm, sdp

    PBAP_TARGET = bytes.fromhex("796135f0f0c511d809660800200c9a66")
    MAS_TARGET = bytes.fromhex("bb582b40420c11dbb0de0800200c9a66")
    MNS_TARGET = bytes.fromhex("bb582b41420c11dbb0de0800200c9a66")
    open(PHONE_OBEX_LOG, "w").close()

    def note(line):
        logger.info("phone: obex %s", line)
        with open(PHONE_OBEX_LOG, "a") as f:
            f.write(line + "\n")

    def headers(data):
        out, i = [], 0
        while i < len(data):
            hid = data[i]
            kind = hid >> 6
            if kind in (0, 1):
                n = struct.unpack(">H", data[i + 1:i + 3])[0]
                value = data[i + 3:i + n]
                if kind == 0:
                    value = value.decode("utf-16-be").rstrip("\0")
                i += n
            elif kind == 2:
                value, i = data[i + 1], i + 2
            else:
                value, i = struct.unpack(">I", data[i + 1:i + 5])[0], i + 5
            out.append((hid, value))
        return out

    def encode(code, hdrs=(), connect=False):
        body = bytes([0x10, 0, 0xFF, 0xFF]) if connect else b""
        for hid, value in hdrs:
            kind = hid >> 6
            if kind == 0:
                v = (value + "\0").encode("utf-16-be") if value else b""
                body += bytes([hid]) + struct.pack(">H", 3 + len(v)) + v
            elif kind == 1:
                body += bytes([hid]) + struct.pack(">H", 3 + len(value)) + value
            elif kind == 2:
                body += bytes([hid, value])
            else:
                body += bytes([hid]) + struct.pack(">I", value)
        return bytes([code]) + struct.pack(">H", 3 + len(body)) + body

    def app_params(data):
        out, i = {}, 0
        while i + 2 <= len(data):
            t, n = data[i], data[i + 1]
            out[t] = data[i + 2:i + 2 + n]
            i += 2 + n
        return out

    def tlv(tags):
        return b"".join(bytes([t, len(v)]) + v for t, v in tags)

    def bmessage():
        return (
            "BEGIN:BMSG\r\nVERSION:1.0\r\nSTATUS:UNREAD\r\nTYPE:SMS_GSM\r\nFOLDER:TELECOM/MSG/INBOX\r\n"
            "BEGIN:VCARD\r\nVERSION:2.1\r\nN:Doe;Jane\r\nFN:Jane Doe\r\nTEL:+4953112345\r\nEND:VCARD\r\n"
            "BEGIN:BENV\r\nBEGIN:BBODY\r\nCHARSET:UTF-8\r\n"
            f"LENGTH:{len(PHONE_SMS_TEXT) + 22}\r\nBEGIN:MSG\r\n{PHONE_SMS_TEXT}\r\nEND:MSG\r\n"
            "END:BBODY\r\nEND:BENV\r\nEND:BMSG\r\n"
        ).encode()

    def answer_get(kind, name, typ, params):
        """(body, response app params) for a GET."""
        if kind == "pbap":
            if typ == "x-bt/phonebook":
                if params.get(0x04) == b"\x00\x00":
                    return b"", tlv([(0x08, struct.pack(">H", 2))])
                return PHONE_CONTACTS.encode(), b""
            if typ == "x-bt/vcard-listing":
                return (b'<?xml version="1.0"?><vCard-listing version="1.0">'
                        b'<card handle="0.vcf" name="Doe;Jane"/><card handle="1.vcf" name="Muster;Max"/></vCard-listing>'), b""
            if typ == "x-bt/vcard":
                cards = PHONE_CONTACTS.split("END:VCARD\r\n")
                i = int(name.split(".")[0])
                return (cards[i] + "END:VCARD\r\n").encode(), b""
        else:
            if typ == "x-obex/folder-listing":
                return (b'<?xml version="1.0"?><folder-listing version="1.0"><folder name="inbox"/>'
                        b'<folder name="outbox"/><folder name="sent"/><folder name="deleted"/></folder-listing>'), b""
            if typ == "x-bt/MAP-msg-listing":
                return (f'<MAP-msg-listing version="1.0"><msg handle="{PHONE_SMS_HANDLE}" subject="{PHONE_SMS_TEXT}" '
                        'datetime="20261206T101500" sender_name="Jane Doe" sender_addressing="+4953112345" '
                        'type="SMS_GSM" size="17" text="yes" reception_status="complete" attachment_size="0" '
                        'priority="no" read="no" sent="no" protected="no"/></MAP-msg-listing>').encode(), b""
            if typ == "x-bt/message":
                return bmessage(), b""
        return None, b""

    class ObexServer:
        def __init__(self, dlc):
            self.dlc, self.buf, self.kind, self.path = dlc, b"", None, []
            self.put, self.put_headers, self.pending = [], [], []
            dlc.sink = self.on_data

        def send(self, data):
            self.dlc.write(data)

        def on_data(self, data):
            self.buf += bytes(data)
            while len(self.buf) >= 3:
                n = struct.unpack(">H", self.buf[1:3])[0]
                if len(self.buf) < n:
                    return
                pkt, self.buf = self.buf[:n], self.buf[n:]
                try:
                    self.on_packet(pkt)
                except Exception:
                    logger.exception("phone: obex packet")
                    self.send(encode(0xD0))

        def on_packet(self, pkt):
            op = pkt[0]
            if op == 0x80:  # CONNECT
                hdrs = dict(headers(pkt[7:]))
                target = hdrs.get(0x46)
                self.kind = {PBAP_TARGET: "pbap", MAS_TARGET: "map"}.get(target)
                note(f"{self.kind} connect")
                self.send(encode(0xA0, [(0xCB, 1), (0x4A, target)], connect=True) if self.kind else encode(0xC6, connect=True))
            elif op == 0x85:  # SETPATH
                flags = pkt[3]
                name = dict(headers(pkt[5:])).get(0x01)
                if flags & 1:
                    self.path = self.path[:-1]
                elif name == "" or name is None:
                    self.path = []
                else:
                    self.path.append(name)
                note(f"{self.kind} setpath /{'/'.join(self.path)}")
                self.send(encode(0xA0))
            elif op in (0x03, 0x83):  # GET
                h = dict(headers(pkt[3:]))
                # The next packet of a GET in progress: a GET without headers.
                if self.pending and not h:
                    self.continue_get()
                    return
                name, typ = h.get(0x01, ""), (h.get(0x42) or b"").rstrip(b"\0").decode()
                params = app_params(h.get(0x4C, b""))
                note(f"{self.kind} get {typ} {name!r}")
                body, rparams = answer_get(self.kind, name, typ, params)
                if body is None:
                    self.send(encode(0xC4))
                    return
                hdrs = [(0x4C, rparams)] if rparams else []
                # In packets the phone's way, to exercise CONTINUE.
                chunks = [body[i:i + 400] for i in range(0, len(body), 400)] or [b""]
                self.pending = chunks
                self.pending_headers = hdrs
                self.continue_get()
            elif op == 0x02 or op == 0x82:  # PUT
                hs = headers(pkt[3:])
                self.put_headers += [(k, v) for k, v in hs if k not in (0x48, 0x49)]
                for k, v in hs:
                    if k in (0x48, 0x49):
                        self.put.append(v)
                if op == 0x02:
                    self.send(encode(0x90))
                    return
                h = dict(self.put_headers)
                typ = (h.get(0x42) or b"").rstrip(b"\0").decode()
                params = app_params(h.get(0x4C, b""))
                body = b"".join(self.put)
                self.put, self.put_headers = [], []
                if typ == "x-bt/MAP-NotificationRegistration":
                    note(f"map notifications {params.get(0x0E, b'?')[0]}")
                elif typ == "x-bt/messageStatus":
                    note(f"map status {h.get(0x01)} indicator {params[0x17][0]} value {params[0x18][0]}")
                elif typ == "x-bt/message":
                    note(f"map push {h.get(0x01)!r}: {body.decode(errors='replace')!r}")
                    self.send(encode(0xA0, [(0x01, "0400000000000002")]))
                    return
                elif typ == "x-bt/MAP-messageUpdate":
                    note("map update inbox")
                self.send(encode(0xA0))
            elif op == 0x81:  # DISCONNECT
                note(f"{self.kind} disconnect")
                self.send(encode(0xA0))
            else:
                self.send(encode(0xD1))

        def continue_get(self):
            chunk = self.pending.pop(0)
            if self.pending:
                self.send(encode(0x90, self.pending_headers + [(0x48, chunk)]))
                self.pending_headers = []
            else:
                self.send(encode(0xA0, self.pending_headers + [(0x49, chunk)]))

    server = rfcomm.Server(dev)
    pse = server.listen(lambda dlc: ObexServer(dlc))
    mse = server.listen(lambda dlc: ObexServer(dlc))
    D, A = sdp.DataElement, sdp.ServiceAttribute

    def record(handle, cls, channel, profile, version, extra):
        return [
            A(sdp.SDP_SERVICE_RECORD_HANDLE_ATTRIBUTE_ID, D.unsigned_integer_32(handle)),
            A(sdp.SDP_BROWSE_GROUP_LIST_ATTRIBUTE_ID, D.sequence([D.uuid(sdp.SDP_PUBLIC_BROWSE_ROOT)])),
            A(sdp.SDP_SERVICE_CLASS_ID_LIST_ATTRIBUTE_ID, D.sequence([D.uuid(core.UUID.from_16_bits(cls))])),
            A(sdp.SDP_PROTOCOL_DESCRIPTOR_LIST_ATTRIBUTE_ID, D.sequence([
                D.sequence([D.uuid(core.BT_L2CAP_PROTOCOL_ID)]),
                D.sequence([D.uuid(core.BT_RFCOMM_PROTOCOL_ID), D.unsigned_integer_8(channel)]),
                D.sequence([D.uuid(core.UUID.from_16_bits(0x0008))]),
            ])),
            A(sdp.SDP_BLUETOOTH_PROFILE_DESCRIPTOR_LIST_ATTRIBUTE_ID, D.sequence([
                D.sequence([D.uuid(core.UUID.from_16_bits(profile)), D.unsigned_integer_16(version)]),
            ])),
        ] + [A(k, v) for k, v in extra]

    dev.sdp_service_records[0x00010006] = record(0x00010006, 0x112F, pse, 0x1130, 0x0101, [(0x0314, D.unsigned_integer_8(1))])
    dev.sdp_service_records[0x00010007] = record(0x00010007, 0x1132, mse, 0x1134, 0x0102, [
        (0x0315, D.unsigned_integer_8(0)), (0x0316, D.unsigned_integer_8(0x0A))])
    logger.info("phone: PBAP on RFCOMM %d, MAP on RFCOMM %d", pse, mse)

    # Bumble accepts DLCs only on multiplexers it did not open; Floss
    # opens PBAP and MAP on the one the phone opened for HFP (odd DLCIs:
    # servers on the initiator's side).
    orig_pn = rfcomm.Multiplexer.on_mcc_pn

    def on_mcc_pn(self, c_r, pn):
        if c_r and (pn.dlci & 1) and self.role == rfcomm.Multiplexer.Role.INITIATOR and self.acceptor:
            params = self.acceptor(pn.dlci >> 1)
            if not params:
                self.send_frame(rfcomm.RFCOMM_Frame.dm(c_r=1, dlci=pn.dlci))
                return
            dlc = rfcomm.DLC(self, dlci=pn.dlci, tx_max_frame_size=pn.max_frame_size,
                             tx_initial_credits=pn.initial_credits,
                             rx_max_frame_size=params[0], rx_initial_credits=params[1])
            self.dlcs[pn.dlci] = dlc
            dlc.on(dlc.EVENT_OPEN, lambda: self.emit(self.EVENT_DLC, dlc))
            dlc.accept()
            return
        orig_pn(self, c_r, pn)

    rfcomm.Multiplexer.on_mcc_pn = on_mcc_pn

    def attach(mux):
        PHONE_OBEX["mux"] = mux
        mux.acceptor = server.accept_dlc
        mux.on(mux.EVENT_DLC, server.on_dlc)

    async def sms(conn):
        """Reports the SMS as new to Floss' MNS."""
        channel = await rfcomm.find_rfcomm_channel_with_uuid(conn, "00001133-0000-1000-8000-00805f9b34fb")
        logger.info("phone: Floss' MNS on RFCOMM %s", channel)
        dlc = await PHONE_OBEX["mux"].open_dlc(channel)
        replies = asyncio.Queue()
        buf = bytearray()

        def on_data(data):
            buf.extend(data)
            while len(buf) >= 3 and len(buf) >= struct.unpack(">H", buf[1:3])[0]:
                n = struct.unpack(">H", buf[1:3])[0]
                replies.put_nowait(bytes(buf[:n]))
                del buf[:n]

        dlc.sink = on_data
        dlc.write(encode(0x80, [(0x46, MNS_TARGET)], connect=True))
        r = await replies.get()
        assert r[0] == 0xA0, r
        conn_id = dict(headers(r[7:])).get(0xCB, 1)
        event = (f'<MAP-event-report version="1.0"><event type="NewMessage" handle="{PHONE_SMS_HANDLE}" '
                 'folder="TELECOM/MSG/INBOX" msg_type="SMS_GSM"/></MAP-event-report>').encode()
        dlc.write(encode(0x82, [(0xCB, conn_id), (0x42, b"x-bt/MAP-event-report\0"),
                                (0x4C, tlv([(0x0F, b"\x00")])), (0x49, event)]))
        r = await replies.get()
        note(f"mns event sent: {r[0]:#x}")
        dlc.write(encode(0x81, [(0xCB, conn_id)]))
        await replies.get()
        await dlc.disconnect()

    PHONE_OBEX["attach"] = attach
    PHONE_OBEX["sms"] = sms


PHONE_KEYS = "/run/bumble-phone-keys"
PHONE_TRACK = ("Test Song", "Test Artist", "Test Album")


def phone_player(dev):
    """The phone's media player: an AVRCP target that plays PHONE_TRACK.
    Play status follows the A2DP stream's state: Floss sees "playing" while
    a file plays (set via set_playing). Every pass-through key Floss presses
    is appended to PHONE_KEYS as its name in lower case (play, pause, ...);
    play and pause also change the play status, as on a real phone."""
    from bumble import avc, avrcp

    class Player(avrcp.Delegate):
        async def on_key_event(self, key, pressed, data):
            if not pressed:
                return
            name = key.name.lower()
            logger.info("phone: key %s", name)
            with open(PHONE_KEYS, "a") as f:
                f.write(name + "\n")
            if name == "pause":
                set_playing(False)
            elif name == "play":
                set_playing(True)

    delegate = Player(
        supported_events=[
            avrcp.EventId.PLAYBACK_STATUS_CHANGED,
            avrcp.EventId.TRACK_CHANGED,
        ]
    )
    delegate.current_track_uid = 0  # a track is selected
    values = dict(zip(
        (avrcp.MediaAttributeId.TITLE, avrcp.MediaAttributeId.ARTIST_NAME,
         avrcp.MediaAttributeId.ALBUM_NAME),
        PHONE_TRACK,
    ))
    values[avrcp.MediaAttributeId.PLAYING_TIME] = "180000"

    # Bumble's target has no GetElementAttributes; answer it here.
    class Target(avrcp.Protocol):
        def _on_command_pdu(self, pdu_id, pdu):
            if pdu_id != avrcp.PduId.GET_ELEMENT_ATTRIBUTES:
                return super()._on_command_pdu(pdu_id, pdu)
            label = self.receive_command_state.transaction_label
            self.receive_command_state = None
            command = avrcp.Command.from_bytes(pdu_id, pdu)
            wanted = list(command.attribute_ids) or list(values)
            logger.info("phone: element attributes %s", [int(a) for a in wanted])
            self.send_avrcp_response(
                label,
                avc.ResponseFrame.ResponseCode.IMPLEMENTED_OR_STABLE,
                avrcp.GetElementAttributesResponse([
                    avrcp.MediaAttribute(a, avrcp.CharacterSetId.UTF_8, values[a])
                    for a in wanted if a in values
                ]),
            )

    protocol = Target(delegate)
    protocol.listen(dev)
    protocol.on(protocol.EVENT_START, lambda: logger.info("phone: AVRCP connected"))
    dev.sdp_service_records[0x00010004] = avrcp.TargetServiceSdpRecord(0x00010004).to_service_attributes()
    dev.sdp_service_records[0x00010005] = avrcp.ControllerServiceSdpRecord(0x00010005).to_service_attributes()

    def set_playing(playing):
        status = avrcp.PlayStatus.PLAYING if playing else avrcp.PlayStatus.PAUSED
        if delegate.playback_status == status:
            return
        delegate.playback_status = status
        logger.info("phone: play status %s", status.name)
        try:
            protocol.notify_playback_status_changed(status)
        except Exception:
            logger.exception("phone: notify failed")

    dev.phone_set_playing = set_playing


AVRCP_VOLUME = "/run/bumble-avrcp-volume"
AVRCP_PRESS = "/run/bumble-avrcp-press"
AVRCP_FIRST = "/run/bumble-headset-avrcp-first"


def avrcp_volume(dev):
    """AVRCP target with absolute volume, starting at 40 of 127. Writes every
    volume the audio gateway sets to AVRCP_VOLUME. A step written to
    AVRCP_PRESS is taken as the volume buttons: the headset goes there and
    tells the gateway."""
    from bumble import avrcp

    class Volume(avrcp.Delegate):
        async def set_absolute_volume(self, volume):
            logger.info("avrcp: volume set to %d", volume)
            self.volume = volume
            with open(AVRCP_VOLUME, "w") as f:
                f.write(f"{volume}\n")

    delegate = Volume(supported_events=[avrcp.EventId.VOLUME_CHANGED])
    delegate.volume = 40
    protocol = avrcp.Protocol(delegate)
    protocol.listen(dev)
    protocol.on(protocol.EVENT_START, lambda: logger.info("avrcp: connected"))
    dev.sdp_service_records[0x00010003] = avrcp.TargetServiceSdpRecord(0x00010003).to_service_attributes()
    dev.sdp_service_records[0x00010004] = avrcp.ControllerServiceSdpRecord(0x00010004).to_service_attributes()

    async def buttons():
        while True:
            await asyncio.sleep(0.2)
            try:
                with open(AVRCP_PRESS) as f:
                    volume = int(f.read())
                os.unlink(AVRCP_PRESS)
            except (FileNotFoundError, ValueError):
                continue
            logger.info("avrcp: buttons to %d", volume)
            delegate.volume = volume
            protocol.notify_volume_changed(volume)

    asyncio.get_event_loop().create_task(buttons())

    async def avrcp_first():
        """Like the soundcore P40i: the headset connects to Floss and opens
        AVRCP before any A2DP, when AVRCP_FIRST is written."""
        while True:
            await asyncio.sleep(0.2)
            try:
                os.unlink(AVRCP_FIRST)
            except FileNotFoundError:
                continue
            try:
                conn = dev.find_connection_by_bd_addr(
                    hci.Address(FLOSS_ADDRESS), transport=PhysicalTransport.BR_EDR)
                if conn is None:
                    conn = await dev.connect(FLOSS_ADDRESS, transport=PhysicalTransport.BR_EDR)
                    await conn.authenticate()
                    await conn.encrypt()
                await protocol.connect(conn)
                logger.info("avrcp: opened first, without A2DP")
            except Exception:
                logger.exception("avrcp: opening first failed")

    asyncio.get_event_loop().create_task(avrcp_first())


def hands_free(dev):
    """HFP hands-free unit with CVSD. During a call (SCO) it sends a 1 kHz
    tone as its microphone, 8 kHz S16LE (Floss passes CVSD data through as
    PCM; the emulated link has no codec), and counts what it receives in
    SCO_RX: bytes, and bytes of samples that are not silence."""
    import math
    import struct
    from bumble import hfp, rfcomm

    config = hfp.HfConfiguration(
        supported_hf_features=[],
        supported_hf_indicators=[],
        supported_audio_codecs=[hfp.AudioCodec.CVSD],
    )
    server = rfcomm.Server(dev)

    def on_dlc(dlc):
        logger.info("hfp: RFCOMM from the audio gateway")
        protocol = hfp.HfProtocol(dlc, config)

        async def slc():
            await protocol.initiate_slc()
            logger.info("hfp: service level connection up")
            await protocol.run()

        asyncio.create_task(slc())

    channel = server.listen(on_dlc)
    dev.sdp_service_records[0x00010002] = hfp.make_hf_sdp_records(0x00010002, channel, config)

    def on_sco_request(connection, link_type):
        logger.info("hfp: SCO request (link type %s)", link_type)
        params = hfp.ESCO_PARAMETERS[hfp.DefaultCodecParameters.ESCO_CVSD_S3].asdict()
        cls = hci.HCI_Enhanced_Accept_Synchronous_Connection_Request_Command
        names = {f.name for f in dataclasses.fields(cls)}
        asyncio.create_task(
            dev.send_command(cls(bd_addr=connection.peer_address, **{k: v for k, v in params.items() if k in names}))
        )

    rx = {"bytes": 0, "loud": 0}
    with open(SCO_RX, "w") as f:
        f.write("0 0\n")

    def on_sco_connection(link):
        logger.info("hfp: SCO up (handle 0x%04x)", link.handle)

        def on_packet(packet):
            data = packet.data
            rx["bytes"] += len(data)
            samples = struct.unpack(f"<{len(data) // 2}h", data[: len(data) // 2 * 2])
            rx["loud"] += 2 * sum(1 for x in samples if abs(x) > 300)
            if rx["bytes"] % 8000 < len(data):
                with open(SCO_RX, "w") as f:
                    f.write(f"{rx['bytes']} {rx['loud']}\n")

        link.sink = on_packet

        async def microphone():
            # 7.5 ms per packet: 60 samples at 8 kHz, on the loop's clock.
            loop = asyncio.get_running_loop()
            start, n, phase = loop.time(), 0, 0
            while link.handle in dev.sco_links:
                pcm = b""
                for _ in range(60):
                    pcm += struct.pack("<h", int(8000 * math.sin(phase)))
                    phase += 2 * math.pi * 1000 / 8000
                dev.host.send_sco_sdu(link.handle, pcm)
                n += 1
                await asyncio.sleep(max(0, start + n * 0.0075 - loop.time()))
            logger.info("hfp: SCO gone after %d packets", n)

        asyncio.create_task(microphone())

    dev.on("sco_request", on_sco_request)
    dev.on("sco_connection", on_sco_connection)
    logger.info("headset: HFP hands-free on RFCOMM channel %d", channel)


GATT_SERVICE = "12345678-1234-5678-1234-56789abcdef0"
GATT_RW = "12345678-1234-5678-1234-56789abcdef1"
GATT_NOTIFY = "12345678-1234-5678-1234-56789abcdef2"
GATT_WRITTEN = "/run/bumble-gatt-written"
CENTRAL_ADDRESS = "F0:F0:F0:F0:F0:03"
CENTRAL_GO = "/run/bumble-central-go"
CENTRAL_LOG = "/run/bumble-central.log"
ADVERTISEMENTS = "/run/bumble-advertisements"
APP_SERVICE = "12345678-1234-5678-1234-56789abcfe00"
APP_CHAR = "12345678-1234-5678-1234-56789abcfe01"


def gatt_peripheral(peer):
    """A GATT service on the LE peer: GATT_RW reads "hello" (then whatever
    was written last; every write is appended to GATT_WRITTEN as hex),
    GATT_NOTIFY notifies "tick N" twice a second while subscribed."""
    from bumble.gatt import Characteristic, CharacteristicValue, Service

    state = {"value": b"hello"}
    open(GATT_WRITTEN, "w").close()

    def write(connection, value):
        logger.info("gatt: written %s", value.hex())
        state["value"] = bytes(value)
        with open(GATT_WRITTEN, "a") as f:
            f.write(value.hex() + "\n")

    P = Characteristic.Properties
    rw = Characteristic(
        GATT_RW,
        P.READ | P.WRITE | P.WRITE_WITHOUT_RESPONSE,
        Characteristic.READABLE | Characteristic.WRITEABLE,
        CharacteristicValue(read=lambda connection: state["value"], write=write),
    )
    ticks = Characteristic(GATT_NOTIFY, P.READ | P.NOTIFY, Characteristic.READABLE, b"tick 0")
    peer.add_service(Service(GATT_SERVICE, [rw, ticks]))

    async def notify():
        n = 0
        while True:
            await asyncio.sleep(0.5)
            n += 1
            await peer.notify_subscribers(ticks, f"tick {n}".encode())

    peer.gatt_server.on(
        "characteristic_subscription",
        lambda connection, characteristic, notify_enabled, indicate_enabled: logger.info(
            "gatt: %s subscription notify=%s", characteristic.uuid, notify_enabled
        ),
    )
    asyncio.get_running_loop().create_task(notify())
    logger.info("gatt: service %s on the peer", GATT_SERVICE)


async def gatt_central(shared):
    """A second LE device as GATT client of Floss. It logs every
    advertisement it sees (address and local name) to ADVERTISEMENTS. Once
    CENTRAL_GO exists, it connects to the device advertising APP_SERVICE,
    reads APP_CHAR, writes "bumble" to it, subscribes and waits for two
    notifications; each step goes to CENTRAL_LOG."""
    from bumble.device import Peer

    ctrl = controller.Controller("central", link=shared, public_address=CENTRAL_ADDRESS)
    central = Device.with_hci("bumble-central", hci.Address(CENTRAL_ADDRESS), ctrl, ctrl)
    await central.power_on()
    open(ADVERTISEMENTS, "w").close()
    open(CENTRAL_LOG, "w").close()
    seen = {}

    def log(line):
        logger.info("central: %s", line)
        with open(CENTRAL_LOG, "a") as f:
            f.write(line + "\n")

    def on_advertisement(adv):
        name = adv.data.get(AdvertisingData.COMPLETE_LOCAL_NAME) or adv.data.get(
            AdvertisingData.SHORTENED_LOCAL_NAME
        )
        name = name.decode(errors="replace") if isinstance(name, bytes) else (name or "")
        # get_all gives one list of UUIDs per AD structure.
        flat = []
        for u in adv.data.get_all(AdvertisingData.COMPLETE_LIST_OF_128_BIT_SERVICE_CLASS_UUIDS) or []:
            flat.extend(str(x).lower() for x in (u if isinstance(u, list) else [u]))
        key = (str(adv.address), name, tuple(flat))
        if key not in seen:
            seen[key] = adv.address
            with open(ADVERTISEMENTS, "a") as f:
                f.write(f"{adv.address} {name} {' '.join(flat)}\n")

    central.on("advertisement", on_advertisement)
    await central.start_scanning(active=True, filter_duplicates=False)

    while not os.path.exists(CENTRAL_GO):
        await asyncio.sleep(0.3)
    target = None
    for _ in range(100):
        target = next((a for (_, _, u), a in seen.items() if any(APP_SERVICE in x for x in u)), None)
        if target:
            break
        await asyncio.sleep(0.2)
    if target is None:
        log(f"no advertisement with the application service; seen: {list(seen)}")
        return
    await central.stop_scanning()
    log(f"connecting to {target}")
    try:
        connection = await central.connect(
            target, transport=PhysicalTransport.LE, own_address_type=hci.OwnAddressType.PUBLIC
        )
        peer = Peer(connection)
        await peer.discover_services()
        await peer.discover_characteristics()
        chars = peer.get_characteristics_by_uuid(UUID(APP_CHAR))
        if not chars:
            log("characteristic not found")
            return
        char = chars[0]
        log(f"read {bytes(await char.read_value()).decode()}")
        await char.write_value(b"bumble", with_response=True)
        log("wrote bumble")
        got = asyncio.Queue()
        await char.subscribe(lambda value: got.put_nowait(bytes(value)))
        log("subscribed")
        for _ in range(2):
            value = await asyncio.wait_for(got.get(), 20)
            log(f"notified {value.decode()}")
        await connection.disconnect()
        log("done")
    except Exception as e:  # noqa: BLE001 (the test reads the log)
        log(f"failed: {e!r}")


PAIR_LOG = "/run/bumble-pair.log"
PASSKEY = "/run/bumble-passkey"
PAIR_INCOMING = "/run/bumble-pair-incoming"


def pair_log(line):
    with open(PAIR_LOG, "a") as f:
        f.write(line + "\n")
    logger.info("pairing: %s", line)


async def pairing_device(shared, address, name, io, cod, incoming=False):
    """A BR/EDR device for the pairing tests with IO capability `io`. It
    accepts numeric comparison, logging the number to PAIR_LOG; a keyboard
    types the passkey the test writes to PASSKEY. With `incoming` it pairs
    with Floss by itself when PAIR_INCOMING is written."""
    from bumble import pairing, smp
    from bumble.device import DeviceConfiguration

    class Delegate(pairing.PairingDelegate):
        def __init__(self):
            super().__init__(io_capability=io)

        async def accept(self):
            return True

        async def confirm(self, auto=False):
            pair_log(f"{name} confirm")
            return True

        async def compare_numbers(self, number, digits):
            pair_log(f"{name} compare {number:06d}")
            return True

        async def get_number(self):
            for _ in range(300):
                try:
                    with open(PASSKEY) as f:
                        n = int(f.read().strip())
                    os.unlink(PASSKEY)
                    pair_log(f"{name} typed {n:06d}")
                    return n
                except (FileNotFoundError, ValueError):
                    await asyncio.sleep(0.1)
            return None

        async def display_number(self, number, digits):
            pair_log(f"{name} display {number:06d}")

    ctrl = controller.Controller(name, link=shared, public_address=address)
    ctrl.lmp_features = (
        F.EXTENDED_FEATURES
        | F.ENCRYPTION
        | F.EXTENDED_INQUIRY_RESPONSE
        | F.SECURE_SIMPLE_PAIRING_CONTROLLER_SUPPORT
        | F.SECURE_SIMPLE_PAIRING_HOST_SUPPORT
    )
    # Without Secure Connections, and without SMP over BR/EDR: see
    # a2dp_headset.
    config = DeviceConfiguration(
        name=name, address=hci.Address(address), classic_enabled=True,
        classic_sc_enabled=False, class_of_device=cod,
    )
    dev = Device.from_config_with_hci(config, ctrl, ctrl)
    dev.pairing_config_factory = lambda _conn: pairing.PairingConfig(
        sc=False, mitm=True, bonding=True, delegate=Delegate())
    await dev.power_on()
    dev.l2cap_channel_manager.deregister_fixed_channel(smp.SMP_BR_CID)
    await dev.set_discoverable(True)
    await dev.set_connectable(True)

    async def pair_on_demand():
        while True:
            await asyncio.sleep(0.2)
            try:
                os.unlink(PAIR_INCOMING)
            except FileNotFoundError:
                continue
            try:
                conn = await dev.connect(FLOSS_ADDRESS, transport=PhysicalTransport.BR_EDR)
                await conn.authenticate()
                await conn.encrypt()
                pair_log(f"{name} paired with Floss")
            except Exception:
                logger.exception("pairing with Floss failed")

    if incoming:
        asyncio.get_running_loop().create_task(pair_on_demand())
    logger.info("%s %s: ready for pairing (io %s)", name, address, io.name)
    return dev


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

    if "gatt" in sys.argv[1:]:
        logging.getLogger("bumble.gatt_server").setLevel(logging.DEBUG)
        gatt_peripheral(peer)
        asyncio.get_running_loop().create_task(gatt_central(shared))

    if "a2dp" in sys.argv[1:]:
        headset = await a2dp_headset(shared, with_hfp="hfp" in sys.argv[1:], with_aac="aac" in sys.argv[1:])  # noqa: F841 (keeps it alive)

    if "phone" in sys.argv[1:]:
        phone = await a2dp_phone(shared)  # noqa: F841 (keeps it alive)

    if "pairing" in sys.argv[1:]:
        from bumble.pairing import PairingDelegate as PD
        pairing_devices = [  # noqa: F841 (keeps them alive)
            # Numeric comparison, paired from Floss.
            await pairing_device(shared, "F0:F0:F0:F0:F0:05", "bumble-confirm",
                                 PD.DISPLAY_OUTPUT_AND_YES_NO_INPUT, 0x5A020C),
            # A keyboard: Floss shows a passkey, the keyboard types it.
            await pairing_device(shared, "F0:F0:F0:F0:F0:06", "bumble-keyboard",
                                 PD.KEYBOARD_INPUT_ONLY, 0x002540),
            # Numeric comparison, paired from the device (incoming).
            await pairing_device(shared, "F0:F0:F0:F0:F0:07", "bumble-incoming",
                                 PD.DISPLAY_OUTPUT_AND_YES_NO_INPUT, 0x5A020C, incoming=True),
        ]

    await asyncio.get_running_loop().create_future()


if __name__ == "__main__":
    bumble.logging.setup_basic_logging()
    asyncio.run(main())

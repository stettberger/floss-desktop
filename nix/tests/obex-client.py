"""Uses PhonebookAccess1 and MessageAccess1 as obexd clients do, against
the emulated phone, and prints what it got, one fact per line, for the
phone VM test. Usage: obex-client.py ADDRESS"""

import sys
import time

import dbus

ADDR = sys.argv[1]
bus = dbus.SessionBus()
client = dbus.Interface(bus.get_object("org.bluez.obex", "/org/bluez/obex"), "org.bluez.obex.Client1")


def wait(transfer):
    props = dbus.Interface(bus.get_object("org.bluez.obex", transfer), "org.freedesktop.DBus.Properties")
    for _ in range(100):
        try:
            status = props.Get("org.bluez.obex.Transfer1", "Status")
        except dbus.DBusException:
            return "complete"  # gone: finished
        if status in ("complete", "error"):
            return status
        time.sleep(0.1)
    return "timeout"


# Phonebook
s = client.CreateSession(ADDR, {"Target": "pbap"})
pb = dbus.Interface(bus.get_object("org.bluez.obex", s), "org.bluez.obex.PhonebookAccess1")
pb.Select("int", "pb")
print("size", int(pb.GetSize()))
for handle, name in pb.List({}):
    print("card", handle, name)
t, _ = pb.PullAll("/tmp/pb.vcf", {"Format": "vcard30"})
print("pullall", wait(t))
print("vcf", open("/tmp/pb.vcf").read().count("BEGIN:VCARD"))
t, _ = pb.Pull("1.vcf", "/tmp/one.vcf", {})
print("pull", wait(t), "Max Muster" in open("/tmp/one.vcf").read())
client.RemoveSession(s)

# Messages
s = client.CreateSession(ADDR, {"Target": "map"})
mas = dbus.Interface(bus.get_object("org.bluez.obex", s), "org.bluez.obex.MessageAccess1")
mas.SetFolder("telecom/msg")
print("folders", " ".join(str(f["Name"]) for f in mas.ListFolders({})))
msgs = mas.ListMessages("inbox", {})
for path, props in msgs:
    print("message", props["Sender"], props["Subject"], props["Type"], bool(props["Read"]))
path = msgs[0][0]
msg = dbus.Interface(bus.get_object("org.bluez.obex", path), "org.bluez.obex.Message1")
t, _ = msg.Get("/tmp/msg.bmsg", False)
print("get", wait(t), "Hallo vom Telefon" in open("/tmp/msg.bmsg").read())
dbus.Interface(bus.get_object("org.bluez.obex", path), "org.freedesktop.DBus.Properties").Set(
    "org.bluez.obex.Message1", "Read", dbus.Boolean(True))
print("read set")
client.RemoveSession(s)

"""Exercise Flow through AT-SPI. Run via check-accesskit.sh for isolation."""

import os
import subprocess
import sys
import time
from xml.etree import ElementTree

from gi.repository import Gio, GLib

# Setting ScreenReaderEnabled must be confined to our private test bus.
if os.environ.get("FLOW_TEST_SESSION") != "isolated" or not os.environ.get("DBUS_SESSION_BUS_ADDRESS"):
    raise SystemExit("Run check-accesskit.sh to create an isolated test session")

PROPS = "org.freedesktop.DBus.Properties"
DBUS = "org.freedesktop.DBus"
ACCESSIBLE = "org.a11y.atspi.Accessible"
ACTION = "org.a11y.atspi.Action"
REGISTRY = ("org.a11y.atspi.Registry", "/org/a11y/atspi/accessible/root")
A11Y = ("org.a11y.Bus", "/org/a11y/bus")
# AT-SPI role numbers and state bit from atspi-constants.h
CHECK_BOX, FRAME, BUTTON, APPLICATION = 7, 23, 43, 75
CHECKED = 1 << 4


def call(bus, obj, interface, method, args=None):
    return bus.call_sync(*obj, interface, method, args, None,
                         Gio.DBusCallFlags.NONE, 3000, None).unpack()


session = Gio.bus_get_sync(Gio.BusType.SESSION, None)
for key in ("IsEnabled", "ScreenReaderEnabled"):
    call(session, A11Y, PROPS, "Set", GLib.Variant(
        "(ssv)", ("org.a11y.Status", key, GLib.Variant("b", True))))
address, = call(session, A11Y, "org.a11y.Bus", "GetAddress")
flags = Gio.DBusConnectionFlags
bus = Gio.DBusConnection.new_for_address_sync(
    address, flags.AUTHENTICATION_CLIENT | flags.MESSAGE_BUS_CONNECTION, None, None)


def accessible(obj, method):
    return call(bus, obj, ACCESSIBLE, method)[0]


def controls():
    for root in accessible(REGISTRY, "GetChildren"):
        pid, = call(bus, (DBUS, "/org/freedesktop/DBus"), DBUS,
                    "GetConnectionUnixProcessID", GLib.Variant("(s)", (root[0],)))
        if pid != app.pid or accessible(root, "GetRole") != APPLICATION:
            continue
        pending = list(accessible(root, "GetChildren"))
        found = {}
        while pending:
            node = pending.pop()
            role = accessible(node, "GetRole")
            name, = call(bus, node, PROPS, "Get", GLib.Variant("(ss)", (ACCESSIBLE, "Name")))
            found[role, name] = node
            pending.extend(accessible(node, "GetChildren"))
        if (any(role == FRAME for role, _ in found) and (BUTTON, "Run") in found
                and (CHECK_BOX, "Dry Run") in found and (CHECK_BOX, "Keep Originals") in found):
            return root, found


def wait_for(check, description, timeout=10):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if app.poll() is not None:
            raise RuntimeError(f"Flow exited with {app.returncode}")
        try:
            value = check()
            if value:
                return value
        except GLib.Error:  # AT-SPI may register the root before all children.
            pass
        time.sleep(0.1)
    raise RuntimeError("AT-SPI timeout waiting for " + description)


def checked(node):
    return bool(accessible(node, "GetState")[0] & CHECKED)


EVENT = "org.a11y.atspi.Event.Object"
DAEMON = (DBUS, "/org/freedesktop/DBus")
context = GLib.MainContext.default()


def pump():
    while context.pending():
        context.iteration(False)


def set_reader(value):
    call(session, A11Y, PROPS, "Set", GLib.Variant(
        "(ssv)", ("org.a11y.Status", "ScreenReaderEnabled", GLib.Variant("b", value))))
    reply, = call(session, A11Y, PROPS, "Get", GLib.Variant(
        "(ss)", ("org.a11y.Status", "ScreenReaderEnabled")))
    if reply is not value:
        raise RuntimeError("org.a11y.Status.ScreenReaderEnabled did not change")
    print("org.a11y.Status.ScreenReaderEnabled =", reply)


def owner(root):
    return call(bus, DAEMON, DBUS, "NameHasOwner", GLib.Variant("(s)", (root[0],)))[0]


def disconnect(root):
    set_reader(False)
    wait_for(lambda: root not in accessible(REGISTRY, "GetChildren"), "Registry removal")
    print("PASS: removed", root, "from Registry")
    wait_for(lambda: not owner(root), "old AT-SPI bus name to disappear")
    print("PASS: previous AT-SPI bus name has no owner")


def verify_extents(tree):
    # Text methods return four out arguments, Component returns one structure.
    # Check the introspection schema and the actual replies independently.
    for node in tree.values():
        if "org.a11y.atspi.Text" not in accessible(node, "GetInterfaces"):
            continue
        xml, = call(bus, node, "org.freedesktop.DBus.Introspectable", "Introspect")
        schema = ElementTree.fromstring(xml)
        for iface, method, args, expected in [
            ("Component", "GetExtents", GLib.Variant("(u)", (0,)), ["(iiii)"]),
            ("Text", "GetCharacterExtents", GLib.Variant("(iu)", (0, 0)), ["i"] * 4),
            ("Text", "GetRangeExtents", GLib.Variant("(iiu)", (0, 1, 0)), ["i"] * 4),
        ]:
            interface = "org.a11y.atspi." + iface
            path = f"interface[@name='{interface}']/method[@name='{method}']/arg[@direction='out']"
            if [arg.get("type") for arg in schema.findall(path)] != expected:
                raise RuntimeError(f"Unexpected {method} introspection")
            result = bus.call_sync(*node, interface, method, args, None,
                                   Gio.DBusCallFlags.NONE, 3000, None)
            if result.get_type_string() != "(" + "".join(expected) + ")":
                raise RuntimeError(f"Unexpected {method} reply")
        print("PASS: AT-SPI component and text bounds match their D-Bus contracts")
        return
    raise RuntimeError("No AT-SPI text object found")


def inspect_tree():
    root, tree = wait_for(controls, "Flow application, frame and controls", timeout=60)
    dry = tree[CHECK_BOX, "Dry Run"]
    keep = tree[CHECK_BOX, "Keep Originals"]
    if not checked(dry) or not checked(keep):
        raise RuntimeError("Expected Dry Run and Keep Originals to be checked")
    verify_extents(tree)
    actions, = call(bus, keep, ACTION, "GetActions")
    if not actions or actions[0][0] != "click":
        raise RuntimeError(f"Unexpected Keep Originals actions: {actions}")
    print("PASS: registered PID", app.pid, "root", root, "Keep Originals", keep[1])
    return root, keep, dry


def exercise(keep, dry):
    received = []

    def state_changed(connection, sender, path, interface, member, params):
        received.append((sender, path, interface, member, params))

    subscription = bus.signal_subscribe(keep[0], EVENT, "StateChanged", keep[1],
        "checked", Gio.DBusSignalFlags.NONE, state_changed)
    # Order AddMatch before DoAction on this bus connection.
    call(bus, DAEMON, DBUS, "GetId")
    try:
        for expected in (False, True):
            received.clear()
            ok, = call(bus, keep, ACTION, "DoAction", GLib.Variant("(i)", (0,)))
            if not ok:
                raise RuntimeError("Keep Originals click was rejected")
            wait_for(lambda: checked(keep) == expected and checked(dry), "checkbox transition")
            wait_for(lambda: pump() or received, "Keep Originals checked event")
            sender, path, interface, member, params = received[0]
            print(f"{sender} {path} {interface}.{member}", params.get_type_string(), params.print_(True))
            if (sender, path) != keep or interface != EVENT or member != "StateChanged":
                raise RuntimeError("Unexpected event sender, path or signal")
            if (params.get_type_string() != "(siiva{sv})"
                    or params.get_child_value(3).get_variant().get_type_string() != "u"
                    or params.unpack() != ("checked", int(expected), 0, 0, {})):
                raise RuntimeError("Unexpected StateChanged signature or payload")
        print("PASS: checked false and true, Dry Run remained on")
    finally:
        bus.signal_unsubscribe(subscription)


app = subprocess.Popen([sys.argv[1]], stdin=subprocess.DEVNULL)
try:
    root, keep, dry = inspect_tree()
    exercise(keep, dry)
    set_reader(True)
    # Allow a spurious reconnect, if any, to surface before checking the original name.
    time.sleep(0.6)
    repeated, keep_after, dry_after = inspect_tree()
    if not owner(root) or repeated != root or keep_after != keep or dry_after != dry:
        raise RuntimeError("Repeated true changed the AT-SPI connection or tree")
    exercise(keep, dry)
    print("PASS: setting true twice preserved the original connection and controls")
    disconnect(root)
    set_reader(True)
    restored, keep, dry = inspect_tree()
    if restored[0] == root[0]:
        raise RuntimeError("Reactivation reused an obsolete bus name")
    exercise(keep, dry)
    print("PASS: re-enabled AT-SPI on the same Flow process and restored both actions")
    disconnect(restored)
    print("PASS: complete AT-SPI lifecycle")
finally:
    app.terminate()
    try:
        app.wait(timeout=3)
    except subprocess.TimeoutExpired:
        app.kill()
        app.wait()

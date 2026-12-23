#!/usr/bin/python3
"""Isolated-bus mock StatusNotifierItem + DBusMenu + MPRIS2 client for rusti M2 checks.

Exports on the active DBUS_SESSION_BUS_ADDRESS:
  - org.kde.StatusNotifierItem at /StatusNotifierItem (24x24 ARGB32 IconPixmap)
  - com.canonical.dbusmenu at /MenuBar (AboutToShow, GetLayout, Event)
  - org.mpris.MediaPlayer2 + org.mpris.MediaPlayer2.Player at /org/mpris/MediaPlayer2
    under well-known name org.mpris.MediaPlayer2.rusti_test
and registers the tray item with org.kde.StatusNotifierWatcher.
"""

from __future__ import annotations

import argparse
import math
import os
import signal
import sys
import time

try:
    from gi.repository import Gio, GLib
except ImportError as exc:
    sys.exit(
        f"error: PyGObject (gi.repository.Gio/GLib) is required (try /usr/bin/python3): {exc}"
    )

try:
    from gi.repository import GLibUnix
except ImportError:
    GLibUnix = None

WATCHER_BUS_NAME = "org.kde.StatusNotifierWatcher"
WATCHER_OBJECT_PATH = "/StatusNotifierWatcher"
WATCHER_INTERFACE = "org.kde.StatusNotifierWatcher"

SNI_OBJECT_PATH = "/StatusNotifierItem"
SNI_INTERFACE = "org.kde.StatusNotifierItem"

MENU_OBJECT_PATH = "/MenuBar"
MENU_INTERFACE = "com.canonical.dbusmenu"

MPRIS_BUS_NAME = "org.mpris.MediaPlayer2.rusti_test"
MPRIS_OBJECT_PATH = "/org/mpris/MediaPlayer2"
MPRIS_ROOT_INTERFACE = "org.mpris.MediaPlayer2"
MPRIS_PLAYER_INTERFACE = "org.mpris.MediaPlayer2.Player"

SNI_XML = """
<node>
  <interface name="org.kde.StatusNotifierItem">
    <property name="Category" type="s" access="read"/>
    <property name="Id" type="s" access="read"/>
    <property name="Title" type="s" access="read"/>
    <property name="Status" type="s" access="read"/>
    <property name="IconName" type="s" access="read"/>
    <property name="IconThemePath" type="s" access="read"/>
    <property name="IconPixmap" type="a(iiay)" access="read"/>
    <property name="ItemIsMenu" type="b" access="read"/>
    <property name="Menu" type="o" access="read"/>
    <property name="ToolTip" type="(sa(iiay)ss)" access="read"/>
    <method name="Activate">
      <arg name="x" type="i" direction="in"/>
      <arg name="y" type="i" direction="in"/>
    </method>
    <method name="SecondaryActivate">
      <arg name="x" type="i" direction="in"/>
      <arg name="y" type="i" direction="in"/>
    </method>
    <method name="Scroll">
      <arg name="delta" type="i" direction="in"/>
      <arg name="orientation" type="s" direction="in"/>
    </method>
    <signal name="NewTitle"/>
    <signal name="NewIcon"/>
    <signal name="NewToolTip"/>
    <signal name="NewStatus">
      <arg name="status" type="s"/>
    </signal>
  </interface>
</node>
"""

DBUSMENU_XML = """
<node>
  <interface name="com.canonical.dbusmenu">
    <property name="Version" type="u" access="read"/>
    <property name="Status" type="s" access="read"/>
    <property name="TextDirection" type="s" access="read"/>
    <method name="AboutToShow">
      <arg name="id" type="i" direction="in"/>
      <arg name="needUpdate" type="b" direction="out"/>
    </method>
    <method name="GetLayout">
      <arg name="parentId" type="i" direction="in"/>
      <arg name="recursionDepth" type="i" direction="in"/>
      <arg name="propertyNames" type="as" direction="in"/>
      <arg name="revision" type="u" direction="out"/>
      <arg name="layout" type="(ia{sv}av)" direction="out"/>
    </method>
    <method name="Event">
      <arg name="id" type="i" direction="in"/>
      <arg name="eventId" type="s" direction="in"/>
      <arg name="data" type="v" direction="in"/>
      <arg name="timestamp" type="u" direction="in"/>
    </method>
  </interface>
</node>
"""

MPRIS_XML = """
<node>
  <interface name="org.mpris.MediaPlayer2">
    <property name="CanQuit" type="b" access="read"/>
    <property name="CanRaise" type="b" access="read"/>
    <property name="HasTrackList" type="b" access="read"/>
    <property name="Identity" type="s" access="read"/>
    <property name="SupportedUriSchemes" type="as" access="read"/>
    <property name="SupportedMimeTypes" type="as" access="read"/>
    <method name="Raise"/>
    <method name="Quit"/>
  </interface>
  <interface name="org.mpris.MediaPlayer2.Player">
    <property name="PlaybackStatus" type="s" access="read"/>
    <property name="Metadata" type="a{sv}" access="read"/>
    <property name="CanControl" type="b" access="read"/>
    <property name="CanPlay" type="b" access="read"/>
    <property name="CanPause" type="b" access="read"/>
    <property name="CanGoNext" type="b" access="read"/>
    <property name="CanGoPrevious" type="b" access="read"/>
    <property name="CanSeek" type="b" access="read"/>
    <method name="PlayPause"/>
    <method name="Play"/>
    <method name="Pause"/>
    <method name="Stop"/>
    <method name="Next"/>
    <method name="Previous"/>
  </interface>
</node>
"""


def build_argb32_badge(size: int = 24) -> bytes:
    """Build a crisp 24x24 network-byte-order ARGB32 circular badge."""
    buf = bytearray(size * size * 4)
    center = (size - 1) / 2.0
    outer_r = size * 0.42
    inner_r = size * 0.24
    dot_r = size * 0.14

    for y in range(size):
        for x in range(size):
            dist = math.hypot(x - center, y - center)
            idx = (y * size + x) * 4
            if dist <= dot_r:
                # Bright inner dot (#c0caf5)
                a, r, g, b = 0xFF, 0xC0, 0xCA, 0xF5
            elif dist <= inner_r:
                # Dark ring gap (#181c24)
                a, r, g, b = 0xE6, 0x18, 0x1C, 0x24
            elif dist <= outer_r:
                # Soft-edged Tokyo Night accent ring (#7aa2f7)
                edge = min(1.0, max(0.0, outer_r - dist + 0.5))
                a = int(round(255 * edge))
                r, g, b = 0x7A, 0xA2, 0xF7
            else:
                a = r = g = b = 0
            buf[idx : idx + 4] = bytes((a, r, g, b))
    return bytes(buf)


class MockTrayMprisService:
    def __init__(self, conn: Gio.DBusConnection) -> None:
        self.conn = conn
        self.pixmap_bytes = build_argb32_badge(24)
        self.menu_revision = 1
        self.quiet_mode = 1
        self.playback_status = "Playing"
        self.tracks = [
            ("Midnight Architecture", ["Rusti Ensemble"], "Umbriel Sessions"),
            ("Calm Telemetry", ["Wayland Quartet"], "Umbriel Sessions"),
        ]
        self.track_idx = 0
        self.cover = None
        self.reg_ids: list[int] = []

    def export(self) -> None:
        sni_info = Gio.DBusNodeInfo.new_for_xml(SNI_XML).interfaces[0]
        menu_info = Gio.DBusNodeInfo.new_for_xml(DBUSMENU_XML).interfaces[0]
        mpris_node = Gio.DBusNodeInfo.new_for_xml(MPRIS_XML)

        self.reg_ids.append(
            self.conn.register_object(
                SNI_OBJECT_PATH,
                sni_info,
                self._on_sni_method,
                self._on_sni_get_property,
                None,
            )
        )
        self.reg_ids.append(
            self.conn.register_object(
                MENU_OBJECT_PATH,
                menu_info,
                self._on_menu_method,
                self._on_menu_get_property,
                None,
            )
        )
        for iface in mpris_node.interfaces:
            self.reg_ids.append(
                self.conn.register_object(
                    MPRIS_OBJECT_PATH,
                    iface,
                    self._on_mpris_method,
                    self._on_mpris_get_property,
                    None,
                )
            )

    def acquire_mpris_name(self) -> None:
        reply = self.conn.call_sync(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "RequestName",
            GLib.Variant("(su)", (MPRIS_BUS_NAME, 0x4)),  # DBUS_NAME_FLAG_DO_NOT_QUEUE
            GLib.VariantType("(u)"),
            Gio.DBusCallFlags.NONE,
            3000,
            None,
        )
        code = reply.unpack()[0]
        if code not in (1, 4):  # PRIMARY_OWNER or ALREADY_OWNER
            raise RuntimeError(
                f"failed to acquire MPRIS bus name {MPRIS_BUS_NAME} (reply={code})"
            )

    def register_tray_with_watcher(self, timeout_secs: float = 10.0) -> None:
        deadline = time.monotonic() + timeout_secs
        last_err: Exception | None = None
        while time.monotonic() < deadline:
            try:
                self.conn.call_sync(
                    WATCHER_BUS_NAME,
                    WATCHER_OBJECT_PATH,
                    WATCHER_INTERFACE,
                    "RegisterStatusNotifierItem",
                    GLib.Variant("(s)", (SNI_OBJECT_PATH,)),
                    None,
                    Gio.DBusCallFlags.NONE,
                    2000,
                    None,
                )
                return
            except GLib.Error as err:
                last_err = err
                time.sleep(0.1)
        raise RuntimeError(
            f"timed out registering StatusNotifierItem with {WATCHER_BUS_NAME}: {last_err}"
        )

    def _on_sni_method(
        self,
        _conn: Gio.DBusConnection,
        _sender: str,
        _object_path: str,
        _interface_name: str,
        method_name: str,
        _parameters: GLib.Variant,
        invocation: Gio.DBusMethodInvocation,
    ) -> None:
        if method_name in ("Activate", "SecondaryActivate", "Scroll"):
            invocation.return_value(None)
        else:
            invocation.return_dbus_error(
                "org.freedesktop.DBus.Error.UnknownMethod",
                f"unknown SNI method {method_name}",
            )

    def _on_sni_get_property(
        self,
        _conn: Gio.DBusConnection,
        _sender: str,
        _object_path: str,
        _interface_name: str,
        property_name: str,
    ) -> GLib.Variant | None:
        if property_name == "Category":
            return GLib.Variant("s", "ApplicationStatus")
        if property_name == "Id":
            return GLib.Variant("s", "rusti-mock-tray")
        if property_name == "Title":
            return GLib.Variant("s", "Rusti Mock Tray")
        if property_name == "Status":
            return GLib.Variant("s", "Active")
        if property_name == "IconName":
            return GLib.Variant("s", "")
        if property_name == "IconThemePath":
            return GLib.Variant("s", "")
        if property_name == "IconPixmap":
            return GLib.Variant("a(iiay)", [(24, 24, self.pixmap_bytes)])
        if property_name == "ItemIsMenu":
            return GLib.Variant("b", False)
        if property_name == "Menu":
            return GLib.Variant("o", MENU_OBJECT_PATH)
        if property_name == "ToolTip":
            return GLib.Variant(
                "(sa(iiay)ss)",
                ("", [], "Rusti Mock Tray", "Isolated M2 tray item"),
            )
        return None

    def _build_menu_layout(self) -> GLib.Variant:
        children = [
            GLib.Variant(
                "(ia{sv}av)",
                (
                    1,
                    {
                        "label": GLib.Variant("s", "Open Mock App"),
                        "enabled": GLib.Variant("b", True),
                        "visible": GLib.Variant("b", True),
                    },
                    [],
                ),
            ),
            GLib.Variant(
                "(ia{sv}av)",
                (
                    2,
                    {
                        "type": GLib.Variant("s", "separator"),
                        "visible": GLib.Variant("b", True),
                    },
                    [],
                ),
            ),
            GLib.Variant(
                "(ia{sv}av)",
                (
                    3,
                    {
                        "label": GLib.Variant("s", "Quiet Mode"),
                        "enabled": GLib.Variant("b", True),
                        "visible": GLib.Variant("b", True),
                        "toggle-type": GLib.Variant("s", "checkmark"),
                        "toggle-state": GLib.Variant("i", self.quiet_mode),
                    },
                    [],
                ),
            ),
        ]
        return GLib.Variant("(u(ia{sv}av))", (self.menu_revision, (0, {}, children)))

    def _on_menu_method(
        self,
        _conn: Gio.DBusConnection,
        _sender: str,
        _object_path: str,
        _interface_name: str,
        method_name: str,
        parameters: GLib.Variant,
        invocation: Gio.DBusMethodInvocation,
    ) -> None:
        if method_name == "AboutToShow":
            invocation.return_value(GLib.Variant("(b)", (False,)))
        elif method_name == "GetLayout":
            invocation.return_value(self._build_menu_layout())
        elif method_name == "Event":
            item_id, event_id, _data, _timestamp = parameters.unpack()
            if item_id == 3 and event_id == "clicked":
                self.quiet_mode = 0 if self.quiet_mode else 1
                self.menu_revision += 1
            invocation.return_value(None)
        else:
            invocation.return_dbus_error(
                "org.freedesktop.DBus.Error.UnknownMethod",
                f"unknown DBusMenu method {method_name}",
            )

    def _on_menu_get_property(
        self,
        _conn: Gio.DBusConnection,
        _sender: str,
        _object_path: str,
        _interface_name: str,
        property_name: str,
    ) -> GLib.Variant | None:
        if property_name == "Version":
            return GLib.Variant("u", 3)
        if property_name == "Status":
            return GLib.Variant("s", "normal")
        if property_name == "TextDirection":
            return GLib.Variant("s", "ltr")
        return None

    def _current_metadata_variant(self) -> GLib.Variant:
        title, artists, album = self.tracks[self.track_idx]
        return GLib.Variant(
            "a{sv}",
            {
                **({"mpris:artUrl": GLib.Variant("s", self.cover)} if self.cover and not self.track_idx else {}),
                "mpris:trackid": GLib.Variant(
                    "o", f"/org/mpris/MediaPlayer2/Track/{self.track_idx + 1}"
                ),
                "xesam:title": GLib.Variant("s", title),
                "xesam:artist": GLib.Variant("as", artists),
                "xesam:album": GLib.Variant("s", album),
            },
        )

    def _emit_mpris_properties_changed(self, changed: dict[str, GLib.Variant]) -> None:
        self.conn.emit_signal(
            None,
            MPRIS_OBJECT_PATH,
            "org.freedesktop.DBus.Properties",
            "PropertiesChanged",
            GLib.Variant("(sa{sv}as)", (MPRIS_PLAYER_INTERFACE, changed, [])),
        )

    def _on_mpris_method(
        self,
        _conn: Gio.DBusConnection,
        _sender: str,
        _object_path: str,
        interface_name: str,
        method_name: str,
        _parameters: GLib.Variant,
        invocation: Gio.DBusMethodInvocation,
    ) -> None:
        if interface_name == MPRIS_ROOT_INTERFACE and method_name in ("Raise", "Quit"):
            invocation.return_value(None)
            return

        if interface_name == MPRIS_PLAYER_INTERFACE:
            if method_name == "PlayPause":
                self.playback_status = (
                    "Paused" if self.playback_status == "Playing" else "Playing"
                )
                self._emit_mpris_properties_changed(
                    {"PlaybackStatus": GLib.Variant("s", self.playback_status)}
                )
                invocation.return_value(None)
                return
            if method_name == "Play":
                self.playback_status = "Playing"
                self._emit_mpris_properties_changed(
                    {"PlaybackStatus": GLib.Variant("s", self.playback_status)}
                )
                invocation.return_value(None)
                return
            if method_name == "Pause":
                self.playback_status = "Paused"
                self._emit_mpris_properties_changed(
                    {"PlaybackStatus": GLib.Variant("s", self.playback_status)}
                )
                invocation.return_value(None)
                return
            if method_name == "Stop":
                self.playback_status = "Stopped"
                self._emit_mpris_properties_changed(
                    {"PlaybackStatus": GLib.Variant("s", self.playback_status)}
                )
                invocation.return_value(None)
                return
            if method_name in ("Next", "Previous"):
                delta = 1 if method_name == "Next" else -1
                self.track_idx = (self.track_idx + delta) % len(self.tracks)
                self._emit_mpris_properties_changed(
                    {"Metadata": self._current_metadata_variant()}
                )
                invocation.return_value(None)
                return

        invocation.return_dbus_error(
            "org.freedesktop.DBus.Error.UnknownMethod",
            f"unknown method {interface_name}.{method_name}",
        )

    def _on_mpris_get_property(
        self,
        _conn: Gio.DBusConnection,
        _sender: str,
        _object_path: str,
        interface_name: str,
        property_name: str,
    ) -> GLib.Variant | None:
        if interface_name == MPRIS_ROOT_INTERFACE:
            if property_name in ("CanQuit", "CanRaise", "HasTrackList"):
                return GLib.Variant("b", False)
            if property_name == "Identity":
                return GLib.Variant("s", "Rusti Mock Player")
            if property_name in ("SupportedUriSchemes", "SupportedMimeTypes"):
                return GLib.Variant("as", [])
            return None

        if interface_name == MPRIS_PLAYER_INTERFACE:
            if property_name == "PlaybackStatus":
                return GLib.Variant("s", self.playback_status)
            if property_name == "Metadata":
                return self._current_metadata_variant()
            if property_name in (
                "CanControl",
                "CanPlay",
                "CanPause",
                "CanGoNext",
                "CanGoPrevious",
            ):
                return GLib.Variant("b", True)
            if property_name == "CanSeek":
                return GLib.Variant("b", False)
        return None


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Mock SNI tray + DBusMenu + MPRIS2 client on private session D-Bus."
    )
    parser.add_argument(
        "--ready-file",
        default="",
        help="Optional path to write once D-Bus objects are exported and SNI is registered.",
    )
    parser.add_argument(
        "--watcher-timeout",
        type=float,
        default=10.0,
        help="Seconds to wait for org.kde.StatusNotifierWatcher registration.",
    )
    parser.add_argument("--cover", help="Art URI for the first mock track only")
    args = parser.parse_args()

    if not os.environ.get("DBUS_SESSION_BUS_ADDRESS"):
        print(
            "error: DBUS_SESSION_BUS_ADDRESS must be set (refusing to attach to default bus)",
            file=sys.stderr,
        )
        return 2

    conn = Gio.bus_get_sync(Gio.BusType.SESSION, None)
    service = MockTrayMprisService(conn)
    service.cover = args.cover
    service.export()
    service.acquire_mpris_name()
    service.register_tray_with_watcher(timeout_secs=args.watcher_timeout)

    loop = GLib.MainLoop()

    def handle_stop(*_args: object) -> bool:
        loop.quit()
        return GLib.SOURCE_REMOVE

    add_unix_signal = (
        GLibUnix.signal_add
        if GLibUnix is not None and hasattr(GLibUnix, "signal_add")
        else GLib.unix_signal_add
    )
    add_unix_signal(GLib.PRIORITY_DEFAULT, signal.SIGTERM, handle_stop)
    add_unix_signal(GLib.PRIORITY_DEFAULT, signal.SIGINT, handle_stop)

    if args.ready_file:
        with open(args.ready_file, "w", encoding="utf-8") as fh:
            fh.write(f"pid={os.getpid()}\n")

    print("READY", flush=True)
    loop.run()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

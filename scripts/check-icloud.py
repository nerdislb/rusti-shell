#!/usr/bin/python3 -I
"""Offline iCloud fixtures. No credentials, desktop or external requests."""
from datetime import datetime, UTC
from pathlib import Path
import runpy
import json
import tempfile
from unittest.mock import patch
import unittest

api = runpy.run_path(str(Path(__file__).with_name("rusti-icloud")))


def calendar(*rows):
    data = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\n"
    for i, row in enumerate(rows):
        data += f"BEGIN:VEVENT\r\nUID:{i}\r\n{row}\r\nEND:VEVENT\r\n"
    return data + "END:VCALENDAR\r\n"


def multi(props, status=200):
    return f'''<d:multistatus xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">
    <d:response><d:href>/u/cal/home/</d:href><d:propstat><d:prop>{props}</d:prop>
    <d:status>HTTP/1.1 {status} Test</d:status></d:propstat></d:response></d:multistatus>'''.encode()


class Calendar(unittest.TestCase):
    def test_partial_report_requires_explicit_choice_and_keeps_good_siblings(self):
        data = calendar("DTSTART:20260601T090000Z", "DTSTART:bad\r\nSUMMARY:Private",
                        "DTSTART:20260601T100000Z")
        xml = multi("<c:calendar-data>" + data + "</c:calendar-data>")
        client = api["Client"]("user", "fixture")
        client.exchange = lambda *a: (api["ROOT"], xml)
        items = [["A", api["ROOT"]]]
        with patch("signal.alarm"), patch("builtins.input", return_value="") as prompt:
            with self.assertRaisesRegex(SystemExit, "1 unreadable"):
                api["collect"](client, items, [1])
            prompt.assert_not_called()
            with self.assertRaises(SystemExit):
                api["collect"](client, items, [1], interactive=True)
            prompt.assert_called_once()
            self.assertNotIn("Private", str(prompt.call_args))
            prompt.return_value = "y"
            rows = api["collect"](client, items, [1], interactive=True)
            self.assertTrue(rows[0][0].startswith("⚠"))
            self.assertEqual([x[0] for x in rows[0][1]], [1780304400, 1780308000])

    def test_empty_required_field_only_invalidates_one_event(self):
        data = calendar("DTSTART:20260601T090000Z", "DTSTART:", "DTSTART:20260601T100000Z")
        rows = list(api["events"](data, tolerant=True))
        self.assertEqual([row is None for row in rows], [False, True, False])
        with self.assertRaises(ValueError):
            list(api["events"](calendar("DTSTART:20260601T090000Z\r\nURL:x\rSTATUS:CANCELLED")))

    def test_no_partial_on_truncated_payload_or_ambiguous_time(self):
        for data in (calendar("DTSTART:20260601T090000Z").split("END:VCALENDAR")[0],
                     calendar("DTSTART:20260601T090000Z\r\nDTSTART:20260601T100000Z"),
                     calendar("DTSTART:20260601T090000Z\r\nDTEND:20260601T093000Z\r\nDURATION:PT1H")):
            with self.assertRaises(ValueError):
                list(api["events"](data))

    def test_bad_optional_fields_do_not_discard_real_times_or_siblings(self):
        data = calendar("DTSTART:20260601T090000Z\r\nSUMMARY:Hello\r\n  world\r\nURL:\r\n"
                        "X-APPLE-STRUCTURED-LOCATION;VALUE=URI:\r\nDTSTAMP:invalid\r\n"
                        "BEGIN:VALARM\r\nTRIGGER:bad\r\nSUMMARY:Not a title\r\nEND:VALARM",
                        "DTSTART;VALUE=DATE:20260601\r\nSUMMARY:Away\r\nCLASS:")
        self.assertEqual(list(api["events"](data)), [[1780304400, 1780304400, "Hello world"],
                                                     ["2026-06-01", "2026-06-02", "Away"]])

    def test_do_not_drop_invalid_timing_or_cancellation_during_recovery(self):
        for field in ("DTEND:bad", "DTSTART:bad", "DURATION:bad", "STATUS:", "RRULE:bad"):
            with self.assertRaises(ValueError):
                list(api["events"](calendar("DTSTART:20260601T090000Z\r\nURL:\r\n" + field)))
        data = calendar("DTSTART:20260601T090000Z\r\nURL:\r\nSTATUS:CANCELLED")
        self.assertEqual(list(api["events"](data)), [])

    def test_parser_timeout_remains_distinct(self):
        client = api["Client"]("user", "fixture")
        xml = multi("<c:calendar-data>test</c:calendar-data>")
        client.exchange = lambda *a: (api["ROOT"], xml)
        def timeout(data, **_):
            raise TimeoutError

        with patch.dict(client.agenda.__globals__, events=timeout):
            with self.assertRaises(TimeoutError):
                client.agenda(api["ROOT"])

    def test_setup_can_deselect_a_failed_calendar_without_reentering_credentials(self):
        root = api["ROOT"]
        choices = [("A", root + "a/"), ("B", root + "b/")]
        client = api["Client"]
        account = "user" + chr(64) + "example.org"
        code = "-".join(["test"] * 4)
        with (patch("sys.stdin.isatty", return_value=True), patch("sys.stdout.isatty", return_value=True),
              patch("builtins.input", side_effect=[account, "all", "1"]), patch("builtins.print") as output,
              patch("getpass.getpass", return_value=code) as prompt, patch("signal.alarm"),
              patch.object(client, "calendars", return_value=choices), patch("subprocess.run") as tool,
              patch.object(client, "agenda", side_effect=[[], ValueError("private"), []])):
            tool.return_value.stdout = json.dumps([account, code, choices[:1]]).encode()
            self.assertEqual(api["setup"](), [["A", []]])
            prompt.assert_called_once()
            self.assertEqual(tool.call_count, 2)
            self.assertNotIn("private", str(output.call_args_list))
            self.assertIn("Calendar 2:", str(output.call_args_list))

    def test_select_and_reselect(self):
        root = api["ROOT"]
        choices = [("A", root + "a/"), ("B", root + "b/"), ("C", root + "c/")]
        client = api["Client"]
        stored = [json.dumps(["fixture", "test", choices[1][1]]).encode()]

        def tool(argv, **kwargs):
            if argv[1] == "store":
                stored.append(kwargs["input"])
            return type("Reply", (), {"stdout": stored[-1]})

        with (patch("sys.stdin.isatty", return_value=True), patch("sys.stdout.isatty", return_value=True),
              patch("builtins.input", side_effect=["1, 3, 1", "all", "2"]), patch("builtins.print"),
              patch("getpass.getpass", side_effect=AssertionError), patch("signal.alarm"),
              patch.object(client, "calendars", return_value=choices), patch("subprocess.run", side_effect=tool),
              patch.object(client, "agenda", side_effect=lambda url: [[1, 2, url[-2]]])):
            both = [["A", [[1, 2, "a"]]], ["C", [[1, 2, "c"]]]]
            self.assertEqual(api["select"](), both)
            self.assertEqual(api["sync"](), both)
            self.assertEqual(len(api["select"]()), 3)
            self.assertEqual(api["select"](), [["B", [[1, 2, "b"]]]])
            self.assertEqual(api["sync"](), [["B", [[1, 2, "b"]]]])

    def test_failed_calendar_is_identified_without_replacing_the_snapshot(self):
        link = api["ROOT"] + "b/"
        data = json.dumps(["fixture", "test", [["A", api["ROOT"]], ["B", link]]]).encode()
        with (patch("subprocess.run") as tool, patch("signal.alarm"), tempfile.TemporaryDirectory() as tmp,
              patch.object(api["Client"], "agenda", side_effect=[[], TimeoutError("private")])):
            tool.return_value.stdout = data
            folder = Path(tmp) / "icloud"
            api["refresh"](folder, lambda: [])
            path = folder / "agenda.json"
            old = path.read_bytes()
            with self.assertRaisesRegex(SystemExit, r"^Calendar 2: REPORT timeout$"):
                api["refresh"](folder, api["sync"])
            self.assertEqual(path.read_bytes(), old)
            self.assertEqual(tool.call_count, 1)

    def test_calendar_response_errors_are_actionable_and_redacted(self):
        client = api["Client"]("user", "fixture")
        with patch("http.client.HTTPSConnection") as connect:
            reply = connect.return_value.getresponse.return_value
            reply.status = 403
            with self.assertRaisesRegex(SystemExit, r"^REPORT: HTTP 403$"):
                client.agenda(api["ROOT"] + "private/")
            reply.status = 207
            reply.read.return_value = multi("<c:calendar-data>private</c:calendar-data>")
            with self.assertRaisesRegex(SystemExit, r"^REPORT: invalid event data$"):
                client.agenda(api["ROOT"])

    def test_iana_zone_with_leading_separator(self):
        data = calendar("DTSTART;TZID=/Europe/Vienna:20260601T100000")
        self.assertEqual(list(api["events"](data)), [[1780300800, 1780300800, "Busy"]])

    def test_interactive_link_and_refresh_only_use_keyring_stdin_for_secrets(self):
        account = "user" + chr(64) + "example.org"
        code = "-".join(["test"] * 4)
        link = api["ROOT"] + "calendar/"
        encoded = json.dumps([account, code, [["B", link]]]).encode()
        client = api["Client"]
        with (patch("sys.stdin.isatty", return_value=True), patch("sys.stdout.isatty", return_value=True),
              patch("builtins.input", side_effect=[account, "2"]), patch("builtins.print"),
              patch("getpass.getpass", return_value=code), patch("signal.alarm") as alarm,
              patch.object(client, "calendars", return_value=[("A", api["ROOT"]), ("B", link)]),
              patch.object(client, "agenda", return_value=[]) as fetch,
              patch("subprocess.run") as tool, tempfile.TemporaryDirectory() as tmp):
            tool.return_value.stdout = encoded
            for name in ("setup", "sync"):
                api["refresh"](Path(tmp) / "icloud", api[name])
                fetch.assert_called_with(link)
                alarm.assert_called_with(0)
            self.assertEqual(fetch.call_count, 2)
            self.assertEqual([c.args[0][1] for c in tool.call_args_list], ["store", "lookup", "lookup"])
            self.assertEqual(tool.call_args_list[0].kwargs["input"], encoded)
            for call in tool.call_args_list:
                for field in (code, account, link):
                    self.assertNotIn(field, str(call.args))

    def test_sync_writes_private_minimal_snapshot_and_keeps_good_data(self):
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp) / "icloud"
            data = [[1780300800, 1780304400, "Lunch"]]
            api["refresh"](folder, lambda: data)
            path = folder / "agenda.json"
            self.assertTrue(path.is_file())
            raw = path.read_bytes()
            self.assertEqual(json.loads(raw)[1], data)
            self.assertEqual(path.stat().st_mode & 0o777, 0o600)
            with self.assertRaises(ValueError):
                api["refresh"](folder, lambda: api["trusted"]("http://invalid"))
            self.assertEqual(path.read_bytes(), raw)
            alias = Path(tmp) / "other"
            alias.symlink_to(folder)
            with self.assertRaises(OSError):
                api["refresh"](alias, lambda: [])

    def test_bad_redirect_is_rejected_before_credentials_can_follow(self):
        client = api["Client"]("user", "fixture")
        with patch("http.client.HTTPSConnection") as connect:
            reply = connect.return_value.getresponse.return_value
            reply.status = 307
            reply.getheader.return_value = "https://invalid.example/"
            with self.assertRaises(ValueError):
                client.calendars()
            self.assertEqual(connect.call_count, 1)
            self.assertEqual(connect.call_args.args[0], "caldav.icloud.com")

    def test_all_day_without_explicit_end_is_one_day(self):
        data = calendar("DTSTART;VALUE=DATE:20261231")
        self.assertEqual(list(api["events"](data)), [["2026-12-31", "2027-01-01", "Busy"]])

    def test_explicit_https_port(self):
        url = "https://p11-caldav.icloud.com:443/u/cal/"
        self.assertEqual(api["trusted"](url), url)
        for suffix in (":", ":443:443", ":0443", ":443.invalid", ":443@invalid"):
            with self.assertRaises(ValueError):
                api["trusted"]("https://caldav.icloud.com" + suffix + "/")

    def test_timezone_and_unexpanded_series(self):
        data = calendar("DTSTART;TZID=Europe/Vienna:20260601T100000")
        self.assertEqual(list(api["events"](data)), [[1780300800, 1780300800, "Busy"]])
        with self.assertRaises(ValueError):
            list(api["events"](calendar("DTSTART:20260601T090000Z\r\nRRULE:FREQ=DAILY")))

    def test_read_only_discovery_and_report(self):
        client = api["Client"]("user", "fixture")
        fields = ['<d:current-user-principal><d:href>/u/</d:href></d:current-user-principal>',
                  '<c:calendar-home-set><d:href>https://p11-caldav.icloud.com/u/cal/</d:href></c:calendar-home-set>',
                  '<d:resourcetype><c:calendar/></d:resourcetype><d:displayname>Home</d:displayname>',
                  '<c:calendar-data>' + calendar('DTSTART:20260601T090000Z') + '</c:calendar-data>']
        requests = []

        def reply(url, method, depth, body):
            requests.append((url, method, depth, body))
            return url, multi(fields.pop(0))
        client.exchange = reply
        url = "https://p11-caldav.icloud.com/u/cal/home/"
        self.assertEqual(client.calendars(), [("Home", url)])
        self.assertEqual(client.agenda(url), [[1780304400, 1780304400, "Busy"]])
        self.assertEqual([r[1] for r in requests], ["PROPFIND"] * 3 + ["REPORT"])
        self.assertIn("c:expand", requests[-1][3])
        self.assertIn("c:time-range", requests[-1][3])
        client.exchange = lambda *a: (url, multi("", 403))
        with self.assertRaises(ValueError):
            client.agenda(url)

    def test_only_apple_caldav_https(self):
        for url in ("http://caldav.icloud.com/", "https://p2-caldav.icloud.com.example.net/",
                    "https://caldav.icloud.com@invalid/", "//invalid/", "https://caldav.icloud.com:444/",
                    "https://example.com/", "https://caldav.icloud.com/\n"):
            with self.assertRaises(ValueError):
                api["trusted"](url)


    def test_expanded_events_and_exclusive_dates(self):
        data = calendar("DTSTART:20260601T080000Z\r\nDTEND:20260601T090000Z\r\n"
                        "SUMMARY:Coffee\\, tea\r\n  time\r\nDESCRIPTION:Private",
                        "DTSTART;VALUE=DATE:20260601\r\nDTEND;VALUE=DATE:20260603\r\nSUMMARY:Away",
                        "DTSTART:20260601T103000Z\r\nSTATUS:CANCELLED")
        at = int(datetime(2026, 6, 1, 8, tzinfo=UTC).timestamp())
        self.assertEqual(list(api["events"](data)), [[at, at + 3600, "Coffee, tea time"],
                                                      ["2026-06-01", "2026-06-03", "Away"]])


if __name__ == "__main__":
    unittest.main()

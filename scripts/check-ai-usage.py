#!/usr/bin/python3 -I
"""Offline checks for the AI usage stream. Only the private CLI is on PATH."""

import io
import json
import os
from pathlib import Path
import runpy
import signal
import subprocess
import tempfile
import time
import unittest
from contextlib import redirect_stdout, redirect_stderr
from unittest.mock import patch

SCRIPT = Path(__file__).with_name("rusti-ai-usage")


def metric(percent, seconds=18000, **fields):
    return dict(percent=percent, window_secs=seconds, **fields)


def entry(provider, *metrics, **fields):
    return {"id": provider, "status": "ready", "metrics": metrics, **fields}


class UsageTest(unittest.TestCase):
    def setUp(self):
        tmp = self.enterContext(tempfile.TemporaryDirectory())
        self.cli = Path(tmp) / "ai-usagebar"
        self.addCleanup(time.tzset)
        self.addCleanup(signal.signal, signal.SIGALRM, signal.getsignal(signal.SIGALRM))
        self.enterContext(patch.dict(os.environ, PATH=tmp, HOME=tmp, TZ="UTC"))
        time.tzset()

    def stream(self, *entries, **fields):
        report = json.dumps(dict(entries=entries, **fields))
        return self.run_cli(f"print({report!r})")

    def run_cli(self, code, argv=()):
        self.cli.write_text(
            "#!/usr/bin/python3 -I\nimport sys\n"
            "assert sys.argv[1:] == ['usage', '--json']\n"
            "print('PRIVATE', file=sys.stderr)\n"
            f"{code}\n"
        )
        self.cli.chmod(0o700)
        self.assertTrue(os.access(SCRIPT, os.X_OK), "AI usage producer not executable")
        out, err = io.StringIO(), io.StringIO()
        with (
            redirect_stdout(out),
            redirect_stderr(err),
            patch("sys.argv", [str(SCRIPT), *argv]),
            patch("time.sleep", side_effect=StopIteration) as sleep,
        ):
            with self.assertRaises(StopIteration):
                runpy.run_path(str(SCRIPT), run_name="__main__")
        sleep.assert_called_once_with(300)
        self.assertEqual(err.getvalue(), "")
        self.assertNotIn("PRIVATE", out.getvalue())
        self.assertEqual(len(out.getvalue().splitlines()), 1)
        self.assertLessEqual(len(out.getvalue().encode()), 8192)
        data = json.loads(out.getvalue())
        self.assertLessEqual(len(data["text"]), 3)
        self.assertLessEqual(len(data["tooltip"].encode()), 1024)
        return data

    def test_reset_instant_is_opt_in_for_older_shells(self):
        sample = entry("anthropic", metric(53, reset_at="2027-01-01T01:00:00+01:00"), metric(4))
        with patch.dict(os.environ, RUSTI_WIDGET_RESET_AT="0"):
            self.assertNotIn("reset_at", self.stream(sample)["panel"]["sections"][0]["meters"][0])
        with patch.dict(os.environ, RUSTI_WIDGET_RESET_AT="1"):
            timed, unknown = self.stream(sample)["panel"]["sections"][0]["meters"]
            self.assertEqual(timed["reset_at"], 1798761600)
            self.assertNotIn("reset_at", unknown)

    def test_auto_priority_and_all_providers(self):
        data = self.stream(
            entry("openai", metric(67, severity="mid", reset_at="2030-01-03T11:35:00Z"), metric(98, 604800)),
            entry("anthropic", metric(30, severity="high"), metric(81, 604800)),
            entry("antigravity", metric(90, label="Gemini"), metric(100, model_pool=True)),
        )
        self.assertEqual((data["text"], data["percent"]), ("CL", 30))
        self.assertIn("Claude", data["tooltip"])
        self.assertIn("OpenAI", data["tooltip"])
        self.assertIn("Weekly: 98% used", data["tooltip"])
        self.assertIn("Antigravity", data["tooltip"])
        self.assertIn("Gemini 5h: 90% used", data["tooltip"])
        self.assertIn("reset unknown", data["tooltip"])

    def test_grok_usage_with_a_shared_window(self):
        data = self.stream(entry("grok", metric(33, 604800)))
        section = data["panel"]["sections"][0]
        self.assertEqual(section["title"], "Grok")
        self.assertEqual(section["meters"][0]["percent"], 33)

    def with_plan(self, data, report):
        grok = self.cli.with_name("grok")
        grok.write_text(
            "#!/usr/bin/python3 -I\nimport sys\n"
            "assert sys.argv[1:] == ['usage', '--json']\n"
            f"print({json.dumps(data)!r})\n"
        )
        grok.chmod(0o700)
        return self.run_cli(f"print({json.dumps(report)!r})", ("--grok-cli", str(grok)))

    def test_direct_grok_plan_is_weekly_and_independent(self):
        data = self.with_plan(
            dict(status="ok", period="weekly", usedPercent=13.7, resetsAt="2030-01-03T11:35:00Z",
                 payAsYouGo={"mode": "PRIVATE"}, plan="PRIVATE", partialFailure=None),
            dict(stale=True, entries=[entry("openai", metric(45)), entry("supergrok", metric(3))]),
        )
        grok, other = data["panel"]["sections"]
        self.assertEqual((grok["title"], grok["state"], other["state"]), ("Grok", "ready", "stale"))
        self.assertEqual(grok["meters"][0]["percent"], 14)
        self.assertEqual(grok["meters"][0]["label"], "Weekly")
        self.assertIn("11:35", grok["meters"][0]["detail"])

    def test_unavailable_cli_preserves_other_rings(self):
        report = dict(entries=[entry("openai", metric(45))])
        data = self.run_cli(f"print({json.dumps(report)!r})", ("--grok-cli", "/no/such/grok"))
        other, grok = data["panel"]["sections"]
        self.assertEqual((other["state"], grok["state"], grok["meters"]), ("ready", "unavailable", []))

    def test_direct_plan_can_stand_alone_and_rejects_bad_readings(self):
        for value, expected in ((0, 0), (0.1, 1), (99.9, 99), (100, 100)):
            data = self.with_plan(dict(status="ok", period="weekly", usedPercent=value), {})
            self.assertEqual(data["percent"], expected)
        plan = runpy.run_path(str(SCRIPT))["grok_plan"]
        for invalid in [True, -1, 102, "12", None, float("nan")]:
            self.assertEqual(plan(dict(status="ok", usedPercent=invalid))["status"], "unavailable")
        for extra in [dict(status="error"), dict(status="ok", partialFailure="PRIVATE")]:
            self.assertEqual(plan(dict(usedPercent=0, **extra))["status"], "unavailable")

    def test_full_week_overrides_session(self):
        data = self.stream(entry("openai", metric(2), metric(100, 604800)), entry("anthropic", metric(80)))
        self.assertEqual((data["text"], data["percent"]), ("OA", 100))

    def test_fresh_before_stale_and_private_failures(self):
        data = self.stream(
            entry("openai", metric(100), stale=True),
            entry("anthropic", metric(0)),
            entry("antigravity@PRIVATE", metric(99), status="error", error="PRIVATE"),
        )
        self.assertEqual((data["text"], data["percent"]), ("CL", 0))
        self.assertIn("OpenAI (stale)", data["tooltip"])
        self.assertIn("Antigravity: unavailable", data["tooltip"])
        self.assertNotIn("99%", data["tooltip"])

    def test_stale_report(self):
        data = self.stream(entry("openai", metric(12)), stale=True)
        self.assertEqual((data["text"], data["class"], data["percent"]), ("~OA", "stale", 12))
        self.assertIn("stale", data["tooltip"])

    def test_unavailable_not_zero(self):
        data = self.stream(entry("anthropic", status="error", error="PRIVATE"))
        self.assertNotIn("percent", data)
        self.assertEqual(data["class"], "unavailable")
        self.assertIn("unavailable", data["tooltip"])

    def test_bad_readings_do_not_hide_a_working_provider(self):
        data = self.stream(
            entry("anthropic", metric(True), metric(-1), metric(101), metric("PRIVATE")),
            entry("PRIVATE", metric(100)), None,
            entry("openai", None, metric(23, reset_at="PRIVATE", label="PRIVATE")),
        )
        self.assertEqual((data["text"], data["percent"]), ("OA", 23))
        self.assertIn("reset unknown", data["tooltip"])
        self.assertIn("unavailable", data["tooltip"])

    def test_many_metrics_fit_tooltip(self):
        data = self.stream(entry("openai", *[metric(n) for n in range(60)]))
        self.assertIn("...", data["tooltip"])

    def test_bad_cli_report_is_unavailable(self):
        valid = json.dumps({"entries": [entry("openai", metric(42))]})
        for code in ("print('PRIVATE')", "print('[]')", "print('{\"entries\":null}')",
                     f"print({valid!r}); sys.exit(1)", f"print(' ' * 300000 + {valid!r})"):
            with self.subTest(case=code[:10]):
                self.assertEqual(self.run_cli(code)["class"], "unavailable")

    def test_removing_stream_stops_active_cli(self):
        # Rusti kills the stream on reload. A CLI still running after that
        # should not be able to finish a new request in the background.
        ready = self.cli.with_name("ready")
        done = self.cli.with_name("done")
        self.cli.write_text(
            "#!/usr/bin/python3 -I\nimport time\nfrom pathlib import Path\n"
            "Path('ready').touch()\ntime.sleep(.4)\nPath('done').touch()\n"
        )
        self.cli.chmod(0o700)
        with subprocess.Popen([SCRIPT.resolve()], cwd=self.cli.parent, stdout=subprocess.DEVNULL) as stream:
            try:
                deadline = time.monotonic() + 3
                while not ready.exists() and time.monotonic() < deadline:
                    time.sleep(.01)
                self.assertTrue(ready.exists())
            finally:
                stream.kill()
        time.sleep(.5)
        self.assertFalse(done.exists(), "CLI outlived removed widget")

    def test_slow_cli_is_interrupted(self):
        valid = json.dumps({"entries": [entry("openai", metric(42))]})
        with patch("signal.alarm", side_effect=lambda n: signal.setitimer(signal.ITIMER_REAL, min(n, 0.1))):
            data = self.run_cli(f"import time; time.sleep(1); print({valid!r})")
        self.assertEqual(data["class"], "unavailable")

    def test_distinguish_repeated_windows_and_model_groups(self):
        data = self.stream(
            entry("anthropic", metric(2, 604800), metric(10, 604800, label="PRIVATE")),
            entry("antigravity", metric(20, label="Gemini"), metric(44, label="Third-party models"),
                  metric(92, 604800, label="Gemini")),
        )
        self.assertEqual((data["text"], data["percent"]), ("AG", 44))
        self.assertIn("Third-party 5h: 44% used", data["tooltip"])
        self.assertIn("Weekly (2): 10% used", data["tooltip"])

    def test_usage_and_local_reset_without_identity(self):
        reading = metric(42, reset_at="2030-01-03T11:35:00+02:00", label="PRIVATE")
        data = self.stream(
            entry(
                "openai@PRIVATE",
                reading,
                display_name="PRIVATE",
                account="PRIVATE@example.com",
                token="sk-PRIVATE-secret",
            )
        )
        self.assertEqual((data["text"], data["percent"]), ("OA", 42))
        self.assertIn("OpenAI", data["tooltip"])
        self.assertIn("5h: 42% used", data["tooltip"])
        self.assertIn("resets Jan 03 09:35", data["tooltip"])
        panel = data["panel"]
        self.assertEqual(panel["title"], "AI Usage")
        self.assertEqual(panel["state"], "ready")
        self.assertEqual(panel["warning"], "")
        self.assertEqual(len(panel["sections"]), 1)
        sec = panel["sections"][0]
        self.assertEqual(sec["title"], "OpenAI")
        self.assertEqual(sec["state"], "ready")
        self.assertEqual(sec["meters"][0]["label"], "5h")
        self.assertEqual(sec["meters"][0]["percent"], 42)
        self.assertEqual(sec["meters"][0]["detail"], "Resets Jan 03 09:35")
        self.assertNotIn("PRIVATE", json.dumps(data))

    def test_dashboard_panel_distinguishes_zero_stale_and_unavailable(self):
        data = self.stream(
            entry("anthropic", metric(0, reset_at="2030-01-03T11:35:00Z")),
            entry("openai", metric(45, 604800), stale=True),
            entry("antigravity@PRIVATE", metric(99), status="error", error="PRIVATE"),
        )
        panel = data["panel"]
        self.assertEqual(panel["state"], "ready")
        self.assertIn("stale", panel["subtitle"].lower())
        by_title = {sec["title"]: sec for sec in panel["sections"]}
        self.assertEqual(by_title["Claude (Anthropic)"]["state"], "ready")
        self.assertEqual(by_title["Claude (Anthropic)"]["meters"][0]["percent"], 0)
        self.assertEqual(by_title["OpenAI"]["state"], "stale")
        self.assertEqual(by_title["OpenAI"]["meters"][0]["state"], "stale")
        self.assertEqual(by_title["Antigravity"]["state"], "unavailable")
        self.assertEqual(by_title["Antigravity"]["meters"], [])
        self.assertNotIn("PRIVATE", json.dumps(data))

    def test_optional_warnings_and_disable_flag(self):
        report = json.dumps(
            dict(
                entries=[
                    entry("openai", metric(85, 604800, reset_at="2030-01-03T11:35:00Z")),
                    entry("anthropic", metric(10)),
                ]
            )
        )
        # Default thresholds (warn=80, critical=95) flag 85% as warning.
        data = self.run_cli(f"print({report!r})")
        self.assertEqual(data["panel"]["state"], "warning")
        self.assertIn("OpenAI", data["panel"]["warning"])
        self.assertIn("85%", data["panel"]["warning"])
        self.assertEqual(data["class"], "warning")

        # Explicit --no-warnings suppresses warning banners and keeps ready class.
        quiet = self.run_cli(f"print({report!r})", argv=("--no-warnings",))
        self.assertEqual(quiet["panel"]["state"], "ready")
        self.assertEqual(quiet["panel"]["warning"], "")
        self.assertEqual(quiet["class"], "ready")

        # Custom --critical 85 escalates 85% to critical.
        crit = self.run_cli(f"print({report!r})", argv=("--warn", "70", "--critical", "85"))
        self.assertEqual(crit["panel"]["state"], "critical")
        self.assertEqual(crit["class"], "critical")
        self.assertIn("85%", crit["panel"]["warning"])

        # Explicit --warn 90 honors numeric threshold even if upstream severity is "high".
        high_sev = json.dumps(
            dict(entries=[entry("openai", metric(70, 604800, severity="high"))])
        )
        raised = self.run_cli(f"print({high_sev!r})", argv=("--warn", "90", "--critical", "95"))
        self.assertEqual(raised["panel"]["state"], "ready")
        self.assertEqual(raised["panel"]["warning"], "")

        # --warn 0 disables only the warning tier while keeping critical intact.
        warn_off = self.run_cli(f"print({report!r})", argv=("--warn", "0", "--critical", "95"))
        self.assertEqual(warn_off["panel"]["state"], "ready")
        self.assertEqual(warn_off["panel"]["warning"], "")

        # --critical 0 disables only the critical tier while keeping warning active at 100%.
        full = json.dumps(dict(entries=[entry("openai", metric(100, 604800))]))
        crit_off = self.run_cli(f"print({full!r})", argv=("--warn", "80", "--critical", "0"))
        self.assertEqual(crit_off["panel"]["state"], "warning")
        self.assertEqual(crit_off["class"], "warning")

        # When warn > critical, critical still takes precedence.
        inverted = self.run_cli(f"print({report!r})", argv=("--warn", "95", "--critical", "80"))
        self.assertEqual(inverted["panel"]["state"], "critical")
        self.assertEqual(inverted["class"], "critical")

    def test_all_unavailable_panel_reports_missing_not_zero(self):
        data = self.stream(entry("anthropic", status="error", error="PRIVATE"))
        self.assertNotIn("percent", data)
        panel = data["panel"]
        self.assertEqual(panel["state"], "unavailable")
        self.assertEqual(panel["sections"][0]["title"], "Claude (Anthropic)")
        self.assertEqual(panel["sections"][0]["state"], "unavailable")
        self.assertEqual(panel["sections"][0]["meters"], [])
        self.assertNotIn("0%", json.dumps(panel))

    def test_many_metrics_and_entries_keep_panel_within_widget_limits(self):
        many_entries = [
            entry("openai", *[metric(n % 101) for n in range(12)]),
            entry("anthropic", *[metric(n % 101, 604800) for n in range(12)]),
            entry("antigravity", *[metric(n % 101, label="Gemini") for n in range(12)]),
            *[entry("openai", *[metric(n % 100) for n in range(12)]) for _ in range(7)],
            *[entry("openai", status="error", error="PRIVATE") for _ in range(10)],
        ]
        data = self.stream(*many_entries)
        encoded = json.dumps(data).encode()
        self.assertLessEqual(len(encoded), 8192)
        sections = data["panel"]["sections"]
        self.assertLessEqual(len(sections), 16)
        total_meters = sum(len(sec["meters"]) for sec in sections)
        self.assertLessEqual(total_meters, 64)
        for sec in sections:
            self.assertLessEqual(len(sec["meters"]), 8)
            if sec["state"] != "unavailable":
                expected = f"Showing {len(sec['meters'])} of 12"
                self.assertIn(expected, sec["summary"])


if __name__ == "__main__":
    unittest.main()

# AI usage in the vertical bar

Use Python 3.11+, `/usr/bin/setpriv` (util-linux) and an already configured
`ai-usagebar` on the daemon's `PATH`. Enabling this widget allows the CLI to
query the providers configured for your account.
In `config.toml`, insert `"widget:ai-usage"` after `"workspaces"` in the existing
`[bar]` start list. Add this table with the absolute path to the executable:

```toml
[widgets.ai-usage]
command = ["/absolute/path/to/rusti/scripts/rusti-ai-usage"]
stream = true
```

The top line identifies Claude (`CL`), OpenAI (`OA`) or Antigravity (`AG`).
The second line is the percentage **used**, not remaining. Like Noctalia's auto
mode, the widget follows the first shared window (per model for Antigravity),
except that a full quota takes precedence. Among fresh readings it prioritizes
full quotas, then severity and percentage used. Hover for a summary, or click
the meter in the bar (when no `on_click` command is configured) to open the AI
usage dashboard showing each provider, its time windows, percentage used and
local reset times. The `ai-usage` dashboard uses bundled logos beside Claude,
OpenAI and Antigravity. No images are downloaded. Repeated window labels are numbered.

`~` marks a stale reading from the CLI. `AI?` means no usable reading is
available. Both the bar and the dashboard distinguish stale readings,
unavailable providers (shown without a `0%` bar) and genuine `0%` usage.
Optional quota warnings trigger at `80%` (warning) and `95%` (critical) by
default; pass `--warn N`, `--critical N` (`0` disables a tier) or
`--no-warnings` in `command` to adjust or disable them:

```toml
[widgets.ai-usage]
command = ["/absolute/path/to/rusti/scripts/rusti-ai-usage", "--warn", "85", "--critical", "95"]
stream = true
```

The script runs only `ai-usagebar usage --json`, waits five minutes between
checks, and rejects reports over 256 KiB or slower than 30 seconds. It does not
display account identifiers, credentials or error messages, does not include
usage data in `rustictl status` or logs, and does not store reports on disk.

Run `scripts/check-ai-usage.py` to test with a private mock CLI, without a desktop
session or real accounts.

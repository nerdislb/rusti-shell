# AI usage in Rusti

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

## Optional Grok plan

If the signed-in Grok CLI supports `grok usage --json`, append
`"--grok-cli", "/absolute/path/to/grok"` to the widget command array.
The direct reading replaces Grok and SuperGrok entries from the aggregate
for this widget only. No management key is required. The helper uses only
the plan percentage, period and reset time. Grok and the aggregate can
each fail without hiding the other. Missing readings show as unavailable.

## Ember Slim

Without a custom `on_click` command, Ember Slim shows **remaining** capacity
directly on the dock. A full ring means the entire allowance is available.
When a provider reports both a short window and a weekly window, the inner
ring shows the week. A single window uses the outer ring. With multiple
readings in one category, the ring shows the lowest remaining percentage.
A dotted ring means there is no fresh reading.

Select the rings for a countdown to each known reset. Hover over the
countdown to see the local date and time. After a reset, the previous
reading expires until a fresh one arrives. No refill is assumed.
The dock shows up to four providers and a remaining percentage for the
lowest active warning. On small displays it can collapse to one ring,
prioritizing the low allowance. The thresholds below control these hints too.
Open the card to see all reported providers. Supplying a custom click
command keeps the standard widget in Desk. The helper uses providers
already enabled in `ai-usagebar` and never changes their settings.

## Vertical bar

The top line identifies Claude (`CL`), OpenAI (`OA`), Grok (`GR`),
SuperGrok (`SG`) or Antigravity (`AG`).
The second line is the percentage **used**. Like Noctalia's auto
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

By default the script runs `ai-usagebar usage --json` with a 30-second
timeout. The optional Grok command has its own 15-second timeout. The
script waits five minutes between checks and rejects reports over 256 KiB.
If the stream goes silent for 11 minutes, Rusti clears the last percentages
and warnings on the next clock tick or resume. An unchanged valid reading
also counts as an update.
It does not display account identifiers, credentials or error messages, does not include
usage data in `rustictl status` or logs, and does not store reports on disk.

Run `scripts/check-ai-usage.py` to test with a private mock CLI, without a desktop
session or real accounts.

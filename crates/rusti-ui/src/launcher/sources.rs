//! Additional launcher sources: safe arithmetic calculator, unit converter, built-in emoji
//! catalog, configured project shortcuts, explicit typed system actions, and an async search
//! coordinator with strict cancellation and late-result discarding.
//!
//! Never executes arbitrary user input as a shell command or external program.

use std::path::Path;

use gtk4::glib;
use rusti_core::config::ProjectShortcutConfig;
use rusti_core::control::LauncherMode;
use rusti_umbriel::UmbrielAction;
use tokio::task::AbortHandle;

use super::folders;
use super::model::{Item, Target};

const MAX_EXPR_BYTES: usize = 256;
const MAX_TOKENS: usize = 128;
const MAX_PARSE_DEPTH: usize = 32;

/// Fixed, statically enumerated system actions exposed in the launcher's `Actions` source.
///
/// Destructive actions (`Reboot`, `PowerOff`) stay gated behind the Control Center's two-click
/// confirmation guard and are intentionally excluded here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemAction {
    Lock,
    Suspend,
    Logout,
    ToggleFocus,
    ToggleDnd,
    ToggleCaffeine,
    ToggleLidAwake,
    ToggleControlCenter,
    ToggleOverview,
    Reload,
}

impl SystemAction {
    /// Returns the ordered list of all explicit system actions supported by the launcher.
    #[must_use]
    pub const fn all() -> &'static [Self] {
        &[
            Self::Lock,
            Self::Suspend,
            Self::Logout,
            Self::ToggleFocus,
            Self::ToggleDnd,
            Self::ToggleCaffeine,
            Self::ToggleLidAwake,
            Self::ToggleControlCenter,
            Self::ToggleOverview,
            Self::Reload,
        ]
    }

    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Lock => "Lock Screen",
            Self::Suspend => "Suspend System",
            Self::Logout => "Log Out Session",
            Self::ToggleFocus => "Toggle Focus",
            Self::ToggleDnd => "Toggle Do Not Disturb",
            Self::ToggleCaffeine => "Toggle Caffeine",
            Self::ToggleLidAwake => "Toggle Lid-Awake",
            Self::ToggleControlCenter => "Toggle Control Center",
            Self::ToggleOverview => "Workspace Overview",
            Self::Reload => "Reload Rusti Config",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::Lock => "Protect the current session",
            Self::Suspend => "Put the computer to sleep",
            Self::Logout => "Confirm to end the session",
            Self::ToggleFocus => "Hide banners and previews",
            Self::ToggleDnd => "Silence notification banners",
            Self::ToggleCaffeine => "Prevent idle sleep",
            Self::ToggleLidAwake => "Stay awake with lid closed",
            Self::ToggleControlCenter => "Open quick settings",
            Self::ToggleOverview => "View and move windows",
            Self::Reload => "Reload settings and styles",
        }
    }

    #[must_use]
    pub const fn keywords(self) -> &'static str {
        match self {
            Self::Lock => "lock screen swaylock security",
            Self::Suspend => "suspend sleep power",
            Self::Logout => "logout quit session exit",
            Self::ToggleFocus => "fokus fokusmodus focus concentration calendar privacy",
            Self::ToggleDnd => "notifications mute quiet dnd nicht stören",
            Self::ToggleCaffeine => "caffeine awake idle inhibit wachhalten",
            Self::ToggleLidAwake => "lid awake laptop clamshell inhibit",
            Self::ToggleControlCenter => "control center settings quick toggles kontrollzentrum",
            Self::ToggleOverview => {
                "workspaces drag drop move windows arbeitsbereiche übersicht fenster verschieben"
            }
            Self::Reload => "reload config theme css refresh",
        }
    }

    #[must_use]
    pub const fn icon(self) -> &'static str {
        match self {
            Self::Lock => "system-lock-screen-symbolic",
            Self::Suspend => "weather-clear-night-symbolic",
            Self::Logout => "system-log-out-symbolic",
            Self::ToggleFocus => "view-reveal-symbolic",
            Self::ToggleDnd => "notifications-disabled-symbolic",
            Self::ToggleCaffeine => "preferences-desktop-screensaver-symbolic",
            Self::ToggleLidAwake => "computer-symbolic",
            Self::ToggleControlCenter => "emblem-system-symbolic",
            Self::ToggleOverview => "view-paged-symbolic",
            Self::Reload => "view-refresh-symbolic",
        }
    }
}

/// Builds launcher items for all explicit system actions.
#[must_use]
pub fn system_action_items() -> Vec<Item> {
    SystemAction::all()
        .iter()
        .copied()
        .map(|act| {
            let mut item = Item::new(act.label(), act.keywords(), act.icon(), Target::System(act));
            // Keep translated aliases searchable without showing them in the results.
            item.detail = act.description().to_owned();
            item
        })
        .collect()
}

/// Builds launcher items for configured, allowlisted project shortcuts (`[[launcher.projects]]`).
#[must_use]
pub fn project_items(projects: &[ProjectShortcutConfig]) -> Vec<Item> {
    projects
        .iter()
        .filter(|p| {
            !p.name.trim().is_empty()
                && !p.command.is_empty()
                && !p.command[0].trim().is_empty()
                && !p.command.iter().any(|a| a.chars().any(char::is_control))
        })
        .map(|p| {
            let detail = if p.path.as_os_str().is_empty() {
                p.command[0].clone()
            } else {
                p.path.to_string_lossy().into_owned()
            };
            let mut item = Item::new(
                p.name.trim(),
                &detail,
                "folder-symbolic",
                Target::Project {
                    path: p.path.clone(),
                    command: p.command.clone(),
                    workspace: p.workspace.clone(),
                    apps: p.apps.clone(),
                },
            );
            if !p.workspace.is_empty() {
                item.secondary.push(' ');
                item.secondary.push_str(&super::model::fold(&p.workspace));
            }
            item
        })
        .collect()
}

/// Builds a shell-quoted [`UmbrielAction::Spawn`] for a configured project shortcut without
/// expanding user input or shell syntax.
///
/// When `path` is non-empty, verifies it is an existing symlink-free directory via
/// [`folders::safe_directory`] and changes working directory via `env -C <quoted_path> --`.
pub fn project_spawn_action(
    path: &Path,
    command: &[String],
) -> std::result::Result<UmbrielAction, &'static str> {
    if command.is_empty() || command.len() > 16 {
        return Err("Invalid project shortcut command");
    }
    let Some((program, args)) = command.split_first() else {
        return Err("Project shortcut command is empty");
    };
    if program.trim().is_empty()
        || program == "-"
        || program.contains('=')
        || command
            .iter()
            .any(|arg| arg.len() > 4096 || arg.chars().any(char::is_control))
    {
        return Err("Invalid project shortcut command");
    }

    let mut quoted_parts = Vec::with_capacity(command.len() + 3);
    if !path.as_os_str().is_empty() {
        let valid_path = path
            .to_str()
            .is_some_and(|s| s.len() <= 4096 && !s.chars().any(char::is_control));
        if !valid_path || !folders::safe_directory(path) {
            return Err("Project folder is unavailable or contains symlinks");
        }
        let quoted_dir = glib::shell_quote(path)
            .to_str()
            .ok_or("Invalid project folder path")?
            .to_owned();
        quoted_parts.push("env".to_owned());
        quoted_parts.push("-C".to_owned());
        quoted_parts.push(quoted_dir);
        quoted_parts.push("--".to_owned());
    }

    let quoted_prog = glib::shell_quote(program)
        .to_str()
        .ok_or("Invalid project command")?
        .to_owned();
    quoted_parts.push(quoted_prog);
    for arg in args {
        let quoted = glib::shell_quote(arg)
            .to_str()
            .ok_or("Invalid project argument")?
            .to_owned();
        quoted_parts.push(quoted);
    }

    Ok(UmbrielAction::Spawn {
        command: quoted_parts.join(" "),
    })
}

/// Evaluates `query` for the `Calc` source (unit conversions first, then pure arithmetic).
///
/// Always returns `Target::CopyText` items (never executes commands). Returns an empty vector
/// for blank or non-computable input.
#[must_use]
pub fn calc_items(query: &str) -> Vec<Item> {
    if query.len() > MAX_EXPR_BYTES || query.chars().any(char::is_control) {
        return Vec::new();
    }
    let trimmed = query
        .trim()
        .strip_prefix('/')
        .unwrap_or(query.trim())
        .trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    let mut items = Vec::new();
    if let Some(conv) = evaluate_unit_conversion(trimmed) {
        items.push(Item::new(
            &conv.formatted,
            &conv.summary,
            "accessories-calculator-symbolic",
            Target::CopyText(conv.copy_value),
        ));
    } else if let Some(value) = evaluate_expression(trimmed) {
        let formatted = format_number(value);
        let summary = format!("{trimmed} = {formatted}");
        let copy = formatted.clone();
        items.push(Item::new(
            &formatted,
            &summary,
            "accessories-calculator-symbolic",
            Target::CopyText(copy),
        ));
    }
    items
}

/// Formatted unit conversion result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversionResult {
    /// Display result with destination unit (e.g. `"6.213712 mi"`).
    pub formatted: String,
    /// Value copied to clipboard on activation (e.g. `"6.213712 mi"`).
    pub copy_value: String,
    /// Full equation summary (e.g. `"10 km = 6.213712 mi"`).
    pub summary: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnitCategory {
    Length,
    Mass,
    Temperature,
    Data,
    Time,
    Volume,
    Speed,
}

#[derive(Debug, Clone, Copy)]
struct UnitSpec {
    canonical: &'static str,
    category: UnitCategory,
    /// Factor to convert 1 unit -> base unit (unused for Temperature).
    to_base: f64,
}

fn lookup_unit(raw: &str) -> Option<UnitSpec> {
    let key = raw.trim().to_ascii_lowercase();
    let spec = match key.as_str() {
        // Length (base: meter)
        "mm" | "millimeter" | "millimeters" | "millimetre" | "millimetres" => UnitSpec {
            canonical: "mm",
            category: UnitCategory::Length,
            to_base: 0.001,
        },
        "cm" | "centimeter" | "centimeters" | "centimetre" | "centimetres" => UnitSpec {
            canonical: "cm",
            category: UnitCategory::Length,
            to_base: 0.01,
        },
        "m" | "meter" | "meters" | "metre" | "metres" => UnitSpec {
            canonical: "m",
            category: UnitCategory::Length,
            to_base: 1.0,
        },
        "km" | "kilometer" | "kilometers" | "kilometre" | "kilometres" => UnitSpec {
            canonical: "km",
            category: UnitCategory::Length,
            to_base: 1000.0,
        },
        "in" | "inch" | "inches" => UnitSpec {
            canonical: "in",
            category: UnitCategory::Length,
            to_base: 0.0254,
        },
        "ft" | "foot" | "feet" => UnitSpec {
            canonical: "ft",
            category: UnitCategory::Length,
            to_base: 0.3048,
        },
        "yd" | "yard" | "yards" => UnitSpec {
            canonical: "yd",
            category: UnitCategory::Length,
            to_base: 0.9144,
        },
        "mi" | "mile" | "miles" => UnitSpec {
            canonical: "mi",
            category: UnitCategory::Length,
            to_base: 1609.344,
        },
        // Mass (base: gram)
        "mg" | "milligram" | "milligrams" => UnitSpec {
            canonical: "mg",
            category: UnitCategory::Mass,
            to_base: 0.001,
        },
        "g" | "gram" | "grams" => UnitSpec {
            canonical: "g",
            category: UnitCategory::Mass,
            to_base: 1.0,
        },
        "kg" | "kilogram" | "kilograms" => UnitSpec {
            canonical: "kg",
            category: UnitCategory::Mass,
            to_base: 1000.0,
        },
        "oz" | "ounce" | "ounces" => UnitSpec {
            canonical: "oz",
            category: UnitCategory::Mass,
            to_base: 28.349_523_125,
        },
        "lb" | "lbs" | "pound" | "pounds" => UnitSpec {
            canonical: "lb",
            category: UnitCategory::Mass,
            to_base: 453.592_37,
        },
        // Temperature (custom conversion)
        "c" | "°c" | "celsius" => UnitSpec {
            canonical: "°C",
            category: UnitCategory::Temperature,
            to_base: 1.0,
        },
        "f" | "°f" | "fahrenheit" => UnitSpec {
            canonical: "°F",
            category: UnitCategory::Temperature,
            to_base: 1.0,
        },
        "k" | "kelvin" => UnitSpec {
            canonical: "K",
            category: UnitCategory::Temperature,
            to_base: 1.0,
        },
        // Data size (base: byte)
        "b" | "byte" | "bytes" => UnitSpec {
            canonical: "B",
            category: UnitCategory::Data,
            to_base: 1.0,
        },
        "kb" => UnitSpec {
            canonical: "KB",
            category: UnitCategory::Data,
            to_base: 1_000.0,
        },
        "mb" => UnitSpec {
            canonical: "MB",
            category: UnitCategory::Data,
            to_base: 1_000_000.0,
        },
        "gb" => UnitSpec {
            canonical: "GB",
            category: UnitCategory::Data,
            to_base: 1_000_000_000.0,
        },
        "tb" => UnitSpec {
            canonical: "TB",
            category: UnitCategory::Data,
            to_base: 1_000_000_000_000.0,
        },
        "kib" => UnitSpec {
            canonical: "KiB",
            category: UnitCategory::Data,
            to_base: 1_024.0,
        },
        "mib" => UnitSpec {
            canonical: "MiB",
            category: UnitCategory::Data,
            to_base: 1_048_576.0,
        },
        "gib" => UnitSpec {
            canonical: "GiB",
            category: UnitCategory::Data,
            to_base: 1_073_741_824.0,
        },
        "tib" => UnitSpec {
            canonical: "TiB",
            category: UnitCategory::Data,
            to_base: 1_099_511_627_776.0,
        },
        // Time (base: second)
        "ms" | "millisecond" | "milliseconds" => UnitSpec {
            canonical: "ms",
            category: UnitCategory::Time,
            to_base: 0.001,
        },
        "s" | "sec" | "secs" | "second" | "seconds" => UnitSpec {
            canonical: "s",
            category: UnitCategory::Time,
            to_base: 1.0,
        },
        "min" | "mins" | "minute" | "minutes" => UnitSpec {
            canonical: "min",
            category: UnitCategory::Time,
            to_base: 60.0,
        },
        "h" | "hr" | "hrs" | "hour" | "hours" => UnitSpec {
            canonical: "h",
            category: UnitCategory::Time,
            to_base: 3600.0,
        },
        "d" | "day" | "days" => UnitSpec {
            canonical: "d",
            category: UnitCategory::Time,
            to_base: 86_400.0,
        },
        // Volume (base: liter)
        "ml" | "milliliter" | "milliliters" | "millilitre" | "millilitres" => UnitSpec {
            canonical: "mL",
            category: UnitCategory::Volume,
            to_base: 0.001,
        },
        "l" | "liter" | "liters" | "litre" | "litres" => UnitSpec {
            canonical: "L",
            category: UnitCategory::Volume,
            to_base: 1.0,
        },
        "floz" => UnitSpec {
            canonical: "fl oz",
            category: UnitCategory::Volume,
            to_base: 0.029_573_529_562_5,
        },
        "cup" | "cups" => UnitSpec {
            canonical: "cup",
            category: UnitCategory::Volume,
            to_base: 0.236_588_236_5,
        },
        "pt" | "pint" | "pints" => UnitSpec {
            canonical: "pt",
            category: UnitCategory::Volume,
            to_base: 0.473_176_473,
        },
        "gal" | "gallon" | "gallons" => UnitSpec {
            canonical: "gal",
            category: UnitCategory::Volume,
            to_base: 3.785_411_784,
        },
        // Speed (base: m/s)
        "m/s" | "mps" => UnitSpec {
            canonical: "m/s",
            category: UnitCategory::Speed,
            to_base: 1.0,
        },
        "km/h" | "kph" | "kmh" => UnitSpec {
            canonical: "km/h",
            category: UnitCategory::Speed,
            to_base: 1.0 / 3.6,
        },
        "mph" => UnitSpec {
            canonical: "mph",
            category: UnitCategory::Speed,
            to_base: 0.447_04,
        },
        "kn" | "kt" | "knot" | "knots" => UnitSpec {
            canonical: "kn",
            category: UnitCategory::Speed,
            to_base: 1852.0 / 3600.0,
        },
        _ => return None,
    };
    Some(spec)
}

/// Evaluates a unit conversion query such as `"10 km to mi"`, `"72 f in c"`, or `"512MiB -> GiB"`.
#[must_use]
pub fn evaluate_unit_conversion(query: &str) -> Option<ConversionResult> {
    let trimmed = query.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_EXPR_BYTES {
        return None;
    }

    let raw_tokens: Vec<&str> = trimmed.split_whitespace().collect();
    let mut tokens: Vec<&str> = Vec::with_capacity(raw_tokens.len());
    let mut tok_idx = 0usize;
    while tok_idx < raw_tokens.len() {
        if tok_idx + 1 < raw_tokens.len()
            && raw_tokens[tok_idx].eq_ignore_ascii_case("fl")
            && raw_tokens[tok_idx + 1].eq_ignore_ascii_case("oz")
        {
            tokens.push("floz");
            tok_idx += 2;
        } else {
            tokens.push(raw_tokens[tok_idx]);
            tok_idx += 1;
        }
    }
    let (value_str, from_unit_str, to_unit_str) = match tokens.as_slice() {
        // e.g. "10 km to mi" / "72 f in c" / "512 MiB -> GiB" / "8 fl oz to cup"
        [val, from, sep, to]
            if sep.eq_ignore_ascii_case("to") || sep.eq_ignore_ascii_case("in") || *sep == "->" =>
        {
            (*val, *from, *to)
        }
        // e.g. "10km to mi" / "-40c in f" / "1.5e3km to m"
        [val_and_from, sep, to]
            if sep.eq_ignore_ascii_case("to") || sep.eq_ignore_ascii_case("in") || *sep == "->" =>
        {
            let (val, from) = split_number_and_unit(val_and_from)?;
            (val, from, *to)
        }
        _ => return None,
    };

    let value: f64 = value_str.parse().ok()?;
    if !value.is_finite() {
        return None;
    }

    let from = lookup_unit(from_unit_str)?;
    let to = lookup_unit(to_unit_str)?;
    if from.category != to.category {
        return None;
    }

    let converted = if from.category == UnitCategory::Temperature {
        let celsius = match from.canonical {
            "°C" => value,
            "°F" => (value - 32.0) * (5.0 / 9.0),
            "K" => value - 273.15,
            _ => return None,
        };
        match to.canonical {
            "°C" => celsius,
            "°F" => celsius * (9.0 / 5.0) + 32.0,
            "K" => celsius + 273.15,
            _ => return None,
        }
    } else {
        (value * from.to_base) / to.to_base
    };

    if !converted.is_finite() {
        return None;
    }

    let in_fmt = format_number(value);
    let out_fmt = format_number(converted);
    let formatted = format!("{out_fmt} {}", to.canonical);
    let summary = format!("{in_fmt} {} = {formatted}", from.canonical);
    Some(ConversionResult {
        copy_value: formatted.clone(),
        formatted,
        summary,
    })
}

fn split_number_and_unit(token: &str) -> Option<(&str, &str)> {
    let bytes = token.as_bytes();
    let mut idx = 0usize;
    if bytes.first().is_some_and(|&b| b == b'+' || b == b'-') {
        idx += 1;
    }
    let mut saw_digit = false;
    let mut saw_dot = false;
    while idx < bytes.len() {
        let b = bytes[idx];
        if b.is_ascii_digit() {
            saw_digit = true;
            idx += 1;
        } else if b == b'.' && !saw_dot {
            saw_dot = true;
            idx += 1;
        } else {
            break;
        }
    }
    if !saw_digit {
        return None;
    }
    // Optional scientific notation exponent before the unit suffix (e.g. `1.5e3km`).
    if idx < bytes.len() && (bytes[idx] == b'e' || bytes[idx] == b'E') {
        let exp_pos = idx;
        idx += 1;
        if idx < bytes.len() && (bytes[idx] == b'+' || bytes[idx] == b'-') {
            idx += 1;
        }
        let digits_start = idx;
        while idx < bytes.len() && bytes[idx].is_ascii_digit() {
            idx += 1;
        }
        if idx == digits_start {
            idx = exp_pos;
        }
    }
    if idx >= bytes.len() {
        return None;
    }
    let (num, unit) = token.split_at(idx);
    if unit.is_empty() {
        return None;
    }
    Some((num, unit))
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Number(f64),
    Ident(String),
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Caret,
    LParen,
    RParen,
}

fn tokenize(expr: &str) -> Option<Vec<Token>> {
    if expr.len() > MAX_EXPR_BYTES {
        return None;
    }
    let bytes = expr.as_bytes();
    let mut i = 0usize;
    let mut tokens = Vec::new();
    while i < bytes.len() {
        if tokens.len() >= MAX_TOKENS {
            return None;
        }
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b.is_ascii_digit() || b == b'.' {
            let start = i;
            let mut saw_dot = false;
            let mut saw_digit = false;
            while i < bytes.len() {
                if bytes[i].is_ascii_digit() {
                    saw_digit = true;
                    i += 1;
                } else if bytes[i] == b'.' && !saw_dot {
                    saw_dot = true;
                    i += 1;
                } else {
                    break;
                }
            }
            if !saw_digit {
                return None;
            }
            // Optional scientific notation exponent (e.g. 1e-3, 2.5E6).
            if i < bytes.len() && (bytes[i] == b'e' || bytes[i] == b'E') {
                let exp_pos = i;
                i += 1;
                if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
                    i += 1;
                }
                let digits_start = i;
                while i < bytes.len() && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                if i == digits_start {
                    // Roll back so e.g. `2e` doesn't accept malformed exponent.
                    i = exp_pos;
                }
            }
            let num: f64 = expr[start..i].parse().ok()?;
            if !num.is_finite() {
                return None;
            }
            tokens.push(Token::Number(num));
            continue;
        }
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            tokens.push(Token::Ident(expr[start..i].to_ascii_lowercase()));
            continue;
        }
        let tok = match b {
            b'+' => Token::Plus,
            b'-' => Token::Minus,
            b'*' => Token::Star,
            b'/' => Token::Slash,
            b'%' => Token::Percent,
            b'^' => Token::Caret,
            b'(' => Token::LParen,
            b')' => Token::RParen,
            _ => return None,
        };
        tokens.push(tok);
        i += 1;
    }
    if tokens.is_empty() {
        return None;
    }
    Some(tokens)
}

struct Parser<'a> {
    tokens: &'a [Token],
    pos: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&'a Token> {
        self.tokens.get(self.pos)
    }

    fn next(&mut self) -> Option<&'a Token> {
        let tok = self.tokens.get(self.pos)?;
        self.pos += 1;
        Some(tok)
    }

    fn enter(&mut self) -> Option<()> {
        if self.depth >= MAX_PARSE_DEPTH {
            return None;
        }
        self.depth += 1;
        Some(())
    }

    fn leave(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    fn parse_add_sub(&mut self) -> Option<f64> {
        let mut lhs = self.parse_mul_div()?;
        while let Some(tok) = self.peek() {
            match tok {
                Token::Plus => {
                    self.next();
                    let rhs = self.parse_mul_div()?;
                    lhs += rhs;
                }
                Token::Minus => {
                    self.next();
                    let rhs = self.parse_mul_div()?;
                    lhs -= rhs;
                }
                _ => break,
            }
            if !lhs.is_finite() {
                return None;
            }
        }
        Some(lhs)
    }

    fn parse_mul_div(&mut self) -> Option<f64> {
        let mut lhs = self.parse_unary()?;
        while let Some(tok) = self.peek() {
            match tok {
                Token::Star => {
                    self.next();
                    let rhs = self.parse_unary()?;
                    lhs *= rhs;
                }
                Token::Slash => {
                    self.next();
                    let rhs = self.parse_unary()?;
                    if rhs == 0.0 {
                        return None;
                    }
                    lhs /= rhs;
                }
                Token::Percent => {
                    self.next();
                    let rhs = self.parse_unary()?;
                    if rhs == 0.0 {
                        return None;
                    }
                    lhs %= rhs;
                }
                _ => break,
            }
            if !lhs.is_finite() {
                return None;
            }
        }
        Some(lhs)
    }

    fn parse_unary(&mut self) -> Option<f64> {
        let val = match self.peek() {
            Some(Token::Plus) => {
                self.next();
                self.enter()?;
                let v = self.parse_unary()?;
                self.leave();
                v
            }
            Some(Token::Minus) => {
                self.next();
                self.enter()?;
                let v = -self.parse_unary()?;
                self.leave();
                v
            }
            _ => self.parse_power()?,
        };
        val.is_finite().then_some(val)
    }

    fn parse_power(&mut self) -> Option<f64> {
        let base = self.parse_primary()?;
        let val = if matches!(self.peek(), Some(Token::Caret)) {
            self.next();
            self.enter()?;
            let exp = self.parse_unary()?;
            self.leave();
            base.powf(exp)
        } else {
            base
        };
        val.is_finite().then_some(val)
    }

    fn parse_primary(&mut self) -> Option<f64> {
        let result = match self.next()? {
            Token::Number(n) => Some(*n),
            Token::LParen => {
                self.enter()?;
                let inner = self.parse_add_sub()?;
                self.leave();
                if !matches!(self.next(), Some(Token::RParen)) {
                    None
                } else {
                    Some(inner)
                }
            }
            Token::Ident(name) => {
                if matches!(self.peek(), Some(Token::LParen)) {
                    self.next();
                    self.enter()?;
                    let arg = self.parse_add_sub()?;
                    self.leave();
                    if !matches!(self.next(), Some(Token::RParen)) {
                        None
                    } else {
                        let out = match name.as_str() {
                            "sqrt" => arg.sqrt(),
                            "abs" => arg.abs(),
                            "sin" => arg.sin(),
                            "cos" => arg.cos(),
                            "tan" => arg.tan(),
                            "ln" => arg.ln(),
                            "log10" | "log" => arg.log10(),
                            "floor" => arg.floor(),
                            "ceil" => arg.ceil(),
                            "round" => arg.round(),
                            _ => return None,
                        };
                        out.is_finite().then_some(out)
                    }
                } else {
                    match name.as_str() {
                        "pi" => Some(std::f64::consts::PI),
                        "e" => Some(std::f64::consts::E),
                        _ => None,
                    }
                }
            }
            _ => None,
        };
        result.filter(|v| v.is_finite())
    }
}

/// Evaluates a pure arithmetic expression safely with bounded recursion and no shell execution.
#[must_use]
pub fn evaluate_expression(expr: &str) -> Option<f64> {
    let tokens = tokenize(expr.trim())?;
    let mut parser = Parser {
        tokens: &tokens,
        pos: 0,
        depth: 0,
    };
    let val = parser.parse_add_sub()?;
    if parser.pos != tokens.len() || !val.is_finite() {
        return None;
    }
    Some(if val == 0.0 { 0.0 } else { val })
}

/// Formats finite numeric results cleanly without trailing floating-point artifacts.
#[must_use]
pub fn format_number(value: f64) -> String {
    let clean = if value == 0.0 { 0.0 } else { value };
    if clean.abs() >= 1e12 || (clean != 0.0 && clean.abs() < 1e-6) {
        return format!("{clean:.6e}");
    }
    let rounded = format!("{clean:.10}");
    let trimmed = rounded.trim_end_matches('0').trim_end_matches('.');
    if trimmed == "-0" || trimmed.is_empty() {
        "0".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Curated offline Unicode emoji catalog (`emoji`, `name`, `keywords`).
const EMOJI_CATALOG: &[(&str, &str, &str)] = &[
    ("😀", "Grinning Face", "smile happy grin joy"),
    ("😂", "Face with Tears of Joy", "laugh funny lol haha"),
    ("😊", "Smiling Face", "blush warm pleasant"),
    ("😉", "Winking Face", "wink playful"),
    ("😍", "Heart Eyes", "love adore crush"),
    ("🤔", "Thinking Face", "think hmm question ponder"),
    ("😎", "Cool Sunglasses", "cool shades awesome"),
    ("😅", "Sweat Smile", "nervous relief phew"),
    ("😭", "Loudly Crying Face", "sad cry tears"),
    ("😴", "Sleeping Face", "sleep tired zzz night"),
    ("🤯", "Exploding Head", "mindblown shocked wow"),
    ("🥳", "Partying Face", "party celebrate birthday"),
    ("👍", "Thumbs Up", "ok yes approve like +1"),
    ("👎", "Thumbs Down", "no disapprove -1"),
    ("👏", "Clapping Hands", "applause bravo congrats"),
    ("🙏", "Folded Hands", "thanks please pray"),
    ("👋", "Waving Hand", "hello hi bye wave"),
    ("🤝", "Handshake", "deal agree partner"),
    ("💪", "Flexed Biceps", "strong muscle power"),
    ("👀", "Eyes", "look watch see review"),
    ("❤️", "Red Heart", "love heart like"),
    ("🧡", "Orange Heart", "love heart orange"),
    ("💛", "Yellow Heart", "love heart yellow"),
    ("💚", "Green Heart", "love heart green"),
    ("💙", "Blue Heart", "love heart blue"),
    ("💜", "Purple Heart", "love heart purple"),
    ("🔥", "Fire", "hot flame lit streak"),
    ("✨", "Sparkles", "magic shiny new clean"),
    ("⭐", "Star", "favorite star bookmark"),
    ("⚡", "High Voltage", "lightning fast power energy"),
    ("💡", "Light Bulb", "idea tip bright"),
    ("🚀", "Rocket", "launch ship deploy fast"),
    ("🎉", "Party Popper", "celebrate tada launch"),
    ("💯", "Hundred Points", "100 perfect score"),
    ("✅", "Check Mark", "done pass yes ok complete"),
    ("❌", "Cross Mark", "fail error no wrong cancel"),
    ("⚠️", "Warning", "caution alert warn"),
    ("🛑", "Stop Sign", "halt block danger"),
    ("ℹ️", "Information", "info help details"),
    ("❓", "Question Mark", "question ask help"),
    ("❗", "Exclamation Mark", "important alert bang"),
    ("🔒", "Locked", "lock security private password"),
    ("🔓", "Unlocked", "unlock open access"),
    ("🔑", "Key", "key auth token secret"),
    ("🛡️", "Shield", "security protect safe"),
    ("🐛", "Bug", "bug issue debug fix"),
    ("🔧", "Wrench", "tool fix config settings"),
    ("🔨", "Hammer", "build tool construct"),
    ("⚙️", "Gear", "settings config system"),
    ("📦", "Package", "box crate release ship"),
    ("📁", "Folder", "directory files"),
    ("📄", "Page", "file document note"),
    ("📝", "Memo", "note write edit todo"),
    ("📌", "Pushpin", "pin bookmark stick"),
    ("🔍", "Magnifying Glass", "search find lookup"),
    ("📋", "Clipboard", "copy paste list"),
    ("🔗", "Link", "url chain reference"),
    ("💻", "Laptop", "computer code dev linux"),
    ("🖥️", "Desktop Computer", "monitor screen display"),
    ("⌨️", "Keyboard", "typing shortcut keys"),
    ("🖱️", "Computer Mouse", "click pointer"),
    ("🔋", "Battery", "power charge laptop"),
    ("🔌", "Electric Plug", "charge ac power"),
    ("📶", "Signal Bars", "wifi network reception"),
    ("🔊", "Speaker High", "audio volume sound"),
    ("🔇", "Muted Speaker", "mute silent audio"),
    ("🎧", "Headphone", "headset audio music"),
    ("🎵", "Musical Note", "music song audio media"),
    ("📷", "Camera", "photo screenshot picture"),
    ("🖼️", "Framed Picture", "wallpaper image art"),
    ("🎨", "Artist Palette", "theme color design paint"),
    ("🕒", "Clock", "time schedule alarm"),
    ("📅", "Calendar", "date event schedule"),
    ("☕", "Hot Beverage", "coffee tea caffeine break"),
    ("🍕", "Pizza", "food lunch dinner"),
    ("🍺", "Beer Mug", "drink cheers pub"),
    ("🦀", "Crab", "rust ferris crab"),
    ("🐧", "Penguin", "linux tux"),
    ("☀️", "Sun", "day light bright weather"),
    ("🌙", "Crescent Moon", "night dark sleep"),
    ("☁️", "Cloud", "weather cloud sync"),
    ("🌧️", "Cloud with Rain", "rain weather"),
    ("❄️", "Snowflake", "cold winter snow"),
    ("🌈", "Rainbow", "colors pride"),
    ("🌲", "Evergreen Tree", "nature forest pine"),
    ("🏔️", "Snow-Capped Mountain", "alps nature hike"),
    ("🌊", "Water Wave", "ocean sea beach"),
    ("🏠", "House", "home local"),
    ("✈️", "Airplane", "travel flight mode"),
    ("🚗", "Automobile", "car drive commute"),
    ("🚲", "Bicycle", "bike cycle ride"),
    ("➡️", "Right Arrow", "arrow next forward"),
    ("⬅️", "Left Arrow", "arrow back previous"),
    ("⬆️", "Up Arrow", "arrow up"),
    ("⬇️", "Down Arrow", "arrow down"),
    (
        "🔄",
        "Counterclockwise Arrows",
        "reload sync refresh rotate",
    ),
];

/// Builds launcher items for the offline built-in Unicode emoji catalog.
#[must_use]
pub fn emoji_items() -> Vec<Item> {
    EMOJI_CATALOG
        .iter()
        .map(|(glyph, name, keywords)| {
            Item::new(
                &format!("{glyph}  {name}"),
                keywords,
                "face-smile-symbolic",
                Target::CopyText((*glyph).to_owned()),
            )
        })
        .collect()
}

/// Result of attempting to commit an async search result into [`SearchCoordinator`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcceptOutcome {
    /// Result matched the active session, source, and generation and was accepted.
    Accepted,
    /// Result arrived after a newer query, source switch, or dismissal and was discarded.
    Discarded,
}

/// Ticket uniquely identifying one in-flight launcher search invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchTicket {
    pub mode: LauncherMode,
    pub generation: u64,
}

/// Pure async search coordinator managing keyboard-driven search cancellation and late-result
/// discarding across rapid typing, source switches, and launcher dismissal.
#[derive(Debug)]
pub struct SearchCoordinator {
    mode: LauncherMode,
    open: bool,
    generation: u64,
    pending: Option<AbortHandle>,
}

impl SearchCoordinator {
    /// Creates an open [`SearchCoordinator`] positioned on `initial_mode`.
    #[must_use]
    pub fn new(initial_mode: LauncherMode) -> Self {
        Self {
            mode: initial_mode,
            open: true,
            generation: 0,
            pending: None,
        }
    }

    /// Returns the currently active source mode.
    #[must_use]
    pub fn mode(&self) -> LauncherMode {
        self.mode
    }

    /// Returns `true` while the launcher session is open and accepting search results.
    #[must_use]
    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Returns the active generation counter.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Begins a new search in the current mode, aborting any superseded in-flight search and
    /// returning a [`SearchTicket`] for late-result validation.
    ///
    /// If the coordinator has already been dismissed, `handle` is aborted immediately and the
    /// returned ticket will always be rejected by [`Self::accept`].
    pub fn begin(&mut self, handle: Option<AbortHandle>) -> SearchTicket {
        self.cancel_pending();
        self.generation = self.generation.wrapping_add(1);
        if !self.open {
            if let Some(handle) = handle {
                handle.abort();
            }
        } else {
            self.pending = handle;
        }
        SearchTicket {
            mode: self.mode,
            generation: self.generation,
        }
    }

    /// Switches to `next_mode`, aborting any active search and discarding late results from the
    /// previous source.
    pub fn switch_source(&mut self, next_mode: LauncherMode) {
        self.cancel_pending();
        self.mode = next_mode;
        self.generation = self.generation.wrapping_add(1);
    }

    /// Dismisses the launcher session, aborting any active search and ensuring all late results
    /// are discarded.
    pub fn dismiss(&mut self) {
        self.cancel_pending();
        self.open = false;
        self.generation = self.generation.wrapping_add(1);
    }

    /// Checks whether a result bearing `ticket` is still valid to commit.
    pub fn accept(&mut self, ticket: SearchTicket) -> AcceptOutcome {
        if !self.open || ticket.mode != self.mode || ticket.generation != self.generation {
            return AcceptOutcome::Discarded;
        }
        self.pending = None;
        AcceptOutcome::Accepted
    }

    fn cancel_pending(&mut self) {
        if let Some(handle) = self.pending.take() {
            handle.abort();
        }
    }
}

impl Drop for SearchCoordinator {
    fn drop(&mut self) {
        self.cancel_pending();
    }
}

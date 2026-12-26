//! `rustictl` — synchronous CLI client for the `rustid` control Unix socket.

mod doctor;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use rusti_core::control::{
    CaptureAction, ControlRequest, ControlResponse, OsdAction, StatusReport,
    default_control_socket_path, send_control_request,
};

#[derive(Debug, Parser)]
#[command(
    name = "rustictl",
    version,
    about = "Control the rustid desktop shell daemon"
)]
struct Cli {
    /// Path to the rustid control Unix socket (overrides RUSTI_CONTROL_SOCKET).
    #[arg(long, global = true, value_name = "PATH")]
    socket: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Local settings history (JSON). No daemon required.
    Recovery {
        #[command(subcommand)]
        action: RecoveryAction,
    },
    /// Toggle a shell surface or inhibitor.
    Toggle {
        #[command(subcommand)]
        target: ToggleTarget,
    },
    /// Act on the latest active notification or clear history.
    Notification {
        #[command(subcommand)]
        action: NotificationAction,
    },
    /// Trigger an on-screen display control action.
    Osd {
        #[command(subcommand)]
        action: OsdCommand,
    },
    /// Take a screenshot or record the screen.
    Capture {
        #[command(subcommand)]
        action: CaptureCommand,
    },
    /// Update a configured bar widget.
    Widget {
        #[command(subcommand)]
        action: WidgetAction,
    },
    /// Manage and export the active theme for Rusti and Umbriel.
    Theme {
        #[command(subcommand)]
        action: ThemeAction,
    },
    /// Manage wallpaper favorites and advance wallpaper rotation.
    Wallpaper {
        #[command(subcommand)]
        action: WallpaperAction,
    },
    /// Start or end manual focus without changing app rules.
    Focus {
        #[command(subcommand)]
        action: FocusAction,
    },
    /// Apply app rules from Rusti Desk without reloading the shell.
    ReloadProfiles,
    /// Resume a named project or start its configured apps on an empty workspace.
    OpenSpace {
        /// Reject a changed project definition (SHA-256 supplied by Desk).
        #[arg(long)]
        expect: Option<String>,
        workspace: String,
    },
    /// Reload configuration, theme, and stylesheet.
    Reload,
    /// Query daemon status and resource metrics.
    Status {
        /// Print machine-readable JSON status output.
        #[arg(long)]
        json: bool,
    },
    /// Check daemon health without changing the session.
    Doctor {
        /// Print a machine-readable report, even if a check fails.
        #[arg(long)]
        json: bool,
    },
    /// Request graceful daemon shutdown.
    Quit,
}

#[derive(Debug, Subcommand)]
enum RecoveryAction {
    /// List settings, revision and backups, newest first.
    List,
    /// Save a manual settings checkpoint.
    Save,
    /// Remove automatic and undo entries. Manual entries require --include-manual.
    Clear {
        #[arg(long)]
        expect_history: String,
        #[arg(long)]
        include_manual: bool,
    },
    /// Remove one backup from the reviewed settings history.
    Forget {
        #[arg(long)]
        expect_history: String,
        #[arg(long)]
        snapshot: String,
    },
    /// Restore one supported setting after checking the current revision.
    Restore {
        key: String,
        #[arg(long)]
        snapshot: String,
        #[arg(long)]
        expect: String,
    },
}

#[derive(Debug, Subcommand)]
enum FocusAction {
    /// Start focus indefinitely or for 1 to 1440 minutes.
    On {
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..=1440))]
        minutes: Option<u16>,
    },
    /// End manual focus.
    Off,
}

#[derive(Debug, Subcommand)]
enum ToggleTarget {
    /// Toggle manual focus (quiet banners and private clock).
    Focus,
    /// Open or close Palette B. Switch source if another source is open.
    Launcher {
        /// apps, windows, clipboard, wallpaper, calc, emoji, projects, actions, notes, files or agents.
        #[arg(long, default_value = "apps")]
        mode: rusti_core::control::LauncherMode,
    },
    /// Toggle left bar visibility.
    Bar,
    /// Show or close the workspace overview. Drag windows between workspaces.
    Overview,
    /// Toggle the Control Center popup.
    ControlCenter,
    /// Toggle the logind idle inhibitor.
    Caffeine,
    /// Toggle the logind lid-switch and sleep inhibitor.
    LidAwake,
    /// Suppress notification banners without clearing history.
    Dnd,
}

#[derive(Debug, Subcommand)]
enum WidgetAction {
    /// Replace the display data of a widget by ID. The payload must be a JSON object.
    Set { id: String, json: String },
}

#[derive(Debug, Subcommand)]
enum ThemeAction {
    /// Write umbriel-colors.toml in the running daemon's config directory.
    Export,
    /// Derive contrast-checked accents from a local wallpaper image file.
    FromWallpaper {
        /// Absolute path to a local regular image file (symlinks are rejected).
        path: PathBuf,
        /// Also export the derived theme to umbriel-colors.toml.
        #[arg(long)]
        export: bool,
    },
    /// Restore the fixed theme from theme.toml.
    Restore {
        /// Also export the restored fixed theme to umbriel-colors.toml.
        #[arg(long)]
        export: bool,
    },
}

#[derive(Debug, Subcommand)]
enum WallpaperAction {
    /// Advance to the next valid wallpaper in the configured collection.
    Next,
    /// Mark or unmark a local regular wallpaper image as a favorite.
    Favorite {
        /// Absolute path to a local PNG, JPEG, or WebP wallpaper file.
        path: PathBuf,
    },
}

#[derive(Debug, Subcommand)]
enum NotificationAction {
    /// Invoke the latest notification's default action.
    InvokeLatest,
    /// Dismiss the latest notification.
    DismissLatest,
    /// Clear all notifications and their history.
    Clear,
}

#[derive(Debug, Subcommand)]
enum OsdCommand {
    /// Increase default output volume and show OSD.
    VolumeUp,
    /// Decrease default output volume and show OSD.
    VolumeDown,
    /// Toggle default output mute and show OSD.
    VolumeMute,
    /// Toggle default microphone mute and show OSD.
    MicMute,
    /// Increase display backlight brightness and show OSD.
    BrightnessUp,
    /// Decrease display backlight brightness and show OSD.
    BrightnessDown,
}

#[derive(Debug, Subcommand)]
enum CaptureCommand {
    /// Select a region and copy it to the clipboard.
    Region,
    /// Copy the whole desktop to the clipboard.
    Screen,
    /// Select a region and record it, or stop the running recording.
    RecordRegion,
    /// Record the focused display, or stop the running recording.
    RecordScreen,
    /// Stop the running recording and save the file.
    RecordStop,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => code,
        Err(message) => {
            eprintln!("error: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<ExitCode, String> {
    let socket_path = match cli.socket {
        Some(path) if path.as_os_str().is_empty() => {
            Err("control socket path must not be empty".to_owned())
        }
        Some(path) => Ok(path),
        None => default_control_socket_path().map_err(|err| err.to_string()),
    };
    let (request, status_json) = match cli.command {
        Command::Recovery { action } => {
            use rusti_core::recovery::{Action, Removal, run};
            let result = match &action {
                RecoveryAction::List => run(Action::List),
                RecoveryAction::Save => run(Action::Save),
                RecoveryAction::Clear {
                    expect_history,
                    include_manual,
                } => run(Action::Clear {
                    expect_history,
                    removal: if *include_manual {
                        Removal::All
                    } else {
                        Removal::KeepManual
                    },
                }),
                RecoveryAction::Forget {
                    expect_history,
                    snapshot,
                } => run(Action::Clear {
                    expect_history,
                    removal: Removal::One(snapshot),
                }),
                RecoveryAction::Restore {
                    snapshot,
                    expect,
                    key,
                } => run(Action::Restore {
                    snapshot,
                    expect,
                    key,
                }),
            }?;
            println!("{result}");
            return Ok(ExitCode::SUCCESS);
        }
        Command::Widget {
            action: WidgetAction::Set { id, json },
        } => {
            if !rusti_core::widget::valid_id(&id) {
                return Err("invalid widget id".into());
            }
            let data = rusti_core::widget::WidgetData::parse(&json)?;
            (ControlRequest::WidgetSet { id, data }, None)
        }
        Command::OpenSpace { workspace, expect } => {
            (ControlRequest::OpenSpace { workspace, expect }, None)
        }
        Command::ReloadProfiles => (ControlRequest::ReloadProfiles, None),
        Command::Focus { action } => {
            let (enabled, minutes) = match action {
                FocusAction::On { minutes } => (true, minutes),
                FocusAction::Off => (false, None),
            };
            (
                ControlRequest::Focus {
                    enabled: Some(enabled),
                    minutes,
                },
                None,
            )
        }
        Command::Toggle { target } => {
            let req = match target {
                ToggleTarget::Launcher { mode } => ControlRequest::ToggleLauncher { mode },
                ToggleTarget::Focus => ControlRequest::Focus {
                    enabled: None,
                    minutes: None,
                },
                ToggleTarget::Bar => ControlRequest::ToggleBar,
                ToggleTarget::Overview => ControlRequest::ToggleOverview,
                ToggleTarget::ControlCenter => ControlRequest::ToggleControlCenter,
                ToggleTarget::Caffeine => ControlRequest::ToggleCaffeine,
                ToggleTarget::LidAwake => ControlRequest::ToggleLidAwake,
                ToggleTarget::Dnd => ControlRequest::ToggleDnd,
            };
            (req, None)
        }
        Command::Notification { action } => (
            match action {
                NotificationAction::InvokeLatest => ControlRequest::NotificationInvokeLatest,
                NotificationAction::DismissLatest => ControlRequest::NotificationDismissLatest,
                NotificationAction::Clear => ControlRequest::NotificationClear,
            },
            None,
        ),
        Command::Osd { action } => {
            let osd_action = match action {
                OsdCommand::VolumeUp => OsdAction::VolumeUp,
                OsdCommand::VolumeDown => OsdAction::VolumeDown,
                OsdCommand::VolumeMute => OsdAction::VolumeMute,
                OsdCommand::MicMute => OsdAction::MicMute,
                OsdCommand::BrightnessUp => OsdAction::BrightnessUp,
                OsdCommand::BrightnessDown => OsdAction::BrightnessDown,
            };
            (ControlRequest::Osd { action: osd_action }, None)
        }
        Command::Capture { action } => {
            let action = match action {
                CaptureCommand::Region => CaptureAction::Region,
                CaptureCommand::Screen => CaptureAction::Screen,
                CaptureCommand::RecordRegion => CaptureAction::RecordRegion,
                CaptureCommand::RecordScreen => CaptureAction::RecordScreen,
                CaptureCommand::RecordStop => CaptureAction::RecordStop,
            };
            (ControlRequest::Capture { action }, None)
        }
        Command::Theme { action } => match action {
            ThemeAction::Export => (ControlRequest::ExportTheme, None),
            ThemeAction::FromWallpaper { path, export } => {
                (ControlRequest::ApplyWallpaperAccent { path, export }, None)
            }
            ThemeAction::Restore { export } => (ControlRequest::RestoreFixedTheme { export }, None),
        },
        Command::Wallpaper { action } => match action {
            WallpaperAction::Next => (ControlRequest::WallpaperNext, None),
            WallpaperAction::Favorite { path } => {
                (ControlRequest::WallpaperFavoriteToggle { path }, None)
            }
        },
        Command::Reload => (ControlRequest::Reload, None),
        Command::Status { json } => (ControlRequest::Status, Some(json)),
        Command::Doctor { json } => return Ok(doctor::run(socket_path.as_deref().ok(), json)),
        Command::Quit => (ControlRequest::Quit, None),
    };

    let response = send_control_request(&socket_path?, &request).map_err(|err| err.to_string())?;

    match (status_json, response) {
        (Some(true), ControlResponse::Status(report)) => {
            let json = serde_json::to_string_pretty(&report)
                .map_err(|err| format!("failed to format status report as JSON: {err}"))?;
            println!("{json}");
            Ok(())
        }
        (Some(false), ControlResponse::Status(report)) => {
            print!("{}", format_status_human(&report));
            Ok(())
        }
        (None, ControlResponse::Ok) => {
            println!("ok");
            Ok(())
        }
        (_, ControlResponse::Err(message)) => Err(message),
        (Some(_), ControlResponse::Ok) => {
            Err("unexpected response from rustid: expected status report".to_owned())
        }
        (None, ControlResponse::Status(_)) => {
            Err("unexpected status response from rustid".to_owned())
        }
    }
    .map(|()| ExitCode::SUCCESS)
}

fn format_status_human(report: &StatusReport) -> String {
    let rss_mib = report.rss_kib as f64 / 1024.0;
    let pss_line = match report.pss_kib {
        Some(pss_kib) => {
            let pss_mib = pss_kib as f64 / 1024.0;
            format!("{pss_kib} KiB ({pss_mib:.1} MiB)")
        }
        None => "unavailable".to_owned(),
    };
    let outputs_line = if report.outputs.is_empty() {
        "none".to_owned()
    } else {
        report.outputs.join(", ")
    };
    let launcher_line = report
        .launcher_mode
        .map_or_else(|| "closed".to_owned(), |m| format!("{m:?}").to_lowercase());
    let last_error_line = report.last_error.as_deref().unwrap_or("none");
    let caffeine_line = if report.caffeine_active { "on" } else { "off" };
    let lid_awake_line = if report.lid_awake_active { "on" } else { "off" };
    let control_center_line = if report.control_center_open {
        "open"
    } else {
        "closed"
    };
    let theme_line = if report.wallpaper_accent_active {
        "wallpaper-derived"
    } else {
        "fixed"
    };
    let rotation_line = if report.wallpaper_rotation_active {
        "on"
    } else {
        "off"
    };

    let overview = if report.overview_open {
        "open"
    } else {
        "closed"
    };
    let desktop = report.desktop.map(|d| {
        let focus = if d.focus { "on" } else { "off" };
        let duration = d.remaining_secs
            .map(|s| format!(" ({} min)", s.div_ceil(60)))
            .unwrap_or_default();
        let error = if d.profiles_error { " (invalid profile file)" } else { "" };
        format!("focus: {focus}{duration}\nprofiles: {} active / {} enabled{error}\nbar visible: {}\ncalendar private: {}\n",
            d.active_profiles, d.enabled_profiles, d.bar_visible, d.calendar_private
        )
    }).unwrap_or_default();

    format!(
        "uptime: {}s\n\
         rss: {} KiB ({rss_mib:.1} MiB)\n\
         pss: {pss_line}\n\
         outputs: {outputs_line}\n\
         config reloads: {}\n\
         theme: {theme_line}\n\
         caffeine: {caffeine_line}\n\
         lid-awake: {lid_awake_line}\n\
         control center: {control_center_line}\n\
         overview: {overview}\n\
         launcher: {launcher_line}\n\
         wallpaper rotation: {rotation_line}\n\
         notifications available: {}\n\
         dnd active: {}\n\
         notification count: {}\n\
         notification unread: {}\n\
         notification toasts: {}\n\
         last error: {last_error_line}\n{desktop}",
        report.uptime_secs,
        report.rss_kib,
        report.config_reloads,
        report.notifications_available,
        report.dnd_active,
        report.notification_count,
        report.notification_unread,
        report.notification_toasts
    )
}

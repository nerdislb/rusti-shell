use std::path::Path;
use std::process::ExitCode;

use rusti_core::control::{
    ControlError, ControlRequest, ControlResponse, StatusReport, send_control_request,
};

// Keep socket paths, daemon errors and configuration excerpts out of both formats.
fn probe(socket: Option<&Path>) -> Result<StatusReport, &'static str> {
    match send_control_request(socket.ok_or("no-socket")?, &ControlRequest::Status) {
        Ok(ControlResponse::Status(report)) => Ok(report),
        Ok(ControlResponse::Err(_)) => Err("rejected"),
        Err(ControlError::Timeout { .. }) => Err("timeout"),
        Ok(ControlResponse::Ok)
        | Err(
            ControlError::Json(_) | ControlError::Protocol(_) | ControlError::LineTooLong { .. },
        ) => Err("invalid-reply"),
        Err(_) => Err("unreachable"),
    }
}

pub fn run(socket: Option<&Path>, json: bool) -> ExitCode {
    let checks = match probe(socket) {
        Ok(report) => vec![
            ("daemon", "ok"),
            (
                "outputs",
                if report.outputs.is_empty() {
                    "missing"
                } else {
                    "ok"
                },
            ),
            (
                "config",
                if report.last_error.is_some() {
                    "error"
                } else {
                    "ok"
                },
            ),
            (
                "notifications",
                if report.notifications_available {
                    "ok"
                } else {
                    "unavailable"
                },
            ),
        ],
        Err(state) => vec![("daemon", state)],
    };
    let ok = checks.iter().all(|(_, state)| *state == "ok");
    if json {
        let checks: std::collections::BTreeMap<_, _> = checks.into_iter().collect();
        println!("{}", serde_json::json!({"ok":ok, "checks":checks}));
    } else {
        for (name, state) in checks {
            let hint = match state {
                "no-socket" => " — Run inside the session or specify --socket PATH.",
                "unreachable" => " — Check rustid and the control socket permissions.",
                "timeout" => " — Check whether rustid is responsive.",
                "invalid-reply" | "rejected" => " — Check the socket and rustid version.",
                "missing" => " — Check the compositor's active outputs.",
                "error" => " — Inspect config and CSS errors locally with rustictl status.",
                "unavailable" => " — Check the session D-Bus and other notification servers.",
                _ => "",
            };
            println!("{name}: {state}{hint}");
        }
    }
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

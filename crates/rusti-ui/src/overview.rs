//! Umbriel owns the grab, live surfaces and drop target. A focus command
//! followed by a move could move a different window if focus changed in between.
use std::cell::Cell;
use std::rc::Rc;

use gtk4::glib;
use rusti_core::control::ControlResponse;
use rusti_umbriel::{Overview, UmbrielAction, UmbrielClient};
use tokio::{runtime::Handle, sync::oneshot};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum State {
    #[default]
    Idle,
    Opening,
    Active,
    Revoked,
    Closing,
}

impl State {
    // A privacy change can arrive before Umbriel confirms the open request.
    // Once revoked, never restore it automatically. Respect independent native
    // sessions (including the separate window spread).
    fn sync(self, overview: &Overview, allowed: bool) -> Self {
        match self {
            Self::Idle => Self::Idle,
            _ if overview.open && overview.mode != "workspaces" => Self::Idle,
            Self::Closing if overview.open => Self::Closing,
            Self::Opening | Self::Revoked if !overview.open => {
                if allowed {
                    self
                } else {
                    Self::Revoked
                }
            }
            _ if !overview.open => Self::Idle,
            Self::Revoked => Self::Closing,
            _ if !allowed => Self::Closing,
            _ => Self::Active,
        }
    }
}

pub(crate) struct Controller {
    client: Option<UmbrielClient>,
    runtime: Handle,
    state: Rc<Cell<State>>,
}

impl Controller {
    pub fn new(client: Option<UmbrielClient>, runtime: Handle) -> Self {
        Self {
            client,
            runtime,
            state: Rc::default(),
        }
    }

    pub fn sync(&self, overview: &Overview, allowed: bool) {
        let old = self.state.get();
        let new = old.sync(overview, allowed);
        self.state.set(new);
        if new == State::Closing && old != State::Closing {
            self.send(false, None);
        }
    }

    pub fn toggle(
        &self,
        open: bool,
        allowed: bool,
        reply: Option<oneshot::Sender<ControlResponse>>,
    ) {
        if !open && !allowed {
            respond(
                reply,
                Err("Workspace overview unavailable while previews are off"),
            );
            return;
        }
        if !open && matches!(self.state.get(), State::Revoked | State::Closing) {
            respond(reply, Err("Workspace overview is closing"));
            return;
        }
        self.send(!open, reply);
    }

    fn send(&self, opening: bool, reply: Option<oneshot::Sender<ControlResponse>>) {
        let Some(client) = self.client.clone() else {
            respond(reply, Err("Umbriel is unavailable"));
            return;
        };
        let (phase, action) = if opening {
            (State::Opening, UmbrielAction::OverviewOpen)
        } else {
            (State::Closing, UmbrielAction::OverviewClose)
        };
        self.state.set(phase);
        let state = self.state.clone();
        let task = self
            .runtime
            .spawn(async move { client.send_action(action).await });
        glib::spawn_future_local(async move {
            if matches!(task.await, Ok(Ok(()))) {
                respond(reply, Ok(()));
            } else {
                if state.get() == phase || (opening && state.get() == State::Revoked) {
                    state.set(State::Idle);
                }
                respond(
                    reply,
                    Err("Umbriel could not change the workspace overview"),
                );
            }
        });
    }
}

fn respond(reply: Option<oneshot::Sender<ControlResponse>>, result: Result<(), &'static str>) {
    if let Some(tx) = reply {
        let _ = tx
            .send(result.map_or_else(|e| ControlResponse::Err(e.into()), |_| ControlResponse::Ok));
    } else if let Err(message) = result {
        tracing::warn!(message);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn privacy_revokes_pending_and_visible_overviews_without_reopening() {
        let off = Overview::default();
        let on = Overview {
            open: true,
            mode: "workspaces".into(),
        };
        let pending = State::Opening.sync(&off, false).sync(&off, true);
        assert!(pending == State::Revoked);
        assert!(pending.sync(&on, true) == State::Closing);
        let active = State::Opening.sync(&on, true);
        assert!(active == State::Active);
        assert!(active.sync(&on, false) == State::Closing);
        assert!(State::Closing.sync(&off, true) == State::Idle);
        assert!(active.sync(&off, true) == State::Idle);
    }

    #[test]
    fn native_overview_and_spread_are_independent() {
        for mode in ["spread", "workspaces"] {
            let on = Overview {
                open: true,
                mode: mode.into(),
            };
            assert!(State::Idle.sync(&on, false) == State::Idle);
            if mode == "spread" {
                assert!(State::Active.sync(&on, false) == State::Idle);
            }
        }
    }
}

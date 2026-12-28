use super::{Controller, agenda};
use chrono::Local;
use gtk4::{glib, prelude::*};
use rusti_core::config::CalendarConfig;
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use std::{path::PathBuf, process::Stdio, time::Duration};

#[derive(Default)]
pub(super) struct State {
    config: RefCell<CalendarConfig>,
    data: RefCell<Option<Rc<agenda::Agenda>>>,
    loading: Cell<bool>,
    syncing: Cell<bool>,
    failed: Cell<bool>,
    countdown_allowed: Cell<bool>,
    countdowns: RefCell<Vec<glib::WeakRef<gtk4::Label>>>,
    last_attempt: Cell<Option<i64>>,
}

fn due(now: i64, updated: i64, attempted: Option<i64>) -> bool {
    // Wall time includes suspend. A clock correction must not block sync indefinitely.
    let elapsed = |stamp| now < stamp || now.saturating_sub(stamp) >= 1800;
    elapsed(updated) && attempted.is_none_or(elapsed)
}

impl Controller {
    fn sync_due(&self) -> bool {
        self.cloud.config.borrow().auto_sync
            && self.helper().is_some()
            && self.cloud.data.borrow().as_ref().is_some_and(|data| {
                due(
                    Local::now().timestamp(),
                    data.synced.timestamp(),
                    self.cloud.last_attempt.get(),
                )
            })
    }

    pub(crate) fn bind_countdown(&self, label: &gtk4::Label) {
        self.cloud.countdowns.borrow_mut().push(label.downgrade());
        self.refresh_countdown();
    }

    pub(crate) fn allow_countdown(&self, allowed: bool) {
        if self.cloud.countdown_allowed.replace(allowed) != allowed {
            self.refresh_countdown();
        }
    }

    pub(super) fn refresh_countdown(&self) {
        let cloud = &self.cloud;
        let text = if cloud.countdown_allowed.get()
            && cloud.config.borrow().show_next
            && !cloud.failed.get()
        {
            cloud
                .data
                .borrow()
                .as_ref()
                .and_then(|a| a.minutes_until(Local::now().timestamp()))
                .map(|minutes| format!("in {minutes}m"))
        } else {
            None
        };
        cloud.countdowns.borrow_mut().retain(|weak| {
            let Some(label) = weak.upgrade() else {
                return false;
            };
            let value = text.as_deref().unwrap_or_default();
            if label.text() != value {
                label.set_text(value);
            }
            label.set_visible(text.is_some());
            true
        });
    }

    pub(crate) fn calendar_tick(self: &Rc<Self>) {
        self.refresh_countdown();
        if self.sync_due() && !self.cloud.syncing.get() {
            // Revalidate the snapshot before launching: CLI selection or unlink may
            // have changed it while the popup was closed.
            self.load_agenda();
        }
    }

    pub(crate) fn configure_calendar(self: &Rc<Self>, config: &CalendarConfig) {
        if *self.cloud.config.borrow() != *config {
            self.cloud.config.replace(config.clone());
            self.refresh_countdown();
            self.load_agenda();
        }
    }

    pub(crate) fn next_event(&self) -> Option<String> {
        if !self.cloud.config.borrow().show_next {
            return None;
        }
        self.cloud.data.borrow().as_ref()?.next(Local::now())
    }

    fn helper(&self) -> Option<PathBuf> {
        self.cloud
            .config
            .borrow()
            .icloud_helper
            .clone()
            .filter(|p| p.is_absolute())
    }

    fn show_sync_state(&self) {
        let Some(view) = self.view.borrow().upgrade() else {
            return;
        };
        let Some(data) = view.agenda.borrow().clone() else {
            return;
        };
        let stamp = data.synced.format("Updated %d %b %Y · %H:%M").to_string();
        view.cloud_stamp.set_tooltip_text(Some(&stamp));
        let compact = format!(
            "{} · {}",
            super::local_date(data.synced.date_naive(), "%d %b"),
            data.synced.format("%H:%M")
        );
        let enabled = self.helper().is_some();
        view.refresh.set_visible(enabled);
        view.refresh
            .set_sensitive(!self.cloud.syncing.get() && !self.cloud.loading.get());
        view.cloud_stamp.remove_css_class("icloud-failed");
        view.cloud_stamp.set_text(if self.cloud.syncing.get() {
            "Refreshing…"
        } else if enabled && self.cloud.failed.get() {
            view.cloud_stamp.add_css_class("icloud-failed");
            "Refresh failed"
        } else {
            &compact
        });
    }

    pub(super) fn refresh_agenda(self: &Rc<Self>) {
        let Some(path) = self.helper() else { return };
        if self.cloud.loading.get() || self.cloud.syncing.replace(true) {
            return;
        }
        self.show_sync_state();
        self.cloud.last_attempt.set(Some(Local::now().timestamp()));
        let job = self.runtime.spawn(run_helper(path));
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let ok = job.await.unwrap_or(false);
            let Some(this) = weak.upgrade() else { return };
            this.cloud.failed.set(!ok);
            this.cloud.syncing.set(false);
            this.load_agenda();
        });
    }

    pub(super) fn load_agenda(self: &Rc<Self>) {
        if self.cloud.syncing.get() {
            if let Some(view) = self.view.borrow().upgrade()
                && view.agenda.borrow().is_none()
                && let Some(data) = self.cloud.data.borrow().clone()
            {
                data.reset_filters();
                data.attach(&view);
                view.agenda.replace(Some(data));
                view.render();
            }
            self.show_sync_state();
            return;
        }
        if self.cloud.loading.replace(true) {
            return;
        }
        self.show_sync_state();
        let job = self.runtime.spawn_blocking(agenda::load);
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let data = job.await.ok().flatten().map(Rc::new);
            let Some(this) = weak.upgrade() else { return };
            this.cloud.loading.set(false);
            if let Some(data) = &data
                && this
                    .cloud
                    .last_attempt
                    .get()
                    .is_some_and(|t| data.synced.timestamp() > t)
            {
                this.cloud.failed.set(false);
            }
            this.cloud.data.replace(data.clone());
            if let Some(view) = this.view.borrow().upgrade() {
                let old = view.agenda.replace(data.clone());
                let reuse = data
                    .as_ref()
                    .zip(old.as_ref())
                    .is_some_and(|(new, old)| new.keep_filters(old));
                if !reuse {
                    if let Some(heading) = view.cloud_stamp.parent().and_downcast::<gtk4::Box>() {
                        heading.remove(&view.refresh);
                        heading.remove(&view.cloud_stamp);
                    }
                    while let Some(child) = view.cloud.first_child() {
                        view.cloud.remove(&child);
                    }
                    view.cloud.set_visible(data.is_some());
                    if let Some(data) = data {
                        data.attach(&view);
                    }
                }
                this.show_sync_state();
                view.render();
            }
            this.refresh_countdown();
            if this.sync_due() {
                this.refresh_agenda();
            }
        });
    }
}

// Only the explicitly configured executable gets the literal command. Its diagnostics
// may contain private data and must not reach the shell's logs.
async fn run_helper(path: PathBuf) -> bool {
    let Ok(mut child) = tokio::process::Command::new(path)
        .arg("sync")
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    match tokio::time::timeout(Duration::from_secs(180), child.wait()).await {
        Ok(result) => result.is_ok_and(|status| status.success()),
        Err(_) => {
            let _ = child.kill().await;
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn half_hour_schedule_throttles_failures_and_catches_up_after_sleep() {
        assert!(!due(1899, 100, None));
        assert!(due(1900, 100, None));
        assert!(!due(3699, 100, Some(1900)));
        assert!(due(3700, 100, Some(1900)));
        assert!(!due(3700, 1932, Some(1900)));
        assert!(due(20000, 1932, Some(1900)));
        assert!(due(50, 1932, Some(1900)));
        assert!(!due(51, 1932, Some(50)));
        let cfg = CalendarConfig::default();
        assert!(!cfg.auto_sync && !cfg.show_next && cfg.icloud_helper.is_none());
    }
}

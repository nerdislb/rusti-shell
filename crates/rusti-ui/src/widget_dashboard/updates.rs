//! The helper publishes display text only. The optional action is a separate,
//! trusted terminal argv and must outlive the popup and ordinary widget timeouts.
use super::{DashboardInner, WidgetDashboardView};
use gtk4::{Box as GtkBox, Button, Label, Orientation, gio, pango, prelude::*};
use rusti_core::widget::{WidgetData, WidgetPanelState};
use std::{cell::RefCell, ffi::OsStr, rc::Rc};

#[derive(Default)]
pub(super) struct Updater {
    pub(super) can_refresh: bool,
    pub(super) argv: Vec<String>,
    pub(super) recheck: Option<Rc<dyn Fn()>>,
    running: bool,
}

pub(super) fn packages<'a>(id: &str, data: &'a WidgetData) -> Option<Vec<[&'a str; 3]>> {
    let panel = data.panel.as_ref()?;
    if id != "updates"
        || !data.visible
        || panel.title != "System updates"
        || panel.state != WidgetPanelState::Ready
        || !panel.warning.is_empty()
    {
        return None;
    }
    if panel.sections.is_empty() {
        return matches!(
            (data.class.as_str(), data.text.as_str()),
            ("ready" | "checking", "0") | ("unavailable" | "checking", "?")
        )
        .then(Vec::new);
    }
    if !matches!(data.class.as_str(), "new" | "checking")
        || (data.text != "99+" && data.text.parse::<usize>().ok()? < panel.sections.len())
    {
        return None;
    }
    let mut rows = Vec::new();
    for section in &panel.sections {
        let (old, new) = section.summary.split_once(" → ")?;
        if !section.meters.is_empty()
            || section.state != WidgetPanelState::Ready
            || [old, new, &section.title]
                .iter()
                .any(|s| s.is_empty() || s.contains(char::is_whitespace))
        {
            return None;
        }
        rows.push([section.title.as_str(), old, new]);
    }
    rows.sort_unstable_by_key(|row| row[0].to_ascii_lowercase());
    Some(rows)
}

fn row(values: [&str; 3], heading: bool) -> GtkBox {
    let line = GtkBox::new(Orientation::Horizontal, 10);
    line.set_homogeneous(true);
    line.add_css_class(if heading { "wd-columns" } else { "wd-package" });
    for value in values {
        let label = Label::new(Some(value));
        label.set_xalign(0.0);
        label.set_hexpand(true);
        // Let the monitor-constrained row, not the longest version, set the width.
        label.set_max_width_chars(1);
        label.set_ellipsize(pango::EllipsizeMode::Middle);
        label.set_tooltip_text(Some(value));
        line.append(&label);
    }
    line
}

pub(super) fn render(
    inner: &Rc<RefCell<DashboardInner>>,
    header: &GtkBox,
    root: &GtkBox,
    view: &WidgetDashboardView,
    rows: Vec<[&str; 3]>,
    checking: bool,
) {
    let top = GtkBox::new(Orientation::Horizontal, 8);
    let info = GtkBox::new(Orientation::Vertical, 3);
    info.set_hexpand(true);
    for (text, class) in [
        ("System updates", "wd-title"),
        (
            if checking {
                "Checking for updates…"
            } else {
                view.subtitle.as_deref().unwrap_or_default()
            },
            "wd-subtitle",
        ),
    ] {
        let label = Label::new(Some(text));
        label.set_xalign(0.0);
        label.set_max_width_chars(1);
        label.set_ellipsize(pango::EllipsizeMode::End);
        label.set_tooltip_text(Some(text));
        label.add_css_class(class);
        info.append(&label);
    }
    top.append(&info);
    if !rows.is_empty() && !inner.borrow().updater.argv.is_empty() {
        let button = Button::with_label("Update");
        button.add_css_class("wd-update");
        button.set_sensitive(!checking);
        button.set_tooltip_text(Some("Start a full system update in the terminal"));
        if inner.borrow().updater.running {
            button.set_label("Running…");
            button.set_sensitive(false);
        }
        let weak = Rc::downgrade(inner);
        button.connect_clicked(move |button| {
            if let Some(inner) = weak.upgrade()
                && button.is_mapped()
                && button.is_sensitive()
            {
                start(&inner, button);
            }
        });
        top.append(&button);
    }
    // Always put Refresh at the right edge, so a change from zero to a
    // positive count cannot put Update under a second click.
    if inner.borrow().updater.can_refresh {
        let button = Button::with_label("Refresh");
        button.add_css_class("wd-refresh");
        button.set_tooltip_text(Some("Check for updates without installing packages"));
        button.set_sensitive(!checking && !inner.borrow().updater.running);
        let weak = Rc::downgrade(inner);
        button.connect_clicked(move |button| {
            let Some(inner) = weak.upgrade() else { return };
            if !button.is_mapped() || !button.is_sensitive() {
                return;
            }
            let callback = {
                let state = inner.borrow();
                if state.open_widget_id.as_deref() != Some("updates")
                    || state.updater.running
                    || !state.updater.can_refresh
                {
                    return;
                }
                state.updater.recheck.clone()
            };
            if let Some(recheck) = callback {
                recheck();
            }
        });
        top.append(&button);
    }
    header.append(&top);
    if !rows.is_empty() {
        header.append(&row(["Package", "Installed", "Available"], true));
    }
    for package in rows {
        root.append(&row(package, false));
    }
}

fn start(inner: &Rc<RefCell<DashboardInner>>, button: &Button) {
    let process = {
        let state = inner.borrow();
        let updater = &state.updater;
        if state.open_widget_id.as_deref() != Some("updates")
            || updater.running
            || updater.argv.is_empty()
        {
            return;
        }
        let args: Vec<_> = updater.argv.iter().map(OsStr::new).collect();
        gio::Subprocess::newv(
            &args,
            gio::SubprocessFlags::STDOUT_SILENCE | gio::SubprocessFlags::STDERR_SILENCE,
        )
    };
    let Ok(process) = process else {
        button.set_label("Retry");
        button.set_tooltip_text(Some(
            "Could not start the update terminal. Check on_update.",
        ));
        tracing::warn!("could not start update terminal");
        return;
    };
    inner.borrow_mut().updater.running = true;
    // Let the terminal receive focus instead of leaving a full-screen backdrop above it.
    super::hide_dashboard_inner(inner);
    let weak = Rc::downgrade(inner);
    process.wait_async(None::<&gio::Cancellable>, move |_| {
        if let Some(inner) = weak.upgrade() {
            let callback = {
                let mut state = inner.borrow_mut();
                state.updater.running = false;
                state.updater.recheck.clone()
            };
            // A terminal exit doesn't mean packages were installed. Ask the
            // producer again even when cancelled or unsuccessful.
            if let Some(recheck) = callback {
                recheck();
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_table_is_sorted_and_requires_a_ready_positive_updates_panel() {
        let mut data = WidgetData::parse(r#"{"class":"new","text":"99+","panel":{"title":"System updates","sections":[{"title":"zlib","summary":"1 → 2"},{"title":"alpha","summary":"3 → 4"}]}}"#).expect("data");
        assert_eq!(
            packages("updates", &data),
            Some(vec![["alpha", "3", "4"], ["zlib", "1", "2"]])
        );
        assert!(packages("other", &data).is_none());
        data.text = "0".into();
        assert!(packages("updates", &data).is_none());
        data.text = "2".into();
        data.panel.as_mut().expect("panel").state = WidgetPanelState::Stale;
        assert!(packages("updates", &data).is_none());
        data.panel.as_mut().expect("panel").state = WidgetPanelState::Ready;
        data.panel.as_mut().expect("panel").sections[0].summary = "unknown".into();
        assert!(packages("updates", &data).is_none());
    }
}

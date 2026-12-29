//! On-demand Control Center editor. Only Apply hands a draft to the writer.
mod extensions;
mod panel;
mod store;

use crate::bar::{UiAction, resolve_section_modules};
use async_channel::Sender;
use gtk4::{Align, Box as Row, Button, Label, Orientation, Switch, glib, prelude::*};
use rusti_core::{
    Config, ModuleId, ThemeConfig,
    config::{ColorProfile, ConfigPaths},
};
use std::{cell::RefCell, collections::BTreeMap, rc::Rc};
use store::{Change, Snapshot};
use tokio::runtime::Handle;
use toml_edit::Value;

#[derive(Clone)]
struct Draft {
    edits: Rc<RefCell<BTreeMap<(&'static str, String), Value>>>,
    apply: glib::WeakRef<Button>,
}

impl Draft {
    fn set(&self, section: &'static str, key: &str, value: Option<Value>) {
        let mut edits = self.edits.borrow_mut();
        let field = (section, key.to_owned());
        if let Some(v) = value {
            edits.insert(field, v);
        } else {
            edits.remove(&field);
        }
        if let Some(button) = self.apply.upgrade() {
            button.set_sensitive(!edits.is_empty());
        }
    }

    fn toggle(&self, parent: &Row, title: &str, section: &'static str, key: &str, initial: bool) {
        let row = setting_row(parent, title);
        let toggle = Switch::builder()
            .active(initial)
            .valign(Align::Center)
            .tooltip_text(title)
            .build();
        let draft = self.clone();
        let key = key.to_owned();
        crate::access::label(&toggle, title);
        toggle.connect_active_notify(move |s| {
            let active = s.is_active();
            draft.set(section, &key, (active != initial).then(|| active.into()));
        });
        row.append(&toggle);
    }

    fn number(
        &self,
        parent: &Row,
        title: &str,
        field: (&'static str, &'static str),
        initial: i32,
        range: (i32, i32, i32),
        unit: &'static str,
    ) -> Row {
        let (section, key) = field;
        let (min, max, step) = range;
        let min = min.min(initial);
        let row = setting_row(parent, title);
        let minus = Button::from_icon_name("list-remove-symbolic");
        let plus = Button::from_icon_name("list-add-symbolic");
        plus.add_css_class(&format!("cc-{key}-up"));
        let label = Label::new(None);
        label.add_css_class("cc-value");
        label.set_width_chars(7);
        row.append(&minus);
        row.append(&label);
        row.append(&plus);
        for b in [&minus, &plus] {
            b.update_relation(&[gtk4::accessible::Relation::DescribedBy(&[
                label.upcast_ref()
            ])]);
        }
        let value = Rc::new(std::cell::Cell::new(initial));
        let refresh = Rc::new({
            let (minus, plus) = (minus.downgrade(), plus.downgrade());
            move |n: i32| {
                label.set_text(&format!("{n}{unit}"));
                if let Some(b) = minus.upgrade() {
                    b.set_sensitive(n > min);
                }
                if let Some(b) = plus.upgrade() {
                    b.set_sensitive(n < max);
                }
            }
        });
        refresh(initial);
        for (button, delta, verb) in [(minus, -step, "Decrease"), (plus, step, "Increase")] {
            button.add_css_class("cc-icon-btn");
            crate::access::label(&button, &format!("{verb} {title}"));
            button.set_tooltip_text(Some(&format!("{verb} {title}")));
            let (draft, refresh, value) = (self.clone(), refresh.clone(), value.clone());
            button.connect_clicked(move |_| {
                let n = (value.get() + delta).clamp(min, max);
                value.set(n);
                refresh(n);
                draft.set(
                    section,
                    key,
                    (n != initial).then(|| {
                        if key == "opacity" {
                            Value::from(n as f64 / 100.)
                        } else {
                            Value::from(i64::from(n))
                        }
                    }),
                );
            });
        }
        row
    }
}

fn text(title: &str, class: &str) -> Label {
    let label = Label::new(Some(title));
    label.add_css_class(class);
    label.set_xalign(0.);
    label.set_hexpand(true);
    label.set_wrap(true);
    label.set_wrap_mode(gtk4::pango::WrapMode::WordChar);
    label.set_max_width_chars(30);
    label
}
fn section(parent: &Row, title: &str) -> Row {
    let group = Row::new(Orientation::Vertical, 4);
    group.add_css_class("cc-section");
    group.append(&text(title, "cc-section-title"));
    parent.append(&group);
    group
}
fn setting_row(parent: &Row, title: &str) -> Row {
    let row = Row::new(Orientation::Horizontal, 4);
    row.append(&text(title, "cc-toggle-title"));
    parent.append(&row);
    row
}

/// Only keep a reference to the current snapshot while the panel exists.
/// Freeze switch labels for an edit so incoming messages cannot move a target.
#[derive(Default, Clone)]
pub(crate) struct RecentApps(
    Rc<RefCell<std::sync::Arc<rusti_services::notifications::NotificationSnapshot>>>,
);
impl RecentApps {
    pub(crate) fn update(
        &self,
        snapshot: &std::sync::Arc<rusti_services::notifications::NotificationSnapshot>,
    ) {
        self.0.replace(snapshot.clone());
    }
    fn names(&self, c: &Config) -> std::collections::BTreeSet<String> {
        let mut names = c.muted_app_names();
        names.extend(crate::notifications::history(&self.0.borrow()).map(|e| e.app_name.clone()));
        // Do not offer misleading labels or round-trip controls into TOML.
        names.retain(|name| {
            !name.is_empty() && name.len() <= 128 && crate::notifications::plain(name, 128) == *name
        });
        names
    }
}

fn color_profiles(parent: &Row, config: &Config, draft: &Draft) {
    use ColorProfile::{Custom, Ember, Ink, Mist, Sage};
    let fixed = config.appearance.profile;
    let automatic = config.launcher.wallpaper_accents;
    let initial = (!automatic).then_some(fixed);
    let mut group = None;
    for options in [
        &[("Custom", Some(Custom)), ("Wallpaper", None)][..],
        &[
            ("Mist", Some(Mist)),
            ("Ink", Some(Ink)),
            ("Sage", Some(Sage)),
            ("Ember", Some(Ember)),
        ][..],
    ] {
        let row = Row::new(Orientation::Horizontal, 4);
        row.set_homogeneous(true);
        for &(name, choice) in options {
            let button = gtk4::ToggleButton::new();
            button.set_group(group.as_ref());
            group.get_or_insert_with(|| button.clone());
            let key = name.to_ascii_lowercase();
            button.add_css_class("cc-profile");
            button.add_css_class(&format!("cc-profile-{key}"));
            let label = Label::new(Some(name));
            if let Some(profile) = choice.filter(|p| *p != Custom) {
                let mut theme = ThemeConfig::default();
                profile.apply(&mut theme);
                label.set_markup(&format!(
                    "<span foreground='{}'>●</span> {name}",
                    theme.accent
                ));
            }
            button.set_child(Some(&label));
            crate::access::label(&button, &format!("Color profile · {name}"));
            button.set_active(initial == choice);
            let draft = draft.clone();
            button.connect_toggled(move |b| {
                if !b.is_active() {
                    return;
                }
                let wallpaper = choice.is_none();
                draft.set(
                    "launcher",
                    "wallpaper_accents",
                    (wallpaper != automatic).then(|| wallpaper.into()),
                );
                // Wallpaper samples the saved base. Discard unsaved preset previews.
                draft.set(
                    "appearance",
                    "profile",
                    choice
                        .filter(|p| *p != fixed)
                        .map(|_| Value::from(key.as_str())),
                );
            });
            row.append(&button);
        }
        parent.append(&row);
    }
}

fn populate(form: &Row, c: &Config, draft: &Draft, recent: &RecentApps) {
    let group = section(form, "Bar & Dock");
    let row = setting_row(&group, "Ember Slim · 44 px");
    let initial = c.bar.ember();
    let switch = Switch::builder()
        .active(initial)
        .valign(Align::Center)
        .build();
    crate::access::label(&switch, "Ember Slim bottom dock");
    switch.connect_active_notify({
        let draft = draft.clone();
        move |s| {
            let on = s.is_active();
            draft.set(
                "bar",
                "layout",
                (on != initial).then(|| Value::from(if on { "ember-slim" } else { "left" })),
            );
        }
    });
    row.append(&switch);
    let behavior = Row::new(Orientation::Vertical, 2);
    draft.toggle(
        &behavior,
        "Auto-hide dock",
        "bar",
        "auto_hide",
        c.bar.auto_hide,
    );
    behavior.append(&text(
        "Windows use the full screen. The dock hides after 2 seconds. Move to the bottom edge to show it.",
        "cc-toggle-sub",
    ));
    group.append(&behavior);
    switch
        .bind_property("active", &behavior, "visible")
        .sync_create()
        .build();
    let width = draft.number(
        &group,
        "Bar width",
        ("bar", "width"),
        c.bar.width as i32,
        (36, 96, 2),
        " px",
    );
    draft.number(
        &group,
        "Opacity",
        ("bar", "opacity"),
        (c.bar.opacity * 100.).round() as i32,
        (0, 100, 1),
        "%",
    );
    let icons = draft.number(
        &group,
        "Dock icons",
        ("dock", "icon_size"),
        crate::clamp_dock_icon_size(c.dock.icon_size),
        (12, 24, 2),
        " px",
    );
    // These dimensions belong to the sidebar. Preserve their draft values
    // across toggles without offering controls that have no effect on Ember.
    for setting in [width, icons] {
        switch
            .bind_property("active", &setting, "visible")
            .invert_boolean()
            .sync_create()
            .build();
    }
    let theme = section(form, "Color profile");
    color_profiles(&theme, c, draft);
    theme.append(&text(
        "Custom uses theme.toml. Wallpaper samples the next image you choose.",
        "cc-toggle-sub",
    ));
    let theme = section(form, "Motion");
    draft.toggle(
        &theme,
        "Animations",
        "animations",
        "enabled",
        c.animations.enabled,
    );
    draft.number(
        &theme,
        "Duration",
        ("animations", "duration_ms"),
        c.animations.duration_ms as i32,
        (100, 200, 10),
        " ms",
    );
    let laptop = section(form, "Laptop");
    draft.toggle(
        &laptop,
        "Automatic profiles",
        "laptop",
        "automatic",
        c.laptop.automatic,
    );
    laptop.append(&text(
        "Desk keeps the laptop awake. Travel saves power. Turning this off keeps current settings.",
        "cc-toggle-sub",
    ));
    draft.toggle(
        &laptop,
        "Low battery warning",
        "battery",
        "warnings",
        c.battery.warnings,
    );
    draft.number(
        &laptop,
        "Low battery at",
        ("battery", "threshold"),
        i32::from(c.battery.threshold),
        (1, 50, 1),
        "%",
    );
    draft.toggle(
        &laptop,
        "Power Saver on low battery",
        "battery",
        "power_saver",
        c.battery.power_saver,
    );
    laptop.append(&text(
        "Requests Power Saver once. Manual choices take priority until plugged in. \
         Connecting power does not restore the old profile.",
        "cc-toggle-sub",
    ));
    let rules = section(form, "Notifications");
    draft.toggle(
        &rules,
        "DND in fullscreen",
        "notifications",
        "fullscreen_dnd",
        c.notifications.fullscreen_dnd,
    );
    rules.append(&text(
        "Mute pop-ups by app. Messages stay in history. Apply saves the selected app names.",
        "cc-toggle-sub",
    ));
    let names = recent.names(c);
    if names.is_empty() {
        rules.append(&text("No recent apps.", "cc-toggle-sub"));
    }
    for name in names {
        draft.toggle(
            &rules,
            &format!("Mute {name}"),
            "muted_apps",
            &name,
            c.muted_apps.get(&name) == Some(&true),
        );
    }
    let bar = &c.bar;
    let widgets = section(form, "Bar widgets");
    let placed = [&bar.start, &bar.center, &bar.end]
        .into_iter()
        .flat_map(|items| resolve_section_modules(items, &bar.groups))
        .filter_map(|m| match m {
            ModuleId::Widget(id) if c.widgets.contains_key(&id) => Some(id),
            _ => None,
        })
        .collect::<std::collections::BTreeSet<_>>();
    if placed.is_empty() {
        widgets.append(&text("No custom widgets on the bar.", "cc-toggle-sub"));
    } else {
        widgets.append(&text(
            "Turning a widget off also stops its command.",
            "cc-toggle-sub",
        ));
    }
    for id in placed {
        draft.toggle(
            &widgets,
            &id,
            "widget_visibility",
            &id,
            c.widget_visibility.get(&id) != Some(&false),
        );
    }
}

// Shared across both editors, including a popup closed during a save.
static WRITING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn apply(
    runtime: Handle,
    tx: Sender<UiAction>,
    snapshot: std::sync::Arc<Snapshot>,
    changes: Vec<Change>,
) -> Result<(), &'static str> {
    runtime
        .spawn_blocking(move || snapshot.save(changes))
        .await
        .map_err(|_| "Could not save settings.")??;
    let (reply, rx) = async_channel::bounded(1);
    if tx.send(UiAction::SettingsSaved(reply)).await.is_ok() && rx.recv().await == Ok(true) {
        Ok(())
    } else {
        Err("Saved. Check reload with rustictl doctor.")
    }
}

#[derive(Clone)]
enum Page {
    General(RecentApps),
    Panel,
}

fn load(
    body: &Row,
    footer: &Row,
    runtime: Handle,
    tx: Sender<UiAction>,
    page: Page,
    message: &'static str,
) {
    for container in [body, footer] {
        while let Some(child) = container.first_child() {
            container.remove(&child);
        }
    }
    let status = text("Loading…", "cc-toggle-sub");
    footer.append(&status);
    let form = Row::new(Orientation::Vertical, 8);
    body.append(&form);
    let (body, footer) = (body.downgrade(), footer.downgrade());
    glib::spawn_future_local(async move {
        // Don't read the other editor's old snapshot while its Apply is pending.
        let guard = WRITING.lock().await;
        let result = runtime
            .spawn_blocking(|| Snapshot::open(ConfigPaths::resolve().dir))
            .await
            .unwrap_or(Err("Could not load settings."));
        drop(guard);
        let Some(parent) = footer.upgrade().filter(|_| status.parent().is_some()) else {
            return;
        };
        let snap = match result {
            Ok(s) => s,
            Err(err) => {
                status.set_text(err);
                return;
            }
        };
        let save = Button::with_label("Apply");
        save.add_css_class("cc-toggle");
        save.add_css_class("active");
        save.add_css_class("cc-apply");
        save.set_sensitive(false);
        parent.append(&save);
        let draft = Draft {
            edits: Default::default(),
            apply: save.downgrade(),
        };
        match &page {
            Page::General(recent) => populate(&form, &snap.config, &draft, recent),
            Page::Panel => panel::populate(&form, &snap.config, &draft, &snap.catalog),
        }
        status.set_text(message);
        let snapshot = Rc::new(RefCell::new(Some(std::sync::Arc::new(snap))));
        save.connect_clicked(move |button| {
            let Some(snap) = snapshot.take() else {
                if let (Some(b), Some(f)) = (body.upgrade(), footer.upgrade()) {
                    load(
                        &b,
                        &f,
                        runtime.clone(),
                        tx.clone(),
                        page.clone(),
                        "Settings reloaded.",
                    );
                }
                return;
            };
            let Ok(guard) = WRITING.try_lock() else {
                snapshot.replace(Some(snap));
                status.set_text("Settings busy. Try again.");
                return;
            };
            let retry = button.downgrade();
            button.set_sensitive(false);
            form.set_sensitive(false);
            status.set_text("Saving…");
            let changes = draft
                .edits
                .borrow()
                .clone()
                .into_iter()
                .map(|((s, k), v)| Change(s, k, v))
                .collect();
            let (runtime, tx, status, body, footer) = (
                runtime.clone(),
                tx.clone(),
                status.clone(),
                body.clone(),
                footer.clone(),
            );
            let page = page.clone();
            let snapshot = snapshot.clone();
            let form = form.clone();
            glib::spawn_future_local(async move {
                let result = apply(runtime.clone(), tx.clone(), snap.clone(), changes).await;
                drop(guard);
                if status.parent().is_none() {
                    return;
                }
                match result {
                    Ok(()) => {
                        if let (Some(b), Some(f)) = (body.upgrade(), footer.upgrade()) {
                            load(&b, &f, runtime, tx, page, "Settings applied.");
                        }
                    }
                    Err(err) => {
                        status.set_text(err);
                        status.add_css_class("cc-conflict");
                        if let Some(retry) = retry.upgrade() {
                            if err == store::BUSY {
                                snapshot.replace(Some(snap));
                                form.set_sensitive(true);
                                retry.set_sensitive(true);
                                return;
                            }
                            retry.remove_css_class("cc-apply");
                            retry.add_css_class("cc-reload-draft");
                            retry.set_label("Reload");
                            retry.set_tooltip_text(Some(
                                "Discard this draft and read the saved file",
                            ));
                            retry.set_sensitive(true);
                        }
                    }
                }
            });
        });
    });
}

pub(crate) fn attach(
    link: &Button,
    body: Row,
    footer: Row,
    runtime: Handle,
    tx: Sender<UiAction>,
) -> RecentApps {
    let apps = RecentApps::default();
    let recent = apps.clone();
    link.connect_clicked(move |_| {
        load(
            &body,
            &footer,
            runtime.clone(),
            tx.clone(),
            Page::General(recent.clone()),
            "Back discards unsaved changes.",
        )
    });
    apps
}

pub(crate) fn attach_panel(
    link: &Button,
    body: Row,
    footer: Row,
    runtime: Handle,
    tx: Sender<UiAction>,
) {
    link.connect_clicked(move |_| {
        load(
            &body,
            &footer,
            runtime.clone(),
            tx.clone(),
            Page::Panel,
            "Back discards unsaved changes.",
        )
    });
}

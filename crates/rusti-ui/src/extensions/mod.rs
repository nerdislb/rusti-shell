//! Data-only extensions, with a single registry shared by all surfaces.
mod catalog;
mod tasks;
#[cfg(test)]
mod tests;
mod view;

use crate::{
    bar::{BarWindow, UiAction},
    widget::Hub,
};
use async_channel::Sender;
use catalog::Entry;
pub(crate) use catalog::{Catalog, MAX_PLACED, Source};
use chrono::Local;
use gtk4::{gdk, prelude::WidgetExt};
use rusti_core::{Config, widget::WidgetData};
use tasks::Tasks;
use tokio::runtime::Handle;
pub(crate) use view::Strip;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Card {
    title: String,
    value: String,
    detail: String,
    badge: String,
    icon: &'static str,
    percent: Option<u8>,
}

impl Card {
    fn from_data(title: &str, data: &WidgetData) -> Option<Self> {
        if !data.visible
            || !rusti_core::widget::valid_panel_text(&data.text, 256, false)
            || (data.text.trim().is_empty() && data.percent.is_none())
        {
            return None;
        }
        let value = if data.text.trim().is_empty() {
            format!("{}%", data.percent?)
        } else {
            data.text.clone()
        };
        let detail = data
            .percent
            .filter(|_| !data.text.trim().is_empty())
            .map(|p| format!("{p}%"))
            .unwrap_or_default();
        Some(Self {
            title: title.into(),
            badge: data
                .percent
                .map(|p| format!("{p}%"))
                .unwrap_or_else(|| value.clone()),
            value,
            detail,
            icon: "view-grid-symbolic",
            percent: data.percent,
        })
    }
}

struct Slot {
    entry: Entry,
    bar: bool,
    desktop: bool,
    last: Option<Card>,
}

#[derive(Default)]
struct Registry {
    slots: Vec<Slot>,
}

impl Registry {
    fn configure(&mut self, catalog: &Catalog, config: &Config) {
        let mut bar = 0;
        let mut desktop = 0;
        let (entries, warning) = catalog.entries(config);
        if warning {
            tracing::warn!("Some extension definitions are unavailable. Check extensions.toml.");
        }
        let mut old = std::mem::take(&mut self.slots);
        for entry in entries {
            let on_bar = entry.on_bar(config) && bar < MAX_PLACED;
            let on_desktop = entry.on_desktop(config) && desktop < MAX_PLACED;
            if !on_bar && !on_desktop {
                continue;
            }
            bar += usize::from(on_bar);
            desktop += usize::from(on_desktop);
            let last = old
                .iter_mut()
                .find(|s| s.entry == entry)
                .and_then(|s| s.last.take());
            self.slots.push(Slot {
                entry,
                bar: on_bar,
                desktop: on_desktop,
                last,
            });
        }
    }

    fn needs_tasks(&self, bar: bool, desktop: bool) -> bool {
        self.slots
            .iter()
            .any(|s| s.entry.source == Source::Tasks && ((s.bar && bar) || (s.desktop && desktop)))
    }

    fn cards(&self, hub: &Hub, count: Option<usize>) -> (Vec<Card>, Vec<Card>) {
        let mut bar = vec![];
        let mut desktop = vec![];
        for slot in &self.slots {
            let entry = &slot.entry;
            let title = entry.title.clone();
            let card = match &entry.source {
                Source::Clock => {
                    let now = Local::now();
                    Some(Card {
                        title,
                        value: now.format("%H:%M").to_string(),
                        detail: now.format("%A, %d %B").to_string(),
                        badge: now.format("%d").to_string(),
                        icon: "alarm-symbolic",
                        percent: None,
                    })
                }
                Source::Tasks => count.map(|n| Card {
                    title,
                    value: match n {
                        0 => "All clear".into(),
                        1 => "1 open task".into(),
                        _ => format!("{n} open tasks"),
                    },
                    detail: String::new(),
                    badge: n.to_string(),
                    icon: "view-list-symbolic",
                    percent: None,
                }),
                Source::Note(text) => Some(Card {
                    title,
                    value: text.clone(),
                    detail: String::new(),
                    badge: text.clone(),
                    icon: "document-edit-symbolic",
                    percent: None,
                }),
                Source::Push => slot.last.clone(),
                Source::Mirror(id) => hub.get(id).and_then(|data| Card::from_data(&title, data)),
            };
            if let Some(card) = card {
                if slot.bar {
                    bar.push(card.clone());
                }
                if slot.desktop {
                    desktop.push(card);
                }
            }
        }
        (bar, desktop)
    }
}

#[derive(Default)]
pub(crate) struct Extensions {
    pub catalog: Catalog,
    registry: Registry,
    tasks: Option<Tasks>,
    generation: u64,
    desktop: view::Desktop,
}

impl Extensions {
    pub fn new(catalog: Catalog) -> Self {
        Self {
            catalog,
            ..Self::default()
        }
    }

    pub fn configure(&mut self, config: &Config) {
        self.registry.configure(&self.catalog, config);
        if !self.registry.slots.iter().any(|s| s.desktop) {
            self.desktop = view::Desktop::default();
        }
    }
    pub fn set_tasks(&mut self, generation: u64, count: Option<usize>) {
        if let Some(tasks) = self.tasks.as_mut().filter(|t| t.generation == generation) {
            tasks.count = count;
        }
    }
    pub fn tick(&self) {
        if let Some(tasks) = &self.tasks {
            tasks.refresh();
        }
    }
    pub fn push(&mut self, id: &str, data: &WidgetData) -> Option<Result<(), &'static str>> {
        let slot = self
            .registry
            .slots
            .iter_mut()
            .find(|s| s.entry.id == id && s.entry.source == Source::Push)?;
        if !rusti_core::widget::valid_panel_text(&data.text, 256, false) {
            return Some(Err("invalid extension text"));
        }
        Some(data.validate().map(|()| {
            slot.last = Card::from_data(&slot.entry.title, data);
        }))
    }
    pub fn sync(
        &mut self,
        allowed: bool,
        bars: &mut [(gdk::Monitor, BarWindow)],
        hub: &Hub,
        runtime: &Handle,
        tx: &Sender<UiAction>,
    ) {
        let bar_visible = allowed
            && !self.registry.slots.is_empty()
            && bars.iter().any(|(_, bar)| bar.window().is_visible());
        let target = if allowed && self.registry.slots.iter().any(|s| s.desktop) {
            self.desktop.target(bars)
        } else {
            None
        };
        // One reader for both surfaces. Drop the monitor and cached count while
        // hidden. A fresh generation ignores late replies from the old reader.
        if !self.registry.needs_tasks(bar_visible, target.is_some()) {
            self.tasks = None;
        } else if self.tasks.is_none() {
            self.generation = self.generation.wrapping_add(1);
            self.tasks = Some(Tasks::new(runtime, tx.clone(), self.generation));
        }
        let (strip, cards) = if bar_visible || target.is_some() {
            self.registry
                .cards(hub, self.tasks.as_ref().and_then(|t| t.count))
        } else {
            (vec![], vec![])
        };
        for (_, bar) in bars.iter_mut() {
            if bar
                .extensions
                .update(if bar_visible { &strip } else { &[] })
            {
                bar.fit_apps_panel();
            }
        }
        self.desktop.update(target.map(|i| &bars[i]), cards);
    }
}

//! A fresh, short-lived overlay per opening. Workers never own GTK objects.
mod agents;
mod backend;
mod clipboard;
mod files;
pub(crate) mod folders;
pub mod model;
pub mod notes;
pub mod providers;
pub mod rotation;
pub mod sources;
mod widgets;
mod workspace;
use crate::{DesktopIndex, bar::UiAction, popup::PopupBackdrop};
use backend::Usage;
use folders::Action;
use gtk4::{
    Application, EventControllerKey, EventControllerScroll, EventControllerScrollFlags, gdk, glib,
    prelude::*,
};
use model::{Item, MODES, Target};
use notes::NoteSearchOutcome;
use providers::{LauncherProvider, WindowSource};
use rusti_core::{
    config::{AgentsConfig, LauncherConfig},
    control::LauncherMode as Mode,
};
use rusti_services::{
    ServiceCommand, SessionAction, agents::AgentList, notifications::NotificationCommand,
};
use rusti_umbriel::{UmbrielClient, Window};
use sources::{AcceptOutcome, SearchCoordinator, SystemAction};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::{Rc, Weak},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::{runtime::Handle, task::AbortHandle};
use widgets::Widgets;

pub(crate) fn folder_state_file() -> PathBuf {
    folders::file()
}

pub(crate) fn load_last_wallpaper() -> Option<PathBuf> {
    Usage::load().last
}

pub(crate) fn next_wallpaper_seq() -> u64 {
    Usage::next_wallpaper_seq()
}

pub(crate) fn record_last_wallpaper_if_latest(path: PathBuf, seq: u64) {
    Usage::record_last_wallpaper_if_latest(path, seq);
}

type Slot = RefCell<Option<Rc<Palette>>>;
type StartHook = Rc<RefCell<Option<Rc<dyn Fn()>>>>;

pub(crate) struct Launcher {
    app: Application,
    backdrop: PopupBackdrop,
    slot: Rc<Slot>,
    activating: Rc<Cell<bool>>,
    runtime: Handle,
    client: Option<UmbrielClient>,
    ui_action_tx: async_channel::Sender<UiAction>,
    on_wallpaper_start: StartHook,
    agents: Rc<RefCell<agents::Source>>,
}
impl Launcher {
    pub fn new(
        app: &Application,
        backdrop: PopupBackdrop,
        runtime: Handle,
        client: Option<UmbrielClient>,
        ui_action_tx: async_channel::Sender<UiAction>,
    ) -> Self {
        let slot = Rc::new(Slot::default());
        let weak = Rc::downgrade(&slot);
        backdrop.register_dismiss(Rc::new(move || {
            let p = weak.upgrade().and_then(|s| s.borrow().clone());
            if let Some(p) = p {
                p.close()
            }
        }));
        Self {
            app: app.clone(),
            backdrop,
            slot,
            activating: Rc::default(),
            runtime,
            client,
            ui_action_tx,
            on_wallpaper_start: Rc::default(),
            agents: Rc::default(),
        }
    }
    pub fn set_agents(&self, config: &AgentsConfig, list: &Arc<AgentList>) {
        self.agents.replace(agents::Source {
            config: config.clone(),
            list: Arc::clone(list),
        });
        self.refresh_agents();
    }
    /// Also called on the minute tick, to keep the ages in an open list current.
    pub fn refresh_agents(&self) {
        let p = self.slot.borrow().clone();
        if let Some(p) = p.filter(|p| p.mode.get() == Mode::Agents) {
            let current = p.selected();
            p.load_agents();
            p.filter(current.as_ref());
        }
    }
    /// Registers a synchronous GTK-thread hook invoked immediately before a manual wallpaper
    /// command starts, so any in-flight periodic rotation tick can be cancelled before spawning.
    pub fn register_wallpaper_start(&self, callback: Rc<dyn Fn()>) {
        *self.on_wallpaper_start.borrow_mut() = Some(callback);
    }
    pub fn mode(&self) -> Option<Mode> {
        self.slot.borrow().as_ref().map(|p| p.mode.get())
    }
    pub fn busy(&self) -> bool {
        self.activating.get()
    }
    pub fn hide(&self) {
        let p = self.slot.borrow().clone();
        if let Some(p) = p {
            p.close()
        }
    }
    pub fn refresh(&self, index: &DesktopIndex, windows: &[Window]) {
        let p = self.slot.borrow().clone();
        if let Some(p) = p {
            let current = p.selected();
            *p.windows.borrow_mut() = WindowSource(windows, index).items();
            if p.mode.get() == Mode::Windows {
                p.filter(current.as_ref());
            }
        }
    }
    pub fn toggle(
        &self,
        mode: Mode,
        mon: &gdk::Monitor,
        index: &DesktopIndex,
        windows: &[Window],
        config: LauncherConfig,
    ) {
        let existing = self.slot.borrow().clone();
        if let Some(p) = existing {
            p.switch(mode, "");
            return;
        }
        let usage = Usage::load();
        let mut apps = index.items();
        for item in &mut apps {
            if let Target::App(id, _) = &item.target {
                item.usage = usage.counts.get(id).copied().unwrap_or_default();
            }
        }
        let emoji = sources::emoji_items();
        let projects = Vec::new();
        let actions = sources::system_action_items();
        let p = Rc::new(Palette {
            ui: Widgets::new(&self.app, mon),
            slot: Rc::downgrade(&self.slot),
            backdrop: self.backdrop.clone(),
            runtime: self.runtime.clone(),
            client: self.client.clone(),
            ui_action_tx: self.ui_action_tx.clone(),
            on_wallpaper_start: Rc::clone(&self.on_wallpaper_start),
            agents: Rc::clone(&self.agents),
            active: RefCell::new(config.clone()),
            browsing: Cell::default(),
            favorites_only: Cell::new(false),
            pinned_only: Cell::new(false),
            logout_armed: Cell::default(),
            category: Cell::default(),
            attention: Cell::default(),
            config,
            usage,
            apps,
            windows: RefCell::new(WindowSource(windows, index).items()),
            emoji,
            projects: RefCell::new(projects),
            actions,
            slow: RefCell::default(),
            mode: Cell::new(mode),
            hits: RefCell::default(),
            cursor: Cell::default(),
            changing: Cell::default(),
            message: Cell::new("No results"),
            partial: Cell::default(),
            search: RefCell::new(SearchCoordinator::new(mode)),
            note_search: Job::default(),
            preview: Job::default(),
            activating: self.activating.clone(),
            feedback: Cell::new(false),
            open: Cell::new(true),
        });
        *self.slot.borrow_mut() = Some(p.clone());
        p.connect();
        p.switch(mode, "");
        self.backdrop.show(Some(mon));
        p.ui.window.present();
        p.ui.entry.grab_focus();
    }
}

// Abort the previous worker, including its child process and any cooperative
// cancellation flag. A completion already posted to GLib can still race with
// cancellation, so also check a generation and open state.
#[derive(Default)]
struct Job {
    pending: RefCell<Option<AbortHandle>>,
    cancel_flag: RefCell<Option<Arc<AtomicBool>>>,
    generation: Cell<u64>,
}
impl Job {
    fn cancel(&self) {
        if let Some(flag) = self.cancel_flag.take() {
            flag.store(true, Ordering::Release);
        }
        if let Some(job) = self.pending.take() {
            job.abort()
        }
        self.generation.set(self.generation.get().wrapping_add(1))
    }
}
impl Drop for Job {
    fn drop(&mut self) {
        self.cancel()
    }
}
struct Palette {
    ui: Widgets,
    slot: Weak<Slot>,
    backdrop: PopupBackdrop,
    runtime: Handle,
    client: Option<UmbrielClient>,
    ui_action_tx: async_channel::Sender<UiAction>,
    on_wallpaper_start: StartHook,
    agents: Rc<RefCell<agents::Source>>,
    config: LauncherConfig,
    active: RefCell<LauncherConfig>,
    browsing: Cell<bool>,
    favorites_only: Cell<bool>,
    pinned_only: Cell<bool>,
    logout_armed: Cell<bool>,
    category: Cell<u8>,
    attention: Cell<bool>,
    usage: Usage,
    apps: Vec<Item>,
    windows: RefCell<Vec<Item>>,
    emoji: Vec<Item>,
    projects: RefCell<Vec<Item>>,
    actions: Vec<Item>,
    slow: RefCell<Vec<Item>>,
    mode: Cell<Mode>,
    hits: RefCell<Vec<usize>>,
    cursor: Cell<usize>,
    changing: Cell<bool>,
    message: Cell<&'static str>,
    /// A search limit was reached, so the list may be missing matches.
    partial: Cell<bool>,
    search: RefCell<SearchCoordinator>,
    note_search: Job,
    preview: Job,
    activating: Rc<Cell<bool>>,
    feedback: Cell<bool>,
    open: Cell<bool>,
}
impl Palette {
    fn work<T: Send + 'static>(
        self: &Rc<Self>,
        which: fn(&Palette) -> &Job,
        task: impl Future<Output = backend::Result<T>> + Send + 'static,
        done: impl FnOnce(&Rc<Self>, backend::Result<T>) + 'static,
    ) {
        self.work_cancellable(which, None, task, done);
    }
    fn work_cancellable<T: Send + 'static>(
        self: &Rc<Self>,
        which: fn(&Palette) -> &Job,
        cancel_flag: Option<Arc<AtomicBool>>,
        task: impl Future<Output = backend::Result<T>> + Send + 'static,
        done: impl FnOnce(&Rc<Self>, backend::Result<T>) + 'static,
    ) {
        if !self.open.get() {
            if let Some(flag) = cancel_flag {
                flag.store(true, Ordering::Release);
            }
            return;
        }
        let job = which(self);
        job.cancel();
        let generation = job.generation.get();
        let worker = self.runtime.spawn(task);
        job.cancel_flag.replace(cancel_flag);
        job.pending.replace(Some(worker.abort_handle()));
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let result = worker.await.unwrap_or(Err("Source unavailable"));
            let Some(p) = weak.upgrade() else { return };
            if !p.open.get() {
                return;
            }
            let job = which(&p);
            if generation == job.generation.get() {
                job.pending.take();
                job.cancel_flag.take();
                done(&p, result)
            }
        });
    }
    fn run_search<T: Send + 'static>(
        self: &Rc<Self>,
        task: impl Future<Output = backend::Result<T>> + Send + 'static,
        done: impl FnOnce(&Rc<Self>, backend::Result<T>) + 'static,
    ) {
        let worker = self.runtime.spawn(task);
        let ticket = self.search.borrow_mut().begin(Some(worker.abort_handle()));
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let result = worker.await.unwrap_or(Err("Source unavailable"));
            let Some(p) = weak.upgrade() else { return };
            if p.search.borrow_mut().accept(ticket) == AcceptOutcome::Accepted {
                done(&p, result);
            }
        });
    }
    fn close(&self) {
        self.logout_armed.set(false);
        self.open.set(false);
        self.note_search.cancel();
        self.search.borrow_mut().dismiss();
        self.preview.cancel();
        self.slow.borrow_mut().clear();
        self.hits.borrow_mut().clear();
        if self.mode.get() == Mode::Clipboard {
            self.ui.clear_preview();
            for row in &self.ui.rows {
                row.update(None, false, false);
            }
        }
        self.ui.text.set_label("");
        if let Some(slot) = self.slot.upgrade() {
            slot.take();
        }
        self.backdrop.dismiss(self.ui.window.clone());
    }
    fn connect(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.ui.esc.connect_clicked(move |_| {
            if let Some(p) = weak.upgrade() {
                p.escape()
            }
        });
        let weak = Rc::downgrade(self);
        self.ui.pin.connect_clicked(move |_| {
            if let Some(p) = weak.upgrade() {
                p.toggle_pin();
            }
        });
        let weak = Rc::downgrade(self);
        self.ui.pinned.connect_clicked(move |_| {
            if let Some(p) = weak.upgrade() {
                p.filter_pins();
            }
        });
        for (button, action) in &self.ui.folders {
            let action = *action;
            let weak = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                if let Some(p) = weak.upgrade() {
                    p.folder_action(action);
                }
            });
        }
        let weak = Rc::downgrade(self);
        self.ui.window.connect_close_request(move |_| {
            if let Some(p) = weak.upgrade() {
                p.close()
            }
            glib::Propagation::Stop
        });
        for ((b, _), mode) in self.ui.tabs.iter().zip(MODES) {
            let weak = Rc::downgrade(self);
            b.connect_clicked(move |_| {
                if let Some(p) = weak.upgrade() {
                    p.switch(mode, "")
                }
            });
        }
        for (i, row) in self.ui.rows.iter().enumerate() {
            let weak = Rc::downgrade(self);
            row.button.connect_clicked(move |_| {
                if let Some(p) = weak.upgrade()
                    && !p.activating.get()
                    && p.offset() + i < p.hits.borrow().len()
                {
                    let next = p.offset() + i;
                    if p.cursor.replace(next) != next {
                        p.render();
                    }
                    p.activate();
                }
            });
        }
        let weak = Rc::downgrade(self);
        self.ui.entry.connect_changed(move |entry| {
            let Some(p) = weak.upgrade() else { return };
            if p.changing.get() || !p.open.get() {
                return;
            }
            p.feedback.set(false);
            p.logout_armed.set(false);
            if p.browsing.get() {
                // A typed path replaces the current list, never a search prefix.
                p.search.borrow_mut().switch_source(Mode::Wallpaper);
                p.slow.borrow_mut().clear();
                p.message.set("Press Enter to open this folder");
                p.filter(None);
                return;
            }
            let q = entry.text();
            if model::prefix(&q).is_some() {
                // set_text is irreversible in GTK; finish the current edit first.
                let weak = Rc::downgrade(&p);
                glib::idle_add_local_once(move || {
                    if let Some(p) = weak.upgrade()
                        && p.open.get()
                        && !p.browsing.get()
                    {
                        let current = p.ui.entry.text();
                        if let Some((mode, rest)) = model::prefix(&current) {
                            p.switch(mode, rest);
                        }
                    }
                });
            } else if p.mode.get() == Mode::Calc {
                p.start_calc_search(&q);
            } else if p.mode.get() == Mode::Notes {
                p.start_note_search(&q);
            } else if p.mode.get() == Mode::Files {
                p.start_file_search(&q);
            } else {
                p.filter(None)
            }
        });
        let keys = EventControllerKey::new();
        keys.set_propagation_phase(gtk4::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, state| {
            let Some(p) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            use gdk::Key;
            let ctrl = state.contains(gdk::ModifierType::CONTROL_MASK);
            if p.mode.get() == Mode::Wallpaper
                && let Some(action) = folders::shortcut(p.browsing.get(), key, ctrl)
                && !p.activating.get()
            {
                p.folder_action(action);
                return glib::Propagation::Stop;
            }
            if ctrl && p.mode.get() == Mode::Files && p.file_key(key) {
                return glib::Propagation::Stop;
            }
            if ctrl {
                match key {
                    key if p.mode.get() == Mode::Projects
                        && key.to_unicode().is_some_and(|c| matches!(c, '1'..='9')) =>
                    {
                        if !p.activating.get()
                            && let Some(target) = p.selected()
                            && let Some(i) = key.to_unicode().and_then(|c| c.to_digit(10))
                        {
                            p.launch_project(&target, Some(i as usize - 1));
                        }
                        return glib::Propagation::Stop;
                    }
                    Key::g | Key::G if p.mode.get() == Mode::Agents => {
                        p.attention.set(!p.attention.get());
                        p.load_agents();
                        p.filter(None);
                        return glib::Propagation::Stop;
                    }
                    Key::g | Key::G if p.mode.get() == Mode::Clipboard => {
                        p.category.set((p.category.get() + 1) % 4);
                        p.filter(None);
                        return glib::Propagation::Stop;
                    }
                    Key::Return | Key::KP_Enter
                        if p.logout_armed.replace(false)
                            && matches!(
                                p.selected(),
                                Some(Target::System(SystemAction::Logout))
                            ) =>
                    {
                        if p.ui_action_tx
                            .try_send(UiAction::Service(ServiceCommand::Session(
                                SessionAction::Logout,
                            )))
                            .is_ok()
                        {
                            p.close();
                        }
                        return glib::Propagation::Stop;
                    }
                    Key::f | Key::F if p.mode.get() == Mode::Clipboard => {
                        p.toggle_pin();
                        return glib::Propagation::Stop;
                    }
                    Key::s | Key::S if p.mode.get() == Mode::Clipboard => {
                        p.filter_pins();
                        return glib::Propagation::Stop;
                    }
                    Key::n | Key::N => {
                        p.step(1);
                        return glib::Propagation::Stop;
                    }
                    Key::p | Key::P => {
                        p.step(-1);
                        return glib::Propagation::Stop;
                    }
                    _ => {}
                }
            }
            match key {
                Key::Escape => p.escape(),
                Key::Return | Key::KP_Enter => p.activate(),
                Key::Down => p.step(1),
                Key::Up => p.step(-1),
                Key::Page_Down => p.step_page(p.ui.rows.len() as isize),
                Key::Page_Up => p.step_page(-(p.ui.rows.len() as isize)),
                Key::Tab | Key::ISO_Left_Tab => {
                    let backwards =
                        key == Key::ISO_Left_Tab || state.contains(gdk::ModifierType::SHIFT_MASK);
                    let len = MODES.len();
                    let next = if backwards {
                        (p.index() + len - 1) % len
                    } else {
                        (p.index() + 1) % len
                    };
                    p.switch(MODES[next], "")
                }
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
        self.ui.window.add_controller(keys);
        let scroll = EventControllerScroll::new(
            EventControllerScrollFlags::VERTICAL | EventControllerScrollFlags::DISCRETE,
        );
        let weak = Rc::downgrade(self);
        scroll.connect_scroll(move |_, _, dy| {
            if let Some(p) = weak.upgrade()
                && dy != 0.0
            {
                p.step(if dy > 0.0 { 1 } else { -1 })
            }
            glib::Propagation::Stop
        });
        self.ui.window.add_controller(scroll);
    }
    fn index(&self) -> usize {
        MODES
            .iter()
            .position(|&m| m == self.mode.get())
            .unwrap_or_default()
    }
    fn escape(self: &Rc<Self>) {
        if self.browsing.get() && !self.activating.get() {
            self.folder_action(Action::Cancel);
        } else {
            self.close();
        }
    }
    fn folder_action(self: &Rc<Self>, action: Action) {
        if self.activating.get() || self.mode.get() != Mode::Wallpaper {
            return;
        }
        match action {
            Action::Browse => {
                let mut dir = self.active.borrow().wallpaper_dir.clone();
                if dir.as_os_str().is_empty() {
                    dir = glib::home_dir();
                }
                self.show(Mode::Wallpaper, &dir.to_string_lossy(), true, None);
                self.ui.entry.select_region(0, -1);
            }
            Action::Cancel => self.switch(Mode::Wallpaper, ""),
            Action::Reset | Action::Use => {
                let choice =
                    (action == Action::Use).then(|| PathBuf::from(self.ui.entry.text().as_str()));
                self.run_action(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            folders::save(&folders::file(), choice.as_deref())
                        })
                        .await
                        .map_err(|_| "Cannot save folder")?
                    },
                    |p| {
                        p.favorites_only.set(false);
                        p.switch(Mode::Wallpaper, "");
                    },
                );
            }
            Action::Favorite => {
                if self.browsing.get() {
                    return;
                }
                let Some(Target::Wallpaper(path)) = self.selected() else {
                    return;
                };
                let keep_target = Target::Wallpaper(path.clone());
                let keep_query = self.ui.entry.text().to_string();
                self.run_action(
                    async move {
                        tokio::task::spawn_blocking(move || {
                            rotation::Favorites::toggle(&rotation::favorites_file(), &path)
                        })
                        .await
                        .map_err(|_| "Cannot save favorites")?
                    },
                    move |p| {
                        p.show(Mode::Wallpaper, &keep_query, false, Some(keep_target));
                    },
                );
            }
            Action::FavoritesOnly => {
                if self.browsing.get() {
                    return;
                }
                self.favorites_only.set(!self.favorites_only.get());
                self.switch(Mode::Wallpaper, "");
            }
        }
    }
    fn switch(self: &Rc<Self>, mode: Mode, query: &str) {
        self.show(mode, query, false, None);
    }
    fn start_note_search(self: &Rc<Self>, query: &str) {
        if !self.open.get() {
            return;
        }
        if self.config.note_dirs.is_empty() {
            self.note_search.cancel();
            self.slow.borrow_mut().clear();
            self.message
                .set("Set launcher.note_dirs in config.toml to enable local note search");
            self.filter(None);
            return;
        }
        self.slow.borrow_mut().clear();
        self.message.set("Searching notes…");
        self.filter(None);

        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let note_dirs = self.config.note_dirs.clone();
        let query_owned = query.to_owned();
        self.work_cancellable(
            |p| &p.note_search,
            Some(cancel),
            async move {
                tokio::task::spawn_blocking(move || {
                    notes::search_notes(&note_dirs, &query_owned, &worker_cancel)
                })
                .await
                .map_err(|_| "Note search unavailable")
            },
            |p, result| {
                match result {
                    Ok(NoteSearchOutcome::Completed { items, .. }) => {
                        let empty = items.is_empty();
                        p.slow.replace(items);
                        p.message.set(if empty {
                            "No matching notes"
                        } else {
                            "No results"
                        });
                    }
                    Ok(NoteSearchOutcome::Disabled) => {
                        p.slow.borrow_mut().clear();
                        p.message.set(
                            "Set launcher.note_dirs in config.toml to enable local note search",
                        );
                    }
                    Ok(NoteSearchOutcome::Unavailable(msg)) | Err(msg) => {
                        p.slow.borrow_mut().clear();
                        p.message.set(msg);
                    }
                    Ok(NoteSearchOutcome::Cancelled) => return,
                }
                p.filter(None);
            },
        );
    }
    fn start_file_search(self: &Rc<Self>, query: &str) {
        if !self.search.borrow().is_open() {
            return;
        }
        // Stop the previous plocate now, not when the next search has started.
        self.search.borrow_mut().switch_source(Mode::Files);
        self.slow.borrow_mut().clear();
        self.partial.set(false);
        let Some(words) = files::words(query) else {
            self.message.set(files::TOO_SHORT);
            self.filter(None);
            return;
        };
        self.message.set("Searching files…");
        self.filter(None);
        self.run_search(
            files::search(
                words,
                self.config.file_dirs.clone(),
                self.config.file_hidden,
            ),
            |p, result| {
                match result {
                    Ok(found) => {
                        p.message.set(if found.partial {
                            "Search took too long · type a longer name"
                        } else {
                            "No matching files"
                        });
                        p.partial.set(found.partial);
                        p.slow.replace(found.items);
                    }
                    Err(err) => p.message.set(err),
                }
                p.filter(None);
            },
        );
    }
    /// Handles the Ctrl shortcuts of the Files source. Returns false to leave the key alone.
    fn file_key(self: &Rc<Self>, key: gdk::Key) -> bool {
        use gdk::Key;
        let copy = match key {
            Key::Return | Key::KP_Enter => false,
            // Copying selected query text stays with the entry.
            Key::c | Key::C if self.ui.entry.selection_bounds().is_none() => true,
            _ => return false,
        };
        if self.activating.get() {
            return true;
        }
        let Some(Target::File(path)) = self.selected() else {
            return true;
        };
        if copy {
            // Only valid UTF-8 paths are listed.
            let target = Target::CopyText(path.to_string_lossy().into_owned());
            let action = backend::execute(target, LauncherConfig::default(), None, false);
            self.run_action(action, |p| p.close());
        } else {
            self.run_action(files::open(path, true), |p| p.close());
        }
        true
    }
    fn start_calc_search(self: &Rc<Self>, query: &str) {
        if !self.search.borrow().is_open() {
            return;
        }
        if query.trim().is_empty() {
            self.search.borrow_mut().switch_source(Mode::Calc);
            self.slow.borrow_mut().clear();
            self.message
                .set("Type an expression or unit conversion (e.g. 12*4, 10 km to mi)");
            self.filter(None);
            return;
        }
        self.slow.borrow_mut().clear();
        self.message.set("Calculating…");
        self.filter(None);
        let query_owned = query.to_owned();
        self.run_search(
            async move {
                tokio::task::spawn_blocking(move || sources::calc_items(&query_owned))
                    .await
                    .map_err(|_| "Calculation unavailable")
            },
            |p, result| {
                match result {
                    Ok(rows) => {
                        let empty = rows.is_empty();
                        p.slow.replace(rows);
                        p.message.set(if empty {
                            "Enter a valid math expression or unit conversion"
                        } else {
                            "No results"
                        });
                    }
                    Err(err) => {
                        p.slow.borrow_mut().clear();
                        p.message.set(err);
                    }
                }
                p.filter(None);
            },
        );
    }
    fn show(self: &Rc<Self>, mode: Mode, query: &str, browsing: bool, keep: Option<Target>) {
        if self.activating.get() || !self.search.borrow().is_open() {
            return;
        }
        self.feedback.set(false);
        self.logout_armed.set(false);
        if mode == Mode::Projects {
            let mut rows = sources::project_items(&self.config.projects);
            rows.extend(workspace::presets());
            self.projects.replace(rows);
        }
        if mode != Mode::Agents {
            self.attention.set(false);
        }
        if mode != Mode::Clipboard {
            self.category.set(0);
            self.pinned_only.set(false);
        }
        self.partial.set(false);
        self.mode.set(mode);
        self.browsing.set(browsing);
        let favorites_only = mode == Mode::Wallpaper && !browsing && self.favorites_only.get();
        self.changing.set(true);
        self.ui.source(self.index(), browsing, favorites_only);
        self.ui
            .entry
            .set_max_length(if browsing { 4097 } else { 256 });
        self.ui.entry.set_text(query);
        self.ui.entry.set_position(-1);
        self.changing.set(false);
        self.note_search.cancel();
        self.search.borrow_mut().switch_source(mode);
        self.slow.borrow_mut().clear();
        self.message.set(
            if mode == Mode::Projects && self.projects.borrow().is_empty() {
                "Add a workspace in Rusti Desk → Projects"
            } else {
                "No results"
            },
        );
        if mode == Mode::Agents {
            self.load_agents();
        }
        if mode == Mode::Wallpaper && !browsing {
            self.active.borrow_mut().wallpaper_dir.clear();
        }
        if mode == Mode::Calc {
            self.start_calc_search(query);
            return;
        }
        if mode == Mode::Notes {
            self.start_note_search(query);
            return;
        }
        if mode == Mode::Files {
            self.start_file_search(query);
            return;
        }
        if matches!(mode, Mode::Clipboard | Mode::Wallpaper) {
            self.message.set("Loading…");
            let browse = browsing.then(|| PathBuf::from(query));
            self.run_search(
                backend::load(mode, self.config.clone(), browse, favorites_only),
                move |p, result| {
                    match result {
                        Ok((config, rows)) => {
                            if !browsing {
                                p.active.replace(config);
                            }
                            p.slow.replace(rows);
                            p.message.set(
                                if mode == Mode::Clipboard && p.slow.borrow().is_empty() {
                                    "No clipboard history · check cliphist"
                                } else if browsing {
                                    "No subfolders"
                                } else if favorites_only {
                                    "No favorite wallpapers"
                                } else {
                                    "No results"
                                },
                            )
                        }
                        Err(err) => p.message.set(err),
                    }
                    let fallback_last = p.usage.last.clone().map(Target::Wallpaper);
                    p.filter(keep.as_ref().or(fallback_last.as_ref()));
                },
            );
        }
        self.filter(None);
    }
    fn load_agents(&self) {
        let source = self.agents.borrow();
        self.slow.replace(source.items(self.attention.get()));
        self.message.set(source.message());
    }
    fn show_agent(self: &Rc<Self>, address: String) {
        let config = self.agents.borrow().config.clone();
        let ui_action_tx = self.ui_action_tx.clone();
        self.run_action_detached(
            rusti_services::agents::show(config, address),
            async move {
                let _ = ui_action_tx.send(UiAction::FocusAgentWindow).await;
            },
            |p, ()| p.close(),
        );
    }
    fn items<R>(&self, f: impl FnOnce(&[Item]) -> R) -> R {
        match self.mode.get() {
            Mode::Apps => f(&self.apps),
            Mode::Windows => f(&self.windows.borrow()),
            Mode::Emoji => f(&self.emoji),
            Mode::Projects => f(&self.projects.borrow()),
            Mode::Actions => f(&self.actions),
            _ => f(&self.slow.borrow()),
        }
    }
    fn selected(&self) -> Option<Target> {
        let i = *self.hits.borrow().get(self.cursor.get())?;
        self.items(|items| items.get(i).map(|item| item.target.clone()))
    }
    fn filter_pins(self: &Rc<Self>) {
        if self.activating.get() || self.mode.get() != Mode::Clipboard {
            return;
        }
        self.feedback.set(false);
        self.pinned_only.set(!self.pinned_only.get());
        self.filter(self.selected().as_ref());
    }
    fn toggle_pin(self: &Rc<Self>) {
        if self.activating.get() || self.mode.get() != Mode::Clipboard {
            return;
        }
        let (line, pinned) = match self.selected() {
            Some(Target::Clip(line)) => (line, false),
            Some(Target::PinnedClip(line)) => (line, true),
            _ => return,
        };
        let keep = if pinned {
            Target::Clip(line.clone())
        } else {
            Target::PinnedClip(line.clone())
        };
        let query = self.ui.entry.text().to_string();
        self.preview.cancel();
        self.run_action(clipboard::toggle(line, pinned), move |p| {
            p.show(Mode::Clipboard, &query, false, Some(keep))
        });
    }
    fn filter(self: &Rc<Self>, keep: Option<&Target>) {
        self.items(|rows| {
            let mut hits = if self.browsing.get()
                || matches!(self.mode.get(), Mode::Calc | Mode::Notes | Mode::Files)
            {
                (0..rows.len()).collect()
            } else {
                model::matches(rows, &self.ui.entry.text())
            };
            if self.mode.get() == Mode::Clipboard && self.category.get() != 0 {
                hits.retain(|&i| match &rows[i].target {
                    Target::Clip(line) | Target::PinnedClip(line) => {
                        clipboard::category(line) == self.category.get()
                    }
                    _ => false,
                });
            }
            if self.pinned_only.get() {
                hits.retain(|&i| matches!(rows[i].target, Target::PinnedClip(_)));
            }
            self.cursor.set(
                keep.and_then(|t| hits.iter().position(|&i| rows[i].target == *t))
                    .unwrap_or_default(),
            );
            self.hits.replace(hits);
        });
        self.render();
    }
    fn offset(&self) -> usize {
        let len = self.ui.rows.len();
        self.cursor.get() / len * len
    }
    fn step(self: &Rc<Self>, delta: isize) {
        self.move_cursor(delta, true);
    }
    fn step_page(self: &Rc<Self>, delta: isize) {
        self.move_cursor(delta, false);
    }
    fn move_cursor(self: &Rc<Self>, delta: isize, wrap: bool) {
        self.logout_armed.set(false);
        self.feedback.set(false);
        let n = self.hits.borrow().len();
        if n > 0 && !self.activating.get() {
            self.feedback.set(false);
            let next = model::step_cursor(self.cursor.get(), n, delta, wrap);
            self.cursor.set(next);
            self.render();
        }
    }
    fn render(self: &Rc<Self>) {
        let hits = self.hits.borrow();
        let cursor = self.cursor.get();
        let favorites_only =
            self.mode.get() == Mode::Wallpaper && !self.browsing.get() && self.favorites_only.get();
        let split = !self.browsing.get()
            && matches!(
                self.mode.get(),
                Mode::Wallpaper | Mode::Clipboard | Mode::Notes
            )
            && !hits.is_empty();
        self.ui.preview.set_visible(split);
        self.ui.empty.set_visible(hits.is_empty());
        self.ui.empty.set_label(
            if self.pinned_only.get() && self.message.get() == "No results" {
                "No matching pins"
            } else {
                self.message.get()
            },
        );
        if !self.feedback.get() {
            let (status, has_dir_tooltip) = {
                let mut status = format!(
                    "{} / {}",
                    if hits.is_empty() { 0 } else { cursor + 1 },
                    hits.len()
                );
                if self.mode.get() == Mode::Clipboard {
                    status.push_str(
                        [
                            " · All · Ctrl+G",
                            " · Text · Ctrl+G",
                            " · Links · Ctrl+G",
                            " · Images · Ctrl+G",
                        ][self.category.get() as usize],
                    );
                }
                if self.mode.get() == Mode::Agents {
                    status.push_str(if self.attention.get() {
                        " · Attention · Ctrl+G"
                    } else {
                        " · All · Ctrl+G"
                    });
                }
                if self.mode.get() == Mode::Projects
                    && let Some(Target::Project { apps, .. }) = self.selected()
                {
                    if apps.is_empty() {
                        status.push_str(" · Reopen · Ctrl+1");
                    } else {
                        status.push_str(&format!(" · Reopen app · Ctrl+1–{}", apps.len() + 1));
                    }
                }
                if self.partial.get() {
                    status.push_str(" · partial");
                }
                let dir = &self.active.borrow().wallpaper_dir;
                let has_dir = self.mode.get() == Mode::Wallpaper
                    && !self.browsing.get()
                    && !dir.as_os_str().is_empty();
                if favorites_only {
                    status.push_str(" · Favorites");
                } else if has_dir {
                    status.push_str(" · ");
                    status.push_str(&dir.to_string_lossy());
                }
                (status, has_dir || favorites_only)
            };
            self.ui
                .status
                .set_tooltip_text(has_dir_tooltip.then_some(status.as_str()));
            self.ui.status.set_label(&status);
        }
        self.preview.cancel();
        if !split || self.mode.get() != Mode::Wallpaper {
            self.ui.clear_preview();
        }
        self.ui.text.set_label("");
        let preview_payload = self.items(|items| {
            for (i, row) in self.ui.rows.iter().enumerate() {
                let idx = self.offset() + i;
                row.update(hits.get(idx).map(|&j| &items[j]), idx == cursor, split);
            }
            if !split {
                return None;
            }
            let item = &items[hits[cursor]];
            let label = if matches!(&item.target, Target::Note { .. }) && !item.detail.is_empty() {
                format!("{}\n\n{}", item.name, item.detail)
            } else {
                item.name.clone()
            };
            let wallpaper_path = match &item.target {
                Target::Wallpaper(path) => Some(path.clone()),
                _ => None,
            };
            Some((label, wallpaper_path))
        });
        drop(hits);
        if self.mode.get() == Mode::Clipboard {
            let selected = self.selected();
            self.ui
                .clip_controls(selected.as_ref(), self.pinned_only.get());
            let pinned = matches!(selected, Some(Target::PinnedClip(_)));
            if let Some(Target::Clip(line) | Target::PinnedClip(line)) = selected
                && clipboard::is_image(&line)
            {
                self.ui.text.set_lines(1);
                self.ui
                    .text
                    .set_label(&preview_payload.map(|(label, _)| label).unwrap_or_default());
                self.work(
                    |p| &p.preview,
                    clipboard::image(line, pinned),
                    |p, result| match result {
                        Ok(texture) => p.ui.show_preview(&texture),
                        Err(_) => {
                            p.ui.clear_preview();
                            p.ui.text.set_label("Preview unavailable");
                        }
                    },
                );
                return;
            }
        }
        if let Some((label, wallpaper_path)) = preview_payload {
            self.ui.text.set_label(&label);
            if let Some(path) = wallpaper_path {
                self.ui.text.set_lines(1);
                let dir = self.active.borrow().wallpaper_dir.clone();
                self.work(
                    |p| &p.preview,
                    backend::thumbnail(dir, path, favorites_only),
                    |p, bytes| {
                        if let Some(texture) = bytes.ok().and_then(|b| {
                            gdk::Texture::from_bytes(&glib::Bytes::from_owned(b)).ok()
                        }) {
                            p.ui.show_preview(&texture);
                        } else {
                            p.ui.clear_preview();
                            p.ui.text.set_label("Preview unavailable")
                        }
                    },
                );
            } else {
                self.ui.text.set_lines(8);
            }
        }
    }
    fn launch_project(self: &Rc<Self>, target: &Target, index: Option<usize>) {
        if let Target::Project {
            path,
            command,
            workspace,
            apps,
        } = target
        {
            let mut commands = vec![command.clone()];
            commands.extend_from_slice(apps);
            if let Some(i) = index {
                let Some(command) = commands.get(i) else {
                    return;
                };
                commands = vec![command.clone()];
            }
            self.run_action_detached(
                workspace::open(
                    path.clone(),
                    commands,
                    workspace.clone(),
                    self.client.clone(),
                    index.is_some(),
                ),
                async {},
                |p, problem| match problem {
                    None => p.close(),
                    Some(text) => {
                        p.feedback.set(true);
                        p.ui.status.set_label(&text);
                        p.ui.status.set_tooltip_text(Some(&text));
                    }
                },
            );
        }
    }
    fn activate(self: &Rc<Self>) {
        if self.activating.get() {
            return;
        }
        if self.browsing.get() {
            if let Some(Target::Folder(dir)) = self.selected() {
                self.show(Mode::Wallpaper, &dir.to_string_lossy(), true, None);
            } else {
                self.show(Mode::Wallpaper, &self.ui.entry.text(), true, None);
            }
            return;
        }
        let Some(target) = self.selected() else {
            return;
        };
        if let Target::System(sys_action) = target {
            let ui_action = match sys_action {
                SystemAction::Lock => {
                    UiAction::Service(ServiceCommand::Session(SessionAction::Lock))
                }
                SystemAction::Suspend => {
                    UiAction::Service(ServiceCommand::Session(SessionAction::Suspend))
                }
                SystemAction::Logout => {
                    if !self.logout_armed.replace(true) {
                        let weak = Rc::downgrade(self);
                        glib::timeout_add_local_once(
                            std::time::Duration::from_secs(5),
                            move || {
                                if let Some(p) = weak.upgrade()
                                    && p.logout_armed.replace(false)
                                {
                                    p.feedback.set(false);
                                    p.render();
                                }
                            },
                        );
                    }
                    self.feedback.set(true);
                    self.ui
                        .status
                        .set_label("Log out? Ctrl+Enter to confirm · Esc to cancel");
                    return;
                }
                SystemAction::ToggleDnd => UiAction::Notification(NotificationCommand::ToggleDnd),
                SystemAction::ToggleCaffeine => UiAction::Service(ServiceCommand::ToggleCaffeine),
                SystemAction::ToggleLidAwake => UiAction::Service(ServiceCommand::ToggleLidAwake),
                SystemAction::ToggleControlCenter => UiAction::ToggleControlCenter,
                SystemAction::Reload => UiAction::ReloadConfig,
            };
            if self.ui_action_tx.try_send(ui_action).is_err() {
                self.feedback.set(true);
                self.ui.status.set_label("Action queue unavailable");
                self.ui
                    .status
                    .set_tooltip_text(Some("Action queue unavailable"));
            } else {
                self.close();
            }
            return;
        }
        if let Target::Agent(address) = target {
            self.show_agent(address);
            return;
        }
        if matches!(&target,Target::Project{workspace,apps,..} if !workspace.is_empty()||!apps.is_empty())
        {
            self.launch_project(&target, None);
            return;
        }
        let favorites_only = self.mode.get() == Mode::Wallpaper && self.favorites_only.get();
        let applied_wallpaper = match &target {
            Target::Wallpaper(path) => {
                // Cancel any in-flight periodic rotation synchronously before spawning the manual command.
                let hook = self.on_wallpaper_start.borrow().clone();
                if let Some(cb) = hook {
                    cb();
                }
                Some(path.clone())
            }
            _ => None,
        };
        let ui_action_tx = self.ui_action_tx.clone();
        self.run_action_detached(
            backend::execute(
                target,
                self.active.borrow().clone(),
                self.client.clone(),
                favorites_only,
            ),
            async move {
                if let Some(path) = applied_wallpaper {
                    let _ = ui_action_tx
                        .send(crate::bar::UiAction::WallpaperApplied(path))
                        .await;
                }
            },
            |p, ()| p.close(),
        );
    }
    fn run_action<T: Send + 'static>(
        self: &Rc<Self>,
        action: impl Future<Output = backend::Result<T>> + Send + 'static,
        success: impl FnOnce(&Rc<Self>) + 'static,
    ) {
        self.run_action_detached(action, async {}, |p, _| success(p));
    }
    fn run_action_detached<T: Send + 'static>(
        self: &Rc<Self>,
        action: impl Future<Output = backend::Result<T>> + Send + 'static,
        on_ok: impl Future<Output = ()> + 'static,
        success: impl FnOnce(&Rc<Self>, T) + 'static,
    ) {
        self.feedback.set(true);
        self.ui.status.set_label("Working…");
        self.ui.status.set_tooltip_text(None);
        self.ui.entry.set_editable(false);
        // Unlike a speculative preview, an accepted action must outlive dismissal.
        // Serialize across opens so an older action cannot overwrite newer usage.
        let activating = self.activating.clone();
        activating.set(true);
        let worker = self.runtime.spawn(action);
        let weak = Rc::downgrade(self);
        glib::MainContext::default().spawn_local(async move {
            let result = worker.await.unwrap_or(Err("Action unavailable"));
            activating.set(false);
            if result.is_ok() {
                on_ok.await;
            }
            let Some(p) = weak.upgrade() else { return };
            p.ui.entry.set_editable(true);
            match result {
                Ok(value) => success(&p, value),
                Err(err) => {
                    p.feedback.set(true);
                    p.ui.status.set_label(err);
                    p.ui.status.set_tooltip_text(Some(err));
                }
            }
        });
    }
}

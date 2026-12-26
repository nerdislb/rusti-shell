//! Screenshots and screen recordings: request routing, the result card and the recording state.
//! Idle, this holds no window, process, timer or image.
mod card;
mod service;

pub(crate) use service::finish_pending;

use crate::bar::UiAction;
use card::Card;
use chrono::Local;
use gtk4::prelude::*;
use gtk4::{Application, ApplicationWindow, gdk, gio, glib};
use rusti_core::{config::CaptureConfig, control::CaptureAction};
use service::{Recorded, Region, Shot, Target};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    time::{Duration, Instant},
};
use tokio::{runtime::Handle, sync::oneshot};

const MINUTE: Duration = Duration::from_secs(60);

/// What the bar shows while a recorder process exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recording {
    Running { minutes: u64 },
    Saving,
}

#[derive(Clone)]
pub(crate) struct Capture(Rc<Inner>);

struct Inner {
    app: Application,
    previews: Rc<crate::dock::previews::Previews>,
    runtime: Handle,
    actions: async_channel::Sender<UiAction>,
    card: RefCell<Option<Rc<Card>>>,
    /// The latest recording result, waiting for a capture or another card to finish.
    pending: RefCell<Option<Rc<Card>>>,
    /// A selection or screenshot is in progress, so no card may be on the screen.
    capturing: Cell<bool>,
    recorder: RefCell<Option<Recorder>>,
}

struct Recorder {
    /// Taken by the stop request. Dropping it also stops the recorder.
    stop: Option<oneshot::Sender<()>>,
    since: Instant,
    timer: Option<glib::SourceId>,
}

impl Drop for Recorder {
    fn drop(&mut self) {
        if let Some(timer) = self.timer.take() {
            timer.remove();
        }
    }
}

/// Settings and display at the time of the request.
struct Job {
    config: CaptureConfig,
    monitor: Option<gdk::Monitor>,
    stamp: String,
}

enum Outcome {
    Shot(Shot),
    Recorded(Recorded),
    Problem(String),
}

impl Capture {
    pub(crate) fn new(
        app: &Application,
        runtime: Handle,
        actions: async_channel::Sender<UiAction>,
        previews: Rc<crate::dock::previews::Previews>,
    ) -> Self {
        runtime.spawn_blocking(service::remove_stale);
        Self(Rc::new(Inner {
            app: app.clone(),
            previews,
            runtime,
            actions,
            card: RefCell::default(),
            pending: RefCell::default(),
            capturing: Cell::default(),
            recorder: RefCell::default(),
        }))
    }

    /// Accepts a request. The result appears on the card, not in the reply.
    pub(crate) fn request(
        &self,
        action: CaptureAction,
        config: &CaptureConfig,
        monitor: Option<gdk::Monitor>,
    ) -> Result<(), String> {
        let record = match action {
            CaptureAction::RecordStop => return self.stop(),
            CaptureAction::RecordRegion | CaptureAction::RecordScreen => true,
            CaptureAction::Region | CaptureAction::Screen => false,
        };
        if record && self.0.recorder.borrow().is_some() {
            return self.stop();
        }
        if self.0.capturing.get() {
            return Err("a capture is already in progress".into());
        }
        let region = matches!(action, CaptureAction::Region | CaptureAction::RecordRegion);
        let needed: &[&str] = if record {
            &[service::RECORDER]
        } else {
            &["grim", "wl-copy"]
        };
        let missing = needed
            .iter()
            .chain(region.then_some(&"slurp"))
            .find(|program| !service::installed(program));
        let output = monitor
            .as_ref()
            .and_then(gdk::Monitor::connector)
            .map(String::from);
        let job = Job {
            config: config.clone(),
            monitor,
            stamp: Local::now().format("%Y-%m-%d_%H-%M-%S").to_string(),
        };
        if let Some(program) = missing {
            let message = format!("{program} is not installed");
            self.0.present(Outcome::Problem(message.clone()), job);
            return Err(message);
        }
        let inner = Rc::clone(&self.0);
        if !record {
            inner.capturing.set(true);
            glib::spawn_future_local(async move { inner.shoot(region, job).await });
        } else if region {
            inner.capturing.set(true);
            glib::spawn_future_local(async move { inner.record_region(job).await });
        } else {
            let output = output.ok_or("no active display to record")?;
            // Set now: a second request may be handled before the future runs.
            let stopped = inner.begin();
            glib::spawn_future_local(async move {
                inner.record(Target::Output(output), job, stopped).await;
            });
        }
        Ok(())
    }

    pub(crate) fn stop(&self) -> Result<(), String> {
        {
            let mut recorder = self.0.recorder.borrow_mut();
            let Some(recorder) = recorder.as_mut() else {
                return Err("no recording is running".into());
            };
            let Some(stop) = recorder.stop.take() else {
                return Err("the recording is already being saved".into());
            };
            let _ = stop.send(());
            if let Some(timer) = recorder.timer.take() {
                timer.remove();
            }
        }
        self.0.notify();
        Ok(())
    }

    pub(crate) fn in_progress(&self) -> bool {
        self.0.capturing.get() || self.0.recorder.borrow().is_some()
    }

    pub(crate) fn recording(&self) -> Option<Recording> {
        self.0.recorder.borrow().as_ref().map(|recorder| {
            if recorder.stop.is_some() {
                Recording::Running {
                    minutes: recorder.since.elapsed().as_secs() / 60,
                }
            } else {
                Recording::Saving
            }
        })
    }

    /// Removes the card with its unsaved image and requests the recorder to finish.
    pub(crate) fn shutdown(&self) {
        if let Some(card) = self.0.card.take() {
            // A pending local future can keep the card itself alive until the process exits.
            card.image.take();
        }
        self.0.pending.take();
        self.0.recorder.take();
    }
}

impl Inner {
    fn notify(&self) {
        let actions = self.actions.clone();
        glib::spawn_future_local(async move {
            let _ = actions.send(UiAction::RecordingChanged).await;
        });
    }

    fn close(self: &Rc<Self>, card: &Rc<Card>) {
        if card.is_closing() {
            return;
        }
        // An action on a card that was postponed meanwhile has finished.
        let is_card = |current: &mut Rc<Card>| Rc::ptr_eq(current, card);
        if self.pending.borrow_mut().take_if(is_card).is_some() {
            return;
        }
        let card = Rc::clone(card);
        let inner = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            card.leave().await;
            if let Some(inner) = inner.upgrade() {
                // A newer card may have replaced this one during the fade.
                let _ = inner
                    .card
                    .borrow_mut()
                    .take_if(|current| Rc::ptr_eq(current, &card));
                inner.advance();
            }
        });
    }

    /// Shows a postponed recording result as soon as nothing is in its way.
    fn advance(&self) {
        if self.capturing.get() || self.card.borrow().is_some() {
            return;
        }
        if let Some(card) = self.pending.take() {
            self.card.replace(Some(Rc::clone(&card)));
            card.reveal();
        }
    }

    async fn conceal(&self) {
        let card = self.card.borrow().clone();
        if let Some(card) = card {
            card.conceal().await;
        }
    }

    /// The capture was cancelled: bring back the card it had hidden.
    fn resume(&self) {
        self.capturing.set(false);
        self.notify();
        if let Some(card) = self.card.borrow().as_ref() {
            card.reveal();
        }
        self.advance();
    }

    async fn select(&self) -> Result<Option<Region>, &'static str> {
        self.runtime
            .spawn(service::select())
            .await
            .unwrap_or(Ok(None))
    }

    async fn shoot(self: Rc<Self>, region: bool, job: Job) {
        self.conceal().await;
        let region = if region {
            match self.select().await {
                Ok(Some(region)) => Some(region),
                Ok(None) => return self.resume(),
                Err(message) => return self.finish(Outcome::Problem(message.into()), job),
            }
        } else {
            None
        };
        let size = if job.config.card_timeout_ms == 0 {
            0
        } else {
            card::thumbnail_size(job.monitor.as_ref())
        };
        let outcome = match self.runtime.spawn(service::shoot(region, size)).await {
            Ok(Ok(shot)) => Outcome::Shot(shot),
            Ok(Err(message)) => Outcome::Problem(message.into()),
            Err(_) => Outcome::Problem("The screenshot could not be taken".into()),
        };
        self.finish(outcome, job);
    }

    fn finish(self: &Rc<Self>, outcome: Outcome, job: Job) {
        self.capturing.set(false);
        self.notify();
        self.present(outcome, job);
    }

    async fn record_region(self: Rc<Self>, job: Job) {
        self.conceal().await;
        match self.select().await {
            Ok(Some(region)) => {
                self.capturing.set(false);
                let stopped = self.begin();
                self.record(Target::Region(region), job, stopped).await;
            }
            Ok(None) => self.resume(),
            Err(message) => self.finish(Outcome::Problem(message.into()), job),
        }
    }

    fn begin(self: &Rc<Self>) -> oneshot::Receiver<()> {
        // Do not wait for the asynchronous status update to blank a visible preview.
        self.previews.set_allowed(false);
        let (stop, stopped) = oneshot::channel();
        let weak = Rc::downgrade(self);
        let timer = glib::timeout_add_local(MINUTE, move || {
            let Some(inner) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            inner.notify();
            glib::ControlFlow::Continue
        });
        self.recorder.replace(Some(Recorder {
            stop: Some(stop),
            since: Instant::now(),
            timer: Some(timer),
        }));
        self.notify();
        stopped
    }

    async fn record(self: Rc<Self>, target: Target, job: Job, stopped: oneshot::Receiver<()>) {
        // Older cards must not end up in the video.
        self.pending.take();
        let older = self.card.take();
        if let Some(older) = older {
            older.image.take();
            older.conceal().await;
        }
        let dir = service::folder(
            &job.config.recording_dir,
            glib::UserDirectory::Videos,
            "Recordings",
        );
        let recorded = self
            .runtime
            .spawn(service::record(
                target,
                job.config.audio,
                dir,
                job.stamp.clone(),
                stopped,
            ))
            .await
            .unwrap_or(Recorded::Failed("The recording failed"));
        self.recorder.take();
        self.notify();
        self.present(Outcome::Recorded(recorded), job);
    }

    fn present(self: &Rc<Self>, outcome: Outcome, job: Job) {
        let (icon, status) = match &outcome {
            Outcome::Shot(shot) if shot.copied => ("edit-copy-symbolic", "Copied to clipboard"),
            Outcome::Shot(_) => ("dialog-warning-symbolic", "Clipboard unavailable"),
            Outcome::Recorded(Recorded::Saved(_)) => ("media-record-symbolic", "Recording saved"),
            Outcome::Recorded(Recorded::Incomplete(_)) => (
                "dialog-warning-symbolic",
                "The recording ended early and may be incomplete",
            ),
            Outcome::Recorded(Recorded::Failed(message)) => ("dialog-warning-symbolic", *message),
            Outcome::Problem(message) => ("dialog-warning-symbolic", message.as_str()),
        };
        let problem = icon == "dialog-warning-symbolic";
        if problem {
            tracing::warn!(reason = status, "capture problem");
        }
        if job.config.card_timeout_ms == 0 {
            return self.advance();
        }
        let recording = matches!(outcome, Outcome::Recorded(_));
        let weak = Rc::downgrade(self);
        let card = Card::new(
            &self.app,
            job.monitor.as_ref(),
            Duration::from_millis(job.config.card_timeout_ms),
            icon,
            status,
            recording,
            move |card| {
                if let Some(inner) = weak.upgrade() {
                    inner.close(card);
                }
            },
        );
        if problem {
            card.mark_problem();
        }
        match outcome {
            Outcome::Shot(shot) => self.offer_shot(&card, shot, &job),
            Outcome::Recorded(Recorded::Saved(path) | Recorded::Incomplete(path)) => {
                card.saved.replace(Some(path));
                card.add_action("Show in folder", show_in_folder);
            }
            Outcome::Recorded(Recorded::Failed(_)) | Outcome::Problem(_) => {}
        }
        if recording {
            self.pending.replace(Some(card));
            return self.advance();
        }
        let older = self.card.replace(Some(Rc::clone(&card)));
        if let Some(older) = older.filter(|older| older.recording && !older.is_closing()) {
            older.hide();
            self.pending.borrow_mut().get_or_insert(older);
        }
        if !self.capturing.get() {
            card.reveal();
        }
    }

    fn offer_shot(&self, card: &Rc<Card>, shot: Shot, job: &Job) {
        let texture = shot
            .thumbnail
            .and_then(|png| gdk::Texture::from_bytes(&glib::Bytes::from_owned(png)).ok());
        if let Some(texture) = texture {
            card.set_thumbnail(&texture, job.monitor.as_ref());
        }
        card.image.replace(Some(shot.image));
        let runtime = self.runtime.clone();
        let folder = service::folder(
            &job.config.screenshot_dir,
            glib::UserDirectory::Pictures,
            "Screenshots",
        );
        let (dir, stamp) = (folder.clone(), job.stamp.clone());
        card.add_action("Save", move |card| {
            if card.saved.borrow().is_some() {
                show_in_folder(card);
            } else {
                save(&runtime, card, dir.clone(), stamp.clone());
            }
        });
        let configured = |argv: &[String]| argv.first().is_some_and(|p| service::installed(p));
        if configured(&job.config.editor) {
            let runtime = self.runtime.clone();
            let argv = job.config.editor.clone();
            let stamp = job.stamp.clone();
            card.add_action("Edit", move |card| {
                edit(&runtime, card, argv.clone(), folder.clone(), stamp.clone());
            });
        }
        if configured(&job.config.ocr) {
            let runtime = self.runtime.clone();
            let argv = job.config.ocr.clone();
            card.add_action("Copy text", move |card| {
                copy_text(&runtime, card, argv.clone());
            });
        }
    }
}

// The local futures below never own the image: only the card and runtime tasks do, and
// both let go of it on shutdown.

const SAVE_FAILED: &str = "The screenshot could not be saved";

fn save(runtime: &Handle, card: &Rc<Card>, dir: PathBuf, stamp: String) {
    let Some(image) = card.image.borrow().clone() else {
        return;
    };
    card.begin("Saving…");
    let task = runtime.spawn_blocking(move || service::save(image.path(), &dir, &stamp));
    let card = Rc::downgrade(card);
    glib::spawn_future_local(async move {
        let result = task.await;
        let Some(card) = card.upgrade() else { return };
        if let Ok(Ok(path)) = result {
            card.mark_saved(path);
            card.end("Saved");
        } else {
            tracing::warn!("saving a screenshot failed");
            card.end(SAVE_FAILED);
        }
    });
}

/// Saves first. Editors write in place, and may outlive this process or pass the path to
/// an instance that is already running.
fn edit(runtime: &Handle, card: &Rc<Card>, argv: Vec<String>, dir: PathBuf, stamp: String) {
    let saved = card.saved.borrow().clone();
    let unsaved = card.image.borrow().clone();
    if saved.is_none() && unsaved.is_none() {
        return;
    }
    card.begin("Opening editor…");
    let save = saved.is_none().then(|| {
        runtime.spawn_blocking(move || {
            unsaved.and_then(|image| service::save(image.path(), &dir, &stamp).ok())
        })
    });
    let runtime = runtime.clone();
    let card = Rc::downgrade(card);
    glib::spawn_future_local(async move {
        let path = match save {
            Some(save) => save.await.ok().flatten(),
            None => saved,
        };
        let Some(path) = path else {
            tracing::warn!("saving a screenshot failed");
            if let Some(card) = card.upgrade() {
                card.end(SAVE_FAILED);
            }
            return;
        };
        if let Some(card) = card.upgrade() {
            card.mark_saved(path.clone());
        }
        let result = runtime.spawn(service::edit(argv, path)).await;
        let Some(card) = card.upgrade() else { return };
        match result {
            Ok(Ok(())) => card.dismiss(),
            Ok(Err(message)) => card.end(message),
            Err(_) => card.end("The editor could not be started"),
        }
    });
}

fn copy_text(runtime: &Handle, card: &Rc<Card>, argv: Vec<String>) {
    let Some(image) = card.image.borrow().clone() else {
        return;
    };
    card.begin("Reading text…");
    let task = runtime.spawn(service::copy_text(argv, image));
    let card = Rc::downgrade(card);
    glib::spawn_future_local(async move {
        let result = task.await;
        let Some(card) = card.upgrade() else { return };
        card.end(match result {
            Ok(Ok(true)) => "Text copied to clipboard",
            Ok(Ok(false)) => "No text found",
            Ok(Err(message)) => message,
            Err(_) => "Text recognition failed",
        });
    });
}

fn show_in_folder(card: &Rc<Card>) {
    let Some(path) = card.saved.borrow().clone() else {
        return;
    };
    card.begin("Opening folder…");
    let card = Rc::downgrade(card);
    glib::spawn_future_local(async move {
        let launcher = gtk4::FileLauncher::new(Some(&gio::File::for_path(path)));
        let result = launcher
            .open_containing_folder_future(None::<&ApplicationWindow>)
            .await;
        let Some(card) = card.upgrade() else { return };
        if result.is_ok() {
            card.dismiss();
        } else {
            card.end("The folder could not be opened");
        }
    });
}

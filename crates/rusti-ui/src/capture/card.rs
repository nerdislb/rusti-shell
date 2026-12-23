//! One small result card. It takes no keyboard focus and owns no image data beyond a thumbnail.
use gtk4::prelude::*;
use gtk4::{
    Align, Application, ApplicationWindow, Box as GtkBox, Button, ContentFit,
    EventControllerMotion, Image, Label, Orientation, Picture, gdk, glib, pango,
};
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};
use tempfile::NamedTempFile;

const WIDTH: i32 = 272;
const MAX_HEIGHT: i32 = 170;
const MARGIN: i32 = 16;
/// Leaves time to come back after the pointer slipped off a nearly expired card.
const MIN_LEFT: Duration = Duration::from_secs(1);
/// A blanked display sends no frame callbacks.
const FRAME_LIMIT: Duration = Duration::from_millis(100);

type Close = Box<dyn Fn(&Rc<Card>)>;

pub(super) struct Card {
    window: ApplicationWindow,
    root: GtkBox,
    status: Label,
    actions: GtkBox,
    limit: Duration,
    left: Cell<Duration>,
    timer: RefCell<Option<(glib::SourceId, Instant)>>,
    hovered: Cell<bool>,
    busy: Cell<bool>,
    closing: Cell<bool>,
    close: Close,
    /// Shows the result of a recording, which other cards postpone but never discard.
    pub recording: bool,
    /// The private screenshot. Taken, and thereby deleted, when the card goes away.
    pub image: RefCell<Option<Arc<NamedTempFile>>>,
    /// Set once the capture exists outside the private runtime folder.
    pub saved: RefCell<Option<PathBuf>>,
}

fn scale(monitor: Option<&gdk::Monitor>) -> i32 {
    monitor.map_or(1, gdk::Monitor::scale_factor).clamp(1, 3)
}

/// Longest thumbnail edge in device pixels.
pub(super) fn thumbnail_size(monitor: Option<&gdk::Monitor>) -> i32 {
    WIDTH * scale(monitor)
}

impl Card {
    pub fn new(
        app: &Application,
        monitor: Option<&gdk::Monitor>,
        limit: Duration,
        icon: &str,
        status: &str,
        recording: bool,
        close: impl Fn(&Rc<Self>) + 'static,
    ) -> Rc<Self> {
        let window = ApplicationWindow::builder()
            .application(app)
            .decorated(false)
            .resizable(false)
            .build();
        window.add_css_class("rusti-capture");
        window.set_focusable(false);
        if gtk4_layer_shell::is_supported() {
            window.init_layer_shell();
            window.set_namespace(Some("rusti-capture"));
            window.set_layer(Layer::Overlay);
            window.set_keyboard_mode(KeyboardMode::None);
            for edge in [Edge::Bottom, Edge::Right] {
                window.set_anchor(edge, true);
                window.set_margin(edge, MARGIN);
            }
            // The display may have been unplugged during a long recording.
            window.set_monitor(monitor.filter(|monitor| monitor.is_valid()));
        }

        let root = GtkBox::new(Orientation::Vertical, 9);
        root.add_css_class("capture-card");
        let header = GtkBox::new(Orientation::Horizontal, 8);
        let image = Image::from_icon_name(icon);
        image.set_pixel_size(16);
        image.add_css_class("capture-icon");
        header.append(&image);
        let status = Label::new(Some(status));
        status.add_css_class("capture-status");
        status.set_xalign(0.0);
        status.set_hexpand(true);
        status.set_wrap(true);
        status.set_wrap_mode(pango::WrapMode::WordChar);
        status.set_max_width_chars(1);
        header.append(&status);
        let dismiss = Button::from_icon_name("window-close-symbolic");
        dismiss.set_tooltip_text(Some("Close"));
        dismiss.add_css_class("capture-close");
        dismiss.set_valign(Align::Start);
        header.append(&dismiss);
        root.append(&header);
        let actions = GtkBox::new(Orientation::Horizontal, 6);
        actions.set_visible(false);
        root.append(&actions);
        root.set_size_request(WIDTH, -1);
        window.set_child(Some(&root));

        let card = Rc::new(Self {
            window,
            root: root.clone(),
            status,
            actions,
            limit,
            left: Cell::new(limit),
            timer: RefCell::default(),
            hovered: Cell::default(),
            busy: Cell::default(),
            closing: Cell::default(),
            close: Box::new(close),
            recording,
            image: RefCell::default(),
            saved: RefCell::default(),
        });
        let weak = Rc::downgrade(&card);
        dismiss.connect_clicked(move |_| {
            if let Some(card) = weak.upgrade() {
                card.dismiss();
            }
        });
        let motion = EventControllerMotion::new();
        let weak = Rc::downgrade(&card);
        motion.connect_enter(move |_, _, _| {
            if let Some(card) = weak.upgrade() {
                card.hovered.set(true);
                card.sync_timer();
            }
        });
        let weak = Rc::downgrade(&card);
        motion.connect_leave(move |_| {
            if let Some(card) = weak.upgrade() {
                card.hovered.set(false);
                card.sync_timer();
            }
        });
        root.add_controller(motion);
        card
    }

    pub fn mark_problem(&self) {
        self.root.add_css_class("problem");
    }

    /// The window has no display yet, so its own scale factor is still unknown.
    pub fn set_thumbnail(&self, texture: &gdk::Texture, monitor: Option<&gdk::Monitor>) {
        let scale = scale(monitor);
        let (width, height) = fit(texture.width() / scale, texture.height() / scale);
        let picture = Picture::for_paintable(texture);
        picture.set_content_fit(ContentFit::Contain);
        picture.set_size_request(width, height);
        picture.set_halign(Align::Center);
        picture.set_overflow(gtk4::Overflow::Hidden);
        picture.add_css_class("capture-thumbnail");
        self.root
            .insert_child_after(&picture, self.root.first_child().as_ref());
    }

    pub fn add_action(self: &Rc<Self>, label: &str, run: impl Fn(&Rc<Self>) + 'static) {
        let button = Button::with_label(label);
        button.set_hexpand(true);
        button.add_css_class("capture-action");
        let weak = Rc::downgrade(self);
        button.connect_clicked(move |_| {
            if let Some(card) = weak.upgrade() {
                run(&card);
            }
        });
        self.actions.append(&button);
        self.actions.set_visible(true);
    }

    /// Save is always the first action. Once done, it leads to the file.
    pub fn mark_saved(&self, path: PathBuf) {
        self.saved.replace(Some(path));
        if let Some(save) = self.actions.first_child().and_downcast::<Button>() {
            save.set_label("Show in folder");
        }
    }

    pub fn dismiss(self: &Rc<Self>) {
        (self.close)(self);
    }

    pub fn is_closing(&self) -> bool {
        self.closing.get()
    }

    /// Makes room for another card at once.
    pub fn hide(&self) {
        self.pause();
        self.window.set_visible(false);
    }

    /// Keeps the card open while an action runs.
    pub fn begin(&self, status: &str) {
        self.status.set_text(status);
        self.actions.set_sensitive(false);
        self.busy.set(true);
        self.pause();
    }

    pub fn end(self: &Rc<Self>, status: &str) {
        self.status.set_text(status);
        self.actions.set_sensitive(true);
        self.busy.set(false);
        self.left.set(self.limit);
        self.sync_timer();
    }

    pub fn reveal(self: &Rc<Self>) {
        self.root.set_opacity(1.0);
        self.hovered.set(false);
        self.left.set(self.limit);
        self.window.set_visible(true);
        self.sync_timer();
    }

    /// Fades out. A capture that starts meanwhile still conceals the card at once.
    pub async fn leave(&self) {
        self.closing.set(true);
        self.image.take();
        self.busy.set(true);
        self.pause();
        let ms = crate::motion::exit_duration();
        if ms > 0 {
            self.root.set_can_target(false);
            self.root.add_css_class("leaving");
            glib::timeout_future(Duration::from_millis(ms.into())).await;
        }
        self.conceal().await;
    }

    /// Takes the card off the screen before anything is captured.
    pub async fn conceal(&self) {
        self.pause();
        if !self.window.is_mapped() {
            self.window.set_visible(false);
            return;
        }
        // Compositors fade out the last frame of a closed surface. Make that frame empty:
        // the first tick paints it, the second one follows once it has been displayed.
        // GTK skips frames without any content, hence the invisible gradient that
        // `.rusti-capture` has as its background.
        self.root.set_opacity(0.0);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let tx = Cell::new(Some(tx));
        let painted = Cell::new(false);
        let tick = self.root.add_tick_callback(move |_, _| {
            if !painted.replace(true) {
                return glib::ControlFlow::Continue;
            }
            if let Some(tx) = tx.take() {
                let _ = tx.send(());
            }
            glib::ControlFlow::Break
        });
        if glib::future_with_timeout(FRAME_LIMIT, rx).await.is_err() {
            tick.remove();
        }
        self.window.set_visible(false);
        // Return only after the compositor has handled the unmap.
        self.root.display().sync();
    }

    fn pause(&self) {
        if let Some((id, since)) = self.timer.take() {
            id.remove();
            let left = self.left.get().saturating_sub(since.elapsed());
            self.left.set(left.max(MIN_LEFT));
        }
    }

    fn sync_timer(self: &Rc<Self>) {
        if self.hovered.get() || self.busy.get() || !self.window.is_visible() {
            self.pause();
        } else if self.timer.borrow().is_none() {
            let weak = Rc::downgrade(self);
            let id = glib::timeout_add_local_once(self.left.get(), move || {
                if let Some(card) = weak.upgrade() {
                    card.timer.take();
                    card.dismiss();
                }
            });
            self.timer.replace(Some((id, Instant::now())));
        }
    }
}

impl Drop for Card {
    fn drop(&mut self) {
        if let Some((id, _)) = self.timer.take() {
            id.remove();
        }
        self.window.destroy();
    }
}

/// Shrinks to the card, never enlarges.
fn fit(width: i32, height: i32) -> (i32, i32) {
    let (width, height) = (width.max(1), height.max(1));
    let scale = (f64::from(WIDTH) / f64::from(width))
        .min(f64::from(MAX_HEIGHT) / f64::from(height))
        .min(1.0);
    let side = |length: i32| ((f64::from(length) * scale).round() as i32).max(1);
    (side(width), side(height))
}

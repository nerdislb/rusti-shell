//! One bottom layer, one frame clock. The exclusive zone never follows a card.
//! Details keep their final allocation while the rounded parent reveals them.
use super::*;
use gtk4::{cairo, graphene, gsk};
use gtk4_layer_shell::KeyboardMode;
use std::cell::Cell;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Kind {
    Apps,
    Spaces,
    Capture,
    Music,
    Quota,
    Monitor,
    Weather,
    System,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct Shape {
    width: f64,
    height: f64,
    reveal: f64,
    native: f64,
    shown: f64,
}

impl Shape {
    const HIDDEN: Self = Self {
        width: 0.,
        height: HEIGHT as f64,
        reveal: 0.,
        native: 0.,
        shown: 0.,
    };

    fn detail_alpha(self) -> f64 {
        // A single handoff, with a small minimum at the switch. Two
        // continuous fades meeting at zero would leave a blank frame.
        if self.native >= 0.40 {
            return 0.;
        }
        ((self.reveal - 0.31) / 0.69)
            .clamp(0., 1.)
            .min(1. - 1.85 * self.native)
    }

    fn panel_alpha(self) -> f64 {
        if self.native < 0.40 {
            0.
        } else {
            0.26 + 0.74 * ((self.native - 0.40) / 0.60).min(1.)
        }
    }

    fn depth(self) -> f64 {
        self.native + self.reveal
    }

    fn frame(self, to: Self, t: f64, q: f64, switching: bool) -> Self {
        if t >= 1. {
            return to;
        }
        let mut frame = self.between(to, q);
        if switching && self.depth() != to.depth() {
            // Width and spacing must still share a clock across the whole
            // strip. Only stagger the two cards' vertical movement.
            let p = if self.depth() > to.depth() {
                ease(t * 1.35, true)
            } else {
                ease((t - 0.10) / 0.90, true)
            };
            let vertical = self.between(to, p);
            frame.height = vertical.height;
            frame.native = vertical.native;
            frame.reveal = vertical.reveal;
        }
        frame
    }

    fn between(self, to: Self, t: f64) -> Self {
        let lerp = |a: f64, b: f64| a + (b - a) * t;
        Self {
            width: lerp(self.width, to.width),
            height: lerp(self.height, to.height),
            reveal: lerp(self.reveal, to.reveal),
            native: lerp(self.native, to.native),
            shown: lerp(self.shown, to.shown),
        }
    }
}

// On a reversal keep the shared clock, but don't spend a full opening
// interval on the last few pixels. A new menu still gets the full curve.
fn travel(from: Shape, to: Shape) -> f64 {
    (from.reveal - to.reveal)
        .abs()
        .max((from.native - to.native).abs())
        .max((from.shown - to.shown).abs())
        .max((from.width - to.width).abs() / 360.)
        .max((from.height - to.height).abs() / 400.)
        .min(1.)
}

fn motion_us(ms: u32, distance: f64) -> i64 {
    if distance <= 0. {
        return 0;
    }
    (2000. * f64::from(ms) * distance.sqrt().clamp(0.35, 1.)).round() as i64
}

const SPACING: f64 = 8.;

fn span(shapes: impl Iterator<Item = Shape>) -> f64 {
    shapes.map(|s| s.width + SPACING * s.shown).sum::<f64>() - SPACING
}

// Size both ends of a transition before interpolating. All cards and gaps use
// the same easing, so a pair of fitting rows also fits on every frame between.
fn fit(row: &mut [(Kind, Shape)], width: i32, (apps, badge): (usize, bool)) {
    let remaining =
        |row: &[(Kind, Shape)]| (width - 2 * GAP) as f64 - span(row.iter().map(|&(_, s)| s));
    let collapsed = |s: Shape| s.shown == 1. && s.reveal + s.native == 0.;
    // Keep the launcher, fixed search, badge and one scrollable icon. Fill any spare slots
    // after accounting for the visible neighbors and the expanded card.
    let strip = row
        .iter()
        .position(|&(k, s)| k == Kind::Apps && collapsed(s));
    if let Some(i) = strip {
        row[i].1.width += 36. * (apps.min(2) as f64 + f64::from(badge));
    }
    // Hide the percentage labels before dropping any controls.
    if remaining(row) < 0.
        && let Some((_, meter)) = row
            .iter_mut()
            .find(|(k, s)| *k == Kind::Monitor && collapsed(*s))
    {
        meter.width = 78.;
    }
    let spare = remaining(row);
    if spare < 0.
        && let Some((_, player)) = row
            .iter_mut()
            .find(|(k, s)| *k == Kind::Music && collapsed(*s))
    {
        player.width = if player.width + spare >= media::ALL_KEYS as f64 {
            media::ALL_KEYS as f64
        } else {
            media::PLAY_ONLY as f64
        };
    }
    if remaining(row) < 0.
        && let Some((_, quota)) = row
            .iter_mut()
            .find(|(k, s)| *k == Kind::Quota && collapsed(*s))
    {
        quota.width = 48.;
    }
    // With every alert, badge and recording indicator active, retain a
    // usable opener for each of the compact cards, even at 800 px.
    if !row.iter().any(|(_, s)| s.reveal + s.native == 1.) {
        for (kind, limit) in [
            (Kind::Weather, 44.),
            (Kind::Music, 46.),
            (Kind::Monitor, 56.),
            (Kind::Spaces, 60.),
        ] {
            if remaining(row) >= 0. {
                break;
            }
            if let Some((_, s)) = row.iter_mut().find(|(k, s)| *k == kind && collapsed(*s)) {
                s.width = limit;
            }
        }
    }
    // Only while a detail is open can a neighbor step aside. Never hide the
    // active view or privacy indicators. At rest every module remains reachable.
    if row.iter().any(|(_, s)| s.reveal + s.native == 1.) {
        for kind in [
            Kind::Weather,
            Kind::Quota,
            Kind::Monitor,
            Kind::Music,
            Kind::Spaces,
            Kind::Apps,
            Kind::System,
        ] {
            if remaining(row) >= 0. {
                break;
            }
            if let Some((_, s)) = row.iter_mut().find(|(k, s)| *k == kind && collapsed(*s)) {
                *s = Shape::HIDDEN;
            }
        }
    }
    if let Some(i) = strip.filter(|&i| collapsed(row[i].1)) {
        let slots = (remaining(row) / 36.).floor().max(0.);
        row[i].1.width += 36. * slots.min(apps.min(12).saturating_sub(2) as f64);
    }
}

// Solve x first and then sample y. Leave room for the first configure
// and spread travel over the whole transition, especially at 60 Hz.
pub(super) fn ease(t: f64, opening: bool) -> f64 {
    if t <= 0. || t >= 1. {
        return t.clamp(0., 1.);
    }
    let [x1, y1, x2, y2] = if opening {
        [0.30, 0.19, 0.32, 1.]
    } else {
        [0.36, 0.10, 0.36, 1.]
    };
    let cubic = |v: f64, a: f64, b: f64| v * (3. * (1. - v) * ((1. - v) * a + v * b) + v * v);
    let (mut lo, mut hi) = (0., 1.);
    for _ in 0..14 {
        let v = (lo + hi) * 0.5;
        if cubic(v, x1, x2) < t {
            lo = v;
        } else {
            hi = v;
        }
    }
    cubic((lo + hi) * 0.5, y1, y2)
}

struct Card {
    kind: Kind,
    panel: Overlay,
    face: GtkBox,
    detail: Option<GtkBox>,
    width: Rc<Cell<i32>>,
    size: Rc<Cell<(i32, i32)>>,
    visible: Cell<bool>,
    from: Cell<Shape>,
    now: Cell<Shape>,
    to: Cell<Shape>,
    fade: Cell<f64>,
    position: Cell<Option<(i32, i32, f32)>>,
}

impl Card {
    fn new(kind: Kind, face: &GtkBox, width: i32, detail: Option<(&GtkBox, i32, i32)>) -> Self {
        let panel = Overlay::new();
        panel.add_css_class("ember-card");
        panel.set_overflow(gtk4::Overflow::Hidden);
        let width = Rc::new(Cell::new(width));
        let size = Rc::new(Cell::new(detail.map_or((0, 0), |(_, w, h)| (w, h))));
        let detail_size = size.clone();
        let cw = width.clone();
        panel.connect_get_child_position(move |parent, child| {
            let (w, h, y) = if child.has_css_class("ember-face") {
                // Resize the scroll viewport itself. Clipping a centered strip
                // would also cut off the launcher and the notification badge.
                let face_width = match kind {
                    Kind::Apps => parent.width().max(cw.get()),
                    Kind::Quota => parent.width().max(48),
                    Kind::Spaces => parent.width().clamp(60, cw.get()),
                    Kind::Music => parent.width().clamp(46, cw.get()),
                    Kind::Weather => parent.width().clamp(44, cw.get()),
                    Kind::Monitor => parent.width().clamp(56, cw.get()),
                    _ => cw.get(),
                };
                (face_width, HEIGHT, parent.height() - HEIGHT)
            } else {
                let (w, h) = detail_size.get();
                (w, h, 0)
            };
            Some(gdk::Rectangle::new((parent.width() - w) / 2, y, w, h))
        });
        face.add_css_class("ember-face");
        panel.add_overlay(face);
        if let Some((view, _, _)) = detail {
            view.add_css_class("ember-detail");
            view.set_visible(false);
            panel.add_overlay(view);
        }
        Self {
            kind,
            panel,
            face: face.clone(),
            detail: detail.map(|(w, _, _)| w.clone()),
            width,
            size,
            visible: Cell::new(!matches!(kind, Kind::Capture | Kind::Music)),
            from: Cell::default(),
            now: Cell::default(),
            to: Cell::default(),
            fade: Cell::new(1.),
            position: Cell::default(),
        }
    }

    fn target(&self, open: Option<Kind>) -> Shape {
        if !self.visible.get() {
            return Shape::HIDDEN;
        }
        let expanded = open == Some(self.kind);
        let (w, h) = if expanded {
            self.size.get()
        } else {
            (self.width.get(), HEIGHT)
        };
        Shape {
            width: w as f64,
            height: h as f64,
            reveal: f64::from(expanded),
            native: 0.,
            shown: 1.,
        }
    }

    fn position(&self, stage: &gtk4::Fixed, x: f64, bottom: f64, scale: f64) {
        let y = bottom - self.now.get().height.round() * scale;
        let pos = (x.round() as i32, y.round() as i32, scale as f32);
        if self.position.replace(Some(pos)) == Some(pos) {
            return;
        }
        let offset = graphene::Point::new(pos.0 as f32, pos.1 as f32);
        let mut tx = gsk::Transform::new().translate(&offset);
        if pos.2 != 1. {
            tx = tx.scale(pos.2, pos.2);
        }
        stage.set_child_transform(&self.panel, Some(&tx));
    }

    fn draw(&self, stage: &gtk4::Fixed, x: f64, bottom: f64, scale: f64) {
        let s = self.now.get();
        let visible = s.width >= 1.;
        let interactive = self.to.get().shown > 0. && s.shown > 0.5;
        self.panel.set_sensitive(interactive);
        self.panel.set_can_target(interactive);
        self.panel.set_visible(visible);
        if !visible {
            if let Some(d) = &self.detail {
                d.set_visible(false);
            }
            return;
        }
        let (w, h) = (s.width.round() as i32, s.height.round() as i32);
        if self.kind == Kind::Spaces {
            set_css_class_active(&self.face, "tight", w < spaces::WIDTH);
        }
        if self.kind == Kind::Quota
            && let Some(row) = self
                .face
                .first_child()
                .and_downcast::<Button>()
                .and_then(|b| b.child())
        {
            let priority = access::children(&row)
                .position(|item| item.has_css_class("quota-low"))
                .unwrap_or(0);
            for (i, item) in access::children(&row).enumerate() {
                let show = if w < 85 {
                    i == priority
                } else if item.has_css_class("ember-quota-alert") {
                    w >= self.width.get()
                } else {
                    w >= 48 + i as i32 * 37
                };
                item.set_visible(show);
            }
        }
        if self.kind == Kind::Monitor
            && let Some(row) = self
                .face
                .first_child()
                .and_downcast::<Button>()
                .and_then(|b| b.child())
        {
            for strip in access::children(&row) {
                if let Some(label) = strip.last_child() {
                    label.set_visible(w >= resources::WIDTH);
                }
                if let Some(ring) = strip.first_child().and_downcast::<gtk4::DrawingArea>() {
                    let size = if w < 76 { 23 } else { 32 };
                    if ring.content_width() != size {
                        ring.set_content_width(size);
                        ring.set_content_height(size);
                    }
                }
            }
        }
        if self.kind == Kind::Weather || self.kind == Kind::Music {
            set_css_class_active(
                &self.face,
                "symbol-only",
                w < if self.kind == Kind::Weather {
                    76
                } else {
                    media::PLAY_ONLY
                },
            );
        }
        if self.kind == Kind::Music {
            set_css_class_active(&self.face, "keys-only", w < media::ALL_KEYS + 32);
            set_css_class_active(&self.face, "play-only", w < media::ALL_KEYS);
        }
        self.panel.set_size_request(w, h);
        self.position(stage, x, bottom, scale);
        self.panel.set_opacity(s.shown);
        let p = s.reveal + s.native;
        let opacity = (1. - p * 2.15).clamp(0., 1.);
        self.face.set_opacity(opacity * self.fade.get());
        self.face.set_visible(opacity > 0.);
        self.face
            .set_can_target(self.to.get().reveal + self.to.get().native == 0.);
        self.face
            .set_sensitive(self.to.get().reveal + self.to.get().native == 0.);
        set_css_class_active(&self.panel, "expanded", p > 0.5);
        if let Some(view) = &self.detail {
            let p = s.reveal;
            view.set_visible(p > 0.);
            view.set_can_target(self.to.get().reveal == 1. && p > 0.5);
            view.set_sensitive(self.to.get().reveal == 1. && p > 0.5);
            view.set_opacity(s.detail_alpha() * self.fade.get());
        }
    }
}

struct AutoHide {
    motion: gtk4::EventControllerMotion,
    dock: GtkBox,
    timeout: RefCell<Option<glib::SourceId>>,
}

impl AutoHide {
    fn cancel(&self) {
        if let Some(id) = self.timeout.take() {
            id.remove();
        }
    }
}

impl Drop for AutoHide {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub(super) struct Stage {
    window: glib::WeakRef<ApplicationWindow>,
    popup: glib::WeakRef<ApplicationWindow>,
    origin: Cell<Option<Kind>>,
    panel: Cell<Option<(i32, i32)>>,
    pub(super) root: Overlay,
    scene: gtk4::Fixed,
    auto_hide: Option<AutoHide>,
    cards: RefCell<Vec<Card>>,
    open: Cell<Option<Kind>>,
    start: Cell<i64>,
    duration: Cell<i64>,
    rising: Cell<bool>,
    calm: Cell<bool>,
    switching: Cell<bool>,
    focus: Cell<Option<Kind>>,
    keyboard_origin: Cell<bool>,
    return_clock: Cell<bool>,
    ticking: Cell<bool>,
    monitor: gdk::Monitor,
    size: Cell<(i32, i32)>,
    apps: Cell<(usize, bool)>,
    layout: RefCell<Option<(gdk::Surface, glib::SignalHandlerId)>>,
}
pub(super) const REST: i32 = ZONE + 12;
impl Drop for Stage {
    fn drop(&mut self) {
        if let Some(win) = self.popup.upgrade().filter(|w| w.can_target()) {
            win.remove_css_class("ember-attached");
            win.set_opacity(1.);
            if let Some(view) = win.child().and_downcast::<reveal::Reveal>() {
                view.clip(None);
                view.slide(0.);
                view.set_can_target(true);
            }
        }
        if let Some((old, id)) = self.layout.take() {
            old.disconnect(id);
        }
        if let Some(win) = self.window.upgrade() {
            win.remove_css_class("ember-open");
            if win.is_layer_window() && !win.has_css_class("navigating") {
                win.set_keyboard_mode(KeyboardMode::None);
            }
        }
    }
}
impl Stage {
    pub(super) fn new(
        win: &ApplicationWindow,
        monitor: &gdk::Monitor,
        overlay_dock: Option<&GtkBox>,
        tucked: bool,
    ) -> Rc<Self> {
        let root = Overlay::new();
        root.add_css_class("ember-stage");
        root.set_height_request(REST);
        let scene = gtk4::Fixed::new();
        scene.add_css_class("ember-strip");
        let auto_hide = overlay_dock.map(|dock| {
            let motion = gtk4::EventControllerMotion::new();
            motion.set_propagation_phase(PropagationPhase::Capture);
            root.add_controller(motion.clone());
            set_css_class_active(&root, "tucked", tucked);
            AutoHide {
                motion,
                dock: dock.clone(),
                timeout: RefCell::default(),
            }
        });
        root.add_overlay(&scene);
        root.connect_get_child_position(|p, _| {
            Some(gdk::Rectangle::new(0, 0, p.width(), p.height()))
        });
        let this = Rc::new(Self {
            window: win.downgrade(),
            popup: glib::WeakRef::new(),
            origin: Cell::default(),
            panel: Cell::default(),
            root,
            scene,
            auto_hide,
            cards: RefCell::default(),
            open: Cell::default(),
            start: Cell::default(),
            duration: Cell::default(),
            rising: Cell::default(),
            calm: Cell::default(),
            switching: Cell::default(),
            focus: Cell::default(),
            keyboard_origin: Cell::default(),
            return_clock: Cell::default(),
            ticking: Cell::default(),
            monitor: monitor.clone(),
            size: Cell::new((monitor.geometry().width(), REST)),
            apps: Cell::default(),
            layout: RefCell::default(),
        });
        if let Some(hide) = &this.auto_hide {
            let weak = Rc::downgrade(&this);
            hide.motion.connect_contains_pointer_notify(move |_| {
                if let Some(stage) = weak.upgrade() {
                    stage.sync_auto_hide();
                }
            });
        }
        let weak = Rc::downgrade(&this);
        this.root.connect_unmap(move |_| {
            let Some(stage) = weak.upgrade() else { return };
            if let Some(hide) = &stage.auto_hide {
                hide.cancel();
            }
            if let Some((surface, id)) = stage.layout.take() {
                surface.disconnect(id);
            }
        });
        let weak = Rc::downgrade(&this);
        this.root.connect_map(move |root| {
            let Some(stage) = weak.upgrade() else { return };
            let Some(surface) = root.native().and_then(|n| n.surface()) else {
                return;
            };
            let weak = Rc::downgrade(&stage);
            let handler = surface.connect_layout(move |_, w, h| {
                if let Some(stage) = weak.upgrade().filter(|s| s.root.is_mapped())
                    && stage.size.get() != (w, h)
                {
                    stage.resize(w, h);
                }
            });
            if let Some((old, id)) = stage.layout.replace(Some((surface.clone(), handler))) {
                old.disconnect(id);
            }
            stage.resize(surface.width(), surface.height());
            stage.sync_auto_hide();
        });
        let weak = Rc::downgrade(&this);
        let press = GestureClick::new();
        press.set_button(0);
        press.set_propagation_phase(PropagationPhase::Capture);
        // The bottom of the surface stays fixed as it grows. Remember
        // a real opener press in bottom-relative coordinates so an immediate
        // second press there cannot activate the controls sliding underneath.
        let prior = Cell::new(None::<(Kind, f64, f64, u32)>);
        press.connect_pressed(move |gesture, _, x, y| {
            let Some(stage) = weak.upgrade() else { return };
            let bottom = f64::from(stage.root.height()) - y;
            let now = gesture.current_event_time();
            let last = prior.take();
            if gesture.current_button() == 1 {
                if let Some((kind, px, py, stamp)) = last
                    && now.wrapping_sub(stamp) <= 160
                    && (x - px).hypot(bottom - py) <= 10.
                    && stage.open.get() == Some(kind)
                {
                    gesture.set_state(EventSequenceState::Claimed);
                    stage.close();
                    return;
                }
                if let Some(window) = stage.window.upgrade()
                    && let Some(button) = neighbor_at(&window, x, y)
                    && button.has_css_class("opens-menu")
                    && let Some(card) = stage
                        .cards
                        .borrow()
                        .iter()
                        .find(|c| button.parent().as_ref() == Some(c.face.upcast_ref()))
                {
                    prior.set(Some((card.kind, x, bottom, now)));
                }
            }
            if stage.open.get().is_some() {
                let inside = stage.cards.borrow().iter().any(|c| {
                    c.panel.is_visible()
                        && c.panel.can_target()
                        && c.panel.compute_bounds(&stage.root).is_some_and(|r| {
                            r.contains_point(&graphene::Point::new(x as f32, y as f32))
                        })
                });
                if !inside {
                    stage.close();
                }
            }
        });
        this.root.add_controller(press);
        this
    }

    // Keep the layer mapped for shortcuts. Only the cards fade, and only the
    // last logical pixel accepts input while they are out of sight.
    fn tuck(&self, tucked: bool) {
        if self.root.has_css_class("tucked") != tucked {
            set_css_class_active(&self.root, "tucked", tucked);
            self.draw();
            self.root.queue_draw();
        }
    }

    pub(super) fn sync_auto_hide(self: &Rc<Self>) {
        let Some(hide) = &self.auto_hide else { return };
        hide.cancel();
        if !self.root.is_mapped() {
            return;
        }
        if hide.motion.contains_pointer()
            || self.selected().is_some()
            || self
                .cards
                .borrow()
                .iter()
                .any(|c| c.kind == Kind::Capture && c.visible.get())
        {
            self.tuck(false);
            return;
        }
        if self.root.has_css_class("tucked") {
            return;
        }
        let weak = Rc::downgrade(self);
        let id = glib::timeout_add_local_once(std::time::Duration::from_secs(2), move || {
            let Some(stage) = weak.upgrade() else { return };
            let Some(hide) = &stage.auto_hide else { return };
            hide.timeout.take();
            // Native menus have a separate pointer surface. Keyboard visits
            // and pinned-app drags can also outlive a pointer leave.
            if stage
                .window
                .upgrade()
                .is_some_and(|w| w.has_css_class("navigating"))
                || hide.dock.has_css_class("dock-dragging")
                || access::children(stage.root.upcast_ref())
                    .any(|w| w.is::<gtk4::Popover>() && w.is_mapped())
            {
                stage.sync_auto_hide();
            } else {
                stage.tuck(true);
            }
        });
        hide.timeout.replace(Some(id));
    }

    pub(super) fn add(
        &self,
        kind: Kind,
        face: &GtkBox,
        width: i32,
        detail: Option<(&GtkBox, i32, i32)>,
    ) {
        let card = Card::new(kind, face, width, detail);
        self.scene.put(&card.panel, 0., 0.);
        self.cards.borrow_mut().push(card);
    }

    pub(super) fn toggle(self: &Rc<Self>, kind: Kind) -> impl Fn() + 'static {
        let weak = Rc::downgrade(self);
        move || {
            if let Some(s) = weak.upgrade() {
                let next = (s.open.get() != Some(kind)).then_some(kind);
                s.select(next);
            }
        }
    }
    pub(super) fn selected(&self) -> Option<Kind> {
        self.open
            .get()
            .or_else(|| self.panel.get().and(self.origin.get()))
    }

    pub(super) fn close(self: &Rc<Self>) {
        self.select(None);
    }
    fn select(self: &Rc<Self>, next: Option<Kind>) {
        let previous = self.open.replace(next);
        if previous == next {
            return;
        }
        self.sync_auto_hide();
        self.focus.set(next.or(previous));
        self.return_clock.set(false);
        for card in self.cards.borrow().iter().filter(|c| c.detail.is_some()) {
            for child in
                access::children(card.face.upcast_ref()).filter(|w| w.has_css_class("opens-menu"))
            {
                child.update_state(&[gtk4::accessible::State::Expanded(Some(
                    next == Some(card.kind),
                ))]);
            }
        }
        if let Some(win) = self.window.upgrade() {
            set_css_class_active(&win, "ember-open", next.is_some());
            if next.is_some() {
                self.root
                    .set_height_request(self.monitor.geometry().height());
            }
            if win.is_layer_window() && !win.has_css_class("navigating") {
                win.set_keyboard_mode(if next.is_some() {
                    KeyboardMode::Exclusive
                } else {
                    KeyboardMode::None
                });
            }
        }
        self.animate(next.is_some());
    }

    fn resize(&self, width: i32, height: i32) {
        let (old, _) = self.size.replace((width, height));
        if old != width && width > 1 {
            self.finish_motion();
        } else {
            self.draw();
        }
    }

    pub(super) fn fit_detail(self: &Rc<Self>, kind: Kind, size: (i32, i32)) {
        let changed = self
            .cards
            .borrow()
            .iter()
            .find(|c| c.kind == kind)
            .is_some_and(|c| c.size.replace(size) != size);
        if changed && self.open.get() == Some(kind) {
            self.animate(true);
        }
    }

    pub(super) fn fit_apps(self: &Rc<Self>, count: usize, badge: bool) {
        if self.apps.replace((count, badge)) != (count, badge) {
            self.animate(true);
        }
    }

    pub(super) fn adjust(self: &Rc<Self>, kind: Kind, width: Option<i32>, visible: bool) {
        let cards = self.cards.borrow();
        let Some(card) = cards.iter().find(|c| c.kind == kind) else {
            return;
        };
        let resized = width.is_some_and(|w| card.width.replace(w) != w);
        let changed = card.visible.replace(visible) != visible;
        drop(cards);
        if !visible && self.open.get() == Some(kind) {
            self.close();
        } else if resized || changed {
            self.animate(visible);
        }
        if kind == Kind::Quota && visible {
            // A new reading replaces the row even at the same width.
            // Reapply clipping and choose the most urgent ring on narrow docks.
            self.draw();
        }
    }

    fn targets(&self, cards: &[Card]) -> Vec<(Kind, Shape)> {
        let mut row: Vec<_> = cards
            .iter()
            .map(|c| (c.kind, c.target(self.open.get())))
            .collect();
        if let (Some(origin), Some((w, h))) = (self.origin.get(), self.panel.get())
            && let Some((_, shape)) = row.iter_mut().find(|(k, _)| *k == origin)
        {
            *shape = Shape {
                width: w as f64,
                height: h as f64,
                reveal: 0.,
                native: 1.,
                shown: 1.,
            };
        }
        fit(&mut row, self.size.get().0, self.apps.get());
        row
    }

    pub(super) fn init(&self) {
        let cards = self.cards.borrow();
        for (c, (_, target)) in cards.iter().zip(self.targets(&cards)) {
            c.now.set(target);
            c.fade.set(1.);
            c.to.set(target);
        }
        self.draw();
    }

    // A fullscreen client can stop our frame clock. Release the input area
    // immediately and make any pending tick settle at the same endpoint.
    pub(super) fn finish_motion(&self) {
        self.duration.set(0);
        self.root.remove_css_class("in-motion");
        self.init();
    }

    // Retarget a running motion from the pixels currently on screen. Never
    // stack independent timers when players or capture devices come and go.
    fn animate(self: &Rc<Self>, rise: bool) {
        let cards = self.cards.borrow();
        let targets = self.targets(&cards);
        if cards
            .iter()
            .zip(&targets)
            .all(|(c, &(_, target))| c.to.get() == target)
        {
            return;
        }
        let calm = crate::motion::calm();
        self.calm.set(calm);
        let mut opening = false;
        let mut closing = false;
        let mut distance = 0_f64;
        for (c, (_, target)) in cards.iter().zip(targets) {
            distance = distance.max(travel(c.now.get(), target));
            let before = c.now.get();
            opening |= before.depth() < target.depth();
            closing |= before.depth() > target.depth();
            c.from.set(before);
            c.to.set(target);
            if calm {
                c.now.set(target);
            }
            c.fade.set(
                if calm && (before.reveal != target.reveal || before.native != target.native) {
                    0.
                } else {
                    1.
                },
            );
        }
        self.switching.set(opening && closing);
        drop(cards);
        let ms = if rise {
            crate::motion::duration()
        } else {
            crate::motion::exit_duration()
        };
        let Some(clock) = self
            .root
            .frame_clock()
            .filter(|_| self.root.is_mapped() && ms > 0 && distance > 0.)
        else {
            self.finish_motion();
            return;
        };
        // An idle frame clock may still point at an earlier paint. Anchor
        // travel to the first real tick, allowing one display interval.
        let (refresh, _) = clock.refresh_info(clock.frame_time());
        self.start.set(-refresh.clamp(4_000, 20_000));
        // Two motion intervals match the 340 ms reference at 170 ms.
        // Closing uses the shorter exit timing, including reduced motion.
        self.duration.set(if calm {
            i64::from(ms) * 1000
        } else {
            motion_us(ms, distance)
        });
        self.rising.set(rise);
        // Keep short badge adjustments and opacity-only fades on the
        // settled style. A reversal continues the same moving surface.
        let moving = !calm && (distance >= 0.15 || self.root.has_css_class("in-motion"));
        set_css_class_active(&self.root, "in-motion", moving);
        self.draw();
        if self.ticking.replace(true) {
            return;
        }
        let weak = Rc::downgrade(self);
        self.root.add_tick_callback(move |_, clock| {
            let Some(s) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            let frame = clock.frame_time();
            if s.start.get() < 0 {
                s.start.set(frame + s.start.get());
            }
            let elapsed = frame - s.start.get();
            let t = if s.duration.get() > 0 && crate::motion::duration() > 0 {
                elapsed as f64 / s.duration.get() as f64
            } else {
                1.
            };
            let q = ease(t, s.rising.get());
            for c in s.cards.borrow().iter() {
                if s.calm.get() {
                    if c.fade.get() < 1. {
                        c.fade.set(q);
                    }
                } else {
                    c.now
                        .set(c.from.get().frame(c.to.get(), t, q, s.switching.get()));
                }
            }
            if t >= 1. {
                s.ticking.set(false);
                s.root.remove_css_class("in-motion");
            }
            s.render(t < 1.);
            if t >= 1. {
                glib::ControlFlow::Break
            } else {
                glib::ControlFlow::Continue
            }
        });
    }

    pub(super) fn remember_keyboard_origin(&self, win: &ApplicationWindow) {
        self.keyboard_origin.set(
            win.has_css_class("navigating")
                && GtkWindowExt::focus(win).is_some_and(|btn| btn.has_css_class("ember-next-page")),
        );
    }

    pub(super) fn follow_dock(self: &Rc<Self>, window: &ApplicationWindow, kind: Kind) {
        if !self.root.is_mapped()
            || !window.is_layer_window()
            || !window.is_visible()
            || window.monitor().as_ref() != Some(&self.monitor)
            || !window.child().is_some_and(|c| c.is::<reveal::Reveal>())
            || self.popup.upgrade().as_ref() == Some(window)
        {
            return;
        }
        let Some(surface) = window.surface() else {
            return;
        };
        // One slot in the row changes size. The native window carries only
        // live controls; the dock keeps drawing the same continuous outline.
        self.popup.set(Some(window));
        self.origin.set(Some(kind));
        self.focus.set(None);
        window.add_css_class("ember-attached");
        if self.keyboard_origin.replace(false) {
            window.add_css_class("ember-key-visit");
            window.set_keyboard_mode(KeyboardMode::Exclusive);
        }
        window.set_opacity(0.);
        window.set_anchor(Edge::Left, false);
        window.set_anchor(Edge::Top, false);
        window.set_anchor(Edge::Bottom, true);
        window.set_anchor(Edge::Right, true);
        window.set_margin(Edge::Top, 0);
        window.set_margin(Edge::Left, 0);
        window.set_margin(Edge::Bottom, GAP);

        let weak = Rc::downgrade(self);
        window.connect_can_target_notify(move |w| {
            if !w.can_target()
                && let Some(s) = weak.upgrade()
            {
                s.dismiss(w);
            }
        });
        let weak = Rc::downgrade(self);
        window.connect_unmap(move |w| {
            if let Some(s) = weak.upgrade() {
                s.dismiss(w);
                if s.popup.upgrade().as_ref() == Some(w) {
                    s.popup.set(None);
                }
            }
        });
        let weak = Rc::downgrade(self);
        let win = window.downgrade();
        surface.connect_layout(move |_, w, h| {
            if let (Some(s), Some(win)) = (weak.upgrade(), win.upgrade())
                && s.popup.upgrade().as_ref() == Some(&win)
                && win.can_target()
            {
                s.panel_size(w, h);
            }
        });
        // Use the natural request before the first configure. Subsequent
        // real allocations also cover longer months and live dashboard rows.
        let w = window.default_width().max(window.measure(Horizontal, -1).1);
        let h = window.default_height().max(window.measure(Vertical, w).1);
        self.panel_size(w, h);
    }

    fn panel_size(self: &Rc<Self>, w: i32, h: i32) {
        if w <= 1 || h <= 1 || self.panel.replace(Some((w, h))) == Some((w, h)) {
            return;
        }
        self.sync_auto_hide();
        self.root
            .set_height_request(self.monitor.geometry().height());
        self.animate(true);
    }

    fn dismiss(self: &Rc<Self>, window: &ApplicationWindow) {
        if self.popup.upgrade().as_ref() == Some(window) && self.panel.take().is_some() {
            self.sync_auto_hide();
            // Only a deliberate Escape from a keyboard visit returns to
            // the dock. Mouse dismissal, lock and activated results must
            // leave the keyboard with the application.
            if window.has_css_class("ember-key-visit")
                && window.has_css_class("ember-escape")
                && let Some(win) = self
                    .window
                    .upgrade()
                    .filter(|w| w.is_layer_window() && w.is_mapped())
            {
                self.return_clock
                    .set(window.has_css_class("rusti-calendar"));
                self.focus.set(self.origin.get());
                keyboard::begin_visit(&win);
            }
            self.animate(false);
        }
    }

    pub(super) fn close_panel(&self) {
        if let Some(window) = self.popup.upgrade().filter(|w| w.can_target()) {
            window.close();
        }
    }

    pub(super) fn restore_focus_row(self: &Rc<Self>) {
        if self.panel.take().is_some() {
            if let Some(w) = self.popup.upgrade() {
                w.set_opacity(0.);
            }
            self.popup.set(None);
            self.finish_motion();
        }
        self.tuck(false);
        self.sync_auto_hide();
    }

    fn place_panel(&self, card: &Card, x: f64, width: i32, height: i32) {
        if self.origin.get() != Some(card.kind) {
            return;
        }
        let Some(win) = self.popup.upgrade() else {
            return;
        };
        let Some(view) = win.child().and_downcast::<reveal::Reveal>() else {
            return;
        };
        let progress = card.now.get().native;
        // Move at the card's speed, not to the end of the row in advance.
        let w = self.panel.get().map_or_else(|| win.width(), |(w, _)| w);
        let left = (x + (f64::from(width - w) / 2.)).round() as i32;
        let edge = (self.size.get().0 - left - w).clamp(0, (self.size.get().0 - w).max(0));
        if win.margin(Edge::Right) != edge {
            win.set_margin(Edge::Right, edge);
        }
        let bounds = graphene::Rect::new(
            (x.round() as i32 - (self.size.get().0 - edge - w)) as f32,
            (view.height() - height) as f32,
            width as f32,
            height as f32,
        );
        let clipping = progress < 1. || width < w || height < view.height();
        view.clip(clipping.then_some(bounds));
        view.slide(if progress < 0.6 && !crate::motion::calm() {
            (8. * (1. - progress / 0.6) * crate::motion::strength()) as f32
        } else {
            0.
        });
        win.set_opacity(card.now.get().panel_alpha() * card.fade.get());
        view.set_can_target(progress > 0.6 && self.panel.get().is_some());
        // The overlay is already at full size while the card grows. A click
        // outside the outline must dismiss, never activate an invisible row.
        if self.panel.get().is_some()
            && let Some(surf) = win.surface()
        {
            if clipping {
                let area =
                    cairo::RectangleInt::new(bounds.x() as i32, bounds.y() as i32, width, height);
                surf.set_input_region(Some(&cairo::Region::create_rectangle(&area)));
            } else {
                surf.set_input_region(None);
            }
        }
    }

    fn draw(&self) {
        self.render(false);
    }

    fn render(&self, between_frames: bool) {
        let (width, height) = self.size.get();
        let cards = self.cards.borrow();
        let total = span(cards.iter().map(|c| c.now.get()));
        if total <= 0. || width <= 0 || height <= 0 {
            return;
        }
        let tallest = cards
            .iter()
            .map(|c| c.now.get().height)
            .fold(HEIGHT as f64, f64::max);
        // Last resort for outputs smaller than the minimum accessible row.
        let scale = 1f64
            .min((width - 2 * GAP).max(1) as f64 / total)
            .min((self.monitor.geometry().height() - 2 * GAP).max(1) as f64 / tallest);
        let mut x = (width as f64 - total * scale) / 2.;
        let bottom = (height - GAP) as f64;
        let outside_dismiss = self.open.get().is_some();
        let mut rects = if outside_dismiss {
            Vec::new()
        } else {
            Vec::with_capacity(cards.len())
        };
        for c in cards.iter() {
            let s = c.now.get();
            // Only reposition unchanged neighbors. In particular, avoid
            // walking the quota and system meter widgets on every tick.
            if between_frames && c.from.get() == c.to.get() && c.fade.get() == 1. {
                if s.width >= 1. {
                    c.position(&self.scene, x, bottom, scale);
                }
            } else {
                if c.kind == Kind::Apps
                    && let Some(pin) = access::children(c.face.upcast_ref())
                        .find(|child| child.has_css_class("ember-updates"))
                {
                    // Preserve Search and at least one scrollable app slot
                    // on crowded outputs. The drawer remains available.
                    let (slots, badge) = self.apps.get();
                    let needed = 52 + 36 * (slots.min(3) + usize::from(badge));
                    pin.set_child_visible(s.width.round() >= needed as f64);
                }
                c.draw(&self.scene, x, bottom, scale);
            }
            let w = (s.width * scale).round() as i32;
            let h = (s.height * scale).round() as i32;
            self.place_panel(c, x, w, h);
            if !outside_dismiss && w > 0 && c.panel.can_target() && s.native == 0. {
                rects.push(cairo::RectangleInt::new(
                    x.round() as i32,
                    bottom as i32 - h,
                    w,
                    h,
                ));
            }
            x += (s.width + SPACING * s.shown) * scale;
        }
        if let Some(kind) = self.focus.get()
            && let Some(c) = cards
                .iter()
                .find(|c| c.kind == kind && c.panel.can_target())
        {
            let to_focus = if self.open.get() == Some(kind) {
                c.detail.as_ref()
            } else {
                Some(&c.face)
            };
            if let Some(view) = to_focus.filter(|face| face.can_target() && face.is_mapped())
                && let Some(win) = self.window.upgrade()
            {
                self.focus.set(None);
                keyboard::focus_card(&win, view, self.return_clock.replace(false));
            }
        }
        if self.open.get().is_none()
            && self.panel.get().is_none()
            && tallest <= HEIGHT as f64
            && self.root.height_request() != REST
        {
            self.root.set_height_request(REST);
            if let Some(win) = self.window.upgrade() {
                win.set_default_size(-1, REST);
            }
        }
        if let Some(surface) = self.root.native().and_then(|n| n.surface()) {
            let region = if !outside_dismiss {
                if self.auto_hide.is_some() {
                    if self.root.has_css_class("tucked") {
                        rects.clear();
                    }
                    rects.push(cairo::RectangleInt::new(0, height - 1, width, 1));
                }
                Some(cairo::Region::create_rectangles(&rects))
            } else {
                None
            };
            surface.set_input_region(region.as_ref());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_steps_spread_travel_over_the_whole_opening() {
        let step = |i| ease(f64::from(i) / 20., true);
        assert!(step(1) < 0.08 && step(2) < 0.16);
        assert!(step(10) < 0.80 && step(10) > 0.5);
        assert!((1..=20).all(|i| step(i) - step(i - 1) < 0.11));
    }

    fn dock(
        width: i32,
        extras: bool,
        apps: (usize, bool),
        open: Option<Kind>,
    ) -> [(Kind, Shape); 6] {
        use Kind::*;
        let mut row = [
            (Apps, 52., 352., 377.),
            (Spaces, spaces::WIDTH as f64, 312., 418.),
            (Capture, 148., 0., 0.),
            (Music, 222., 312., 257.),
            (Weather, 76., 344., 420.),
            (System, 156., 282., system::PANEL_HEIGHT as f64),
        ]
        .map(|(kind, face, detail, height)| {
            let expanded = open == Some(kind);
            let shape = if !extras && matches!(kind, Capture | Weather) {
                Shape::HIDDEN
            } else {
                Shape {
                    width: if expanded { detail } else { face },
                    height: if expanded { height } else { HEIGHT as f64 },
                    reveal: f64::from(expanded),
                    native: 0.,
                    shown: 1.,
                }
            };
            (kind, shape)
        });
        fit(&mut row, width, apps);
        row
    }

    #[test]
    fn dock_budget_uses_visible_neighbors_and_keeps_a_scrollable_icon() {
        let narrow = dock(800, false, (3, false), None);
        let crowded = dock(800, true, (10, true), None);
        assert!(crowded[0].1.width >= 160.);
        assert_eq!(narrow[0].1.width, 160.);
        assert_eq!(narrow[3].1.width, 222.);
        let desk = dock(800, false, (3, false), Some(Kind::Apps));
        assert_eq!(desk[0].1.width, 352.);
        assert_eq!(narrow[1].1.width, 88.);
        assert_eq!(desk[3].1.width, media::ALL_KEYS as f64);
        assert_eq!(dock(960, true, (8, true), None)[0].1.width, 196.);
        assert_eq!(dock(1280, true, (8, true), None)[0].1.width, 376.);
        assert_eq!(dock(1920, true, (20, false), None)[0].1.width, 484.);
    }

    #[test]
    fn opening_switching_and_closing_fit_without_scaling_neighbors() {
        assert_eq!((HEIGHT, GAP), (44, 10));
        for width in [800, 960, 1080, 1280] {
            let layout = |open| dock(width, true, (8, true), open);
            let mut last = layout(None);
            assert!(last.iter().all(|(_, s)| s.shown == 1.));
            for open in [
                Some(Kind::Apps),
                Some(Kind::Spaces),
                Some(Kind::Music),
                Some(Kind::Weather),
                Some(Kind::System),
                None,
            ] {
                let next = layout(open);
                for (kind, s) in next {
                    if open == Some(kind) || kind == Kind::Capture || kind == Kind::System {
                        assert_eq!(s.shown, 1.);
                    }
                    if open != Some(kind) {
                        assert_eq!(s.height, 44.);
                    }
                }
                for step in 0..=20 {
                    let t = ease(step as f64 / 20., open.is_some());
                    let row = last
                        .into_iter()
                        .zip(next)
                        .map(|((_, a), (_, b))| a.between(b, t));
                    assert!(span(row) <= (width - 20) as f64 + 1e-9, "{width}: {open:?}");
                }
                last = next;
            }
        }
    }

    #[test]
    fn all_alerts_fit_alongside_capture_and_player() {
        for width in [800, 960, 1280] {
            for open in [
                None,
                Some(Kind::Quota),
                Some(Kind::Weather),
                Some(Kind::Monitor),
                Some(Kind::Spaces),
                Some(Kind::Apps),
                Some(Kind::System),
                Some(Kind::Music),
            ] {
                let mut row = dock(1920, true, (0, false), open).to_vec();
                let expanded = open == Some(Kind::Quota);
                row.push((
                    Kind::Quota,
                    Shape {
                        width: if expanded { 400. } else { 205. },
                        height: if expanded { 336. } else { 44. },
                        shown: 1.,
                        reveal: f64::from(expanded),
                        native: 0.,
                    },
                ));
                let active = open == Some(Kind::Monitor);
                row.push((
                    Kind::Monitor,
                    Shape {
                        width: if active {
                            362.
                        } else {
                            f64::from(resources::WIDTH)
                        },
                        height: if active { 376. } else { 44. },
                        shown: 1.,
                        reveal: f64::from(active),
                        native: 0.,
                    },
                ));
                fit(&mut row, width, (8, true));
                assert!(span(row.iter().map(|(_, s)| *s)) <= (width - 20) as f64);
                for (kind, s) in row {
                    if open.is_none() || open == Some(kind) || kind == Kind::Capture {
                        assert_eq!(s.shown, 1.);
                    }
                    if open != Some(kind) {
                        assert_eq!(s.height, 44.);
                    }
                }
            }
        }
    }

    #[test]
    fn native_pages_keep_their_slot_without_stacking_two_sets_of_labels() {
        for (kind, w, h) in [
            (Kind::System, 350., 525.),
            (Kind::System, 396., 554.),
            (Kind::Apps, 512., 185.),
            (Kind::Apps, 772., 472.),
            (Kind::Spaces, 772., 472.),
        ] {
            for width in [800, 960, 1280, 1920] {
                let mut row = dock(width, false, (6, false), Some(kind));
                let i = row.iter().position(|(k, _)| *k == kind).expect("origin");
                let from = row[i].1;
                let to = Shape {
                    width: w,
                    height: h,
                    reveal: 0.,
                    native: 1.,
                    shown: 1.,
                };
                row[i].1 = to;
                fit(&mut row, width, (6, false));
                assert_eq!(row[i].1, to);
                assert!(span(row.iter().map(|(_, s)| *s)) <= (width - 2 * GAP) as f64);
                for step in 0..=100 {
                    let s = from.between(to, ease(f64::from(step) / 100., true));
                    assert_eq!(s.detail_alpha() * s.panel_alpha(), 0.);
                    assert!(s.detail_alpha() + s.panel_alpha() > 0.);
                    assert!((s.native + s.reveal - 1.).abs() < 1e-8);
                }
            }
        }
    }

    #[test]
    fn switching_releases_space_first_and_keeps_shared_width() {
        let a = Shape {
            shown: 1.,
            width: 164.,
            ..Shape::HIDDEN
        };
        let b = Shape {
            width: 362.,
            height: 376.,
            reveal: 1.,
            ..a
        };
        for n in 0..=100 {
            let t = f64::from(n) / 100.;
            let q = ease(t, true);
            let outgoing = b.frame(a, t, q, true);
            let incoming = a.frame(b, t, q, true);
            assert!((outgoing.width + incoming.width - a.width - b.width).abs() < 1e-8);
            if n == 50 {
                assert!(1. - outgoing.reveal > incoming.reveal);
            }
        }
    }
    #[test]
    fn short_reversals_and_small_resizes_use_less_time() {
        let compact = Shape {
            shown: 1.,
            width: 156.,
            ..Shape::HIDDEN
        };
        let expanded = Shape {
            reveal: 1.,
            width: 334.,
            height: 355.,
            ..compact
        };
        let early = compact.between(expanded, 0.25);
        assert_eq!(motion_us(170, travel(compact, expanded)), 340_000);
        assert_eq!(motion_us(136, travel(early, compact)), 136_000);
        assert_eq!(motion_us(170, travel(early, early)), 0);
        assert_eq!(motion_us(0, travel(compact, expanded)), 0);
        let page = Shape {
            native: 1.,
            reveal: 0.,
            ..expanded
        };
        assert_eq!(motion_us(170, travel(expanded, page)), 340_000);
        let wide = Shape {
            width: 192.,
            ..compact
        };
        assert_eq!(motion_us(170, travel(compact, wide)), 119_000);
    }

    #[test]
    fn reversible_motion_has_exact_endpoints_and_no_overshoot() {
        for open in [true, false] {
            assert_eq!(ease(0., open), 0.);
            assert_eq!(ease(1., open), 1.);
            let mut last = 0.;
            for i in 1..=1000 {
                let f = ease(i as f64 / 1000., open);
                assert!(f >= last && f <= 1.);
                last = f;
            }
        }
        let a = Shape {
            width: 222.,
            height: 44.,
            shown: 1.,
            reveal: 0.,
            native: 0.,
        };
        let b = Shape {
            width: 312.,
            height: 257.,
            shown: 1.,
            reveal: 1.,
            native: 0.,
        };
        let mid = a.between(b, ease(0.35, true));
        assert_eq!(mid.between(a, ease(0., false)), mid);
        assert_eq!(mid.between(a, ease(1., false)), a);
    }
}

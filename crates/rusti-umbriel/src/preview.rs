//! Small, on-demand window images from Umbriel. One short-lived Wayland
//! connection owns one exact foreign toplevel. No output source or disk cache.
use std::fs::File;
use std::os::fd::AsFd;
use std::os::unix::{fs::FileExt, net::UnixStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::fs::{MemfdFlags, memfd_create};
use wayland_client::{
    Connection, Dispatch, QueueHandle, WEnum, delegate_noop, event_created_child,
    protocol::{wl_buffer, wl_output, wl_registry, wl_shm, wl_shm_pool},
};
use wayland_protocols::ext::{
    foreign_toplevel_list::v1::client::{
        ext_foreign_toplevel_handle_v1 as handle, ext_foreign_toplevel_list_v1 as list,
    },
    image_capture_source::v1::client::{
        ext_foreign_toplevel_image_capture_source_manager_v1 as sources,
        ext_image_capture_source_v1 as source,
    },
    image_copy_capture::v1::client::{
        ext_image_copy_capture_frame_v1 as frame, ext_image_copy_capture_manager_v1 as capture,
        ext_image_copy_capture_session_v1 as session,
    },
};

mod scale {
    #![allow(non_camel_case_types, unused_imports, dead_code, clippy::all)]
    use wayland_client;
    use wayland_protocols::ext::foreign_toplevel_list::v1::client::*;
    pub mod __interfaces {
        use wayland_protocols::ext::foreign_toplevel_list::v1::client::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocols/umbriel-capture-scale-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("protocols/umbriel-capture-scale-v1.xml");
}
use scale::{
    umbriel_capture_scale_manager_v1 as scales, umbriel_capture_scale_v1 as scale_control,
};

const INTERVAL: Duration = Duration::from_millis(250);
const STARTUP: Duration = Duration::from_millis(1500);

/// Packed, little-endian 8-bit channels (premultiplied when alpha is present).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Format {
    Bgra,
    Bgrx,
    Rgba,
    Rgbx,
}

/// One immutable snapshot, separate from the compositor's writable buffer.
pub struct Image {
    pub width: i32,
    pub height: i32,
    pub format: Format,
    pub pixels: Vec<u8>,
}

/// Dropping this handle interrupts even a pending frame on a static window.
pub struct Stream {
    _cancel: UnixStream,
    pub images: async_channel::Receiver<Image>,
}

// Count workers until they actually exit, including cancelled connections
// still draining when the user scrolls across several monitors.
const MAX_STREAMS: usize = 8;
static ACTIVE: AtomicUsize = AtomicUsize::new(0);
struct Permit;

impl Permit {
    fn acquire() -> Option<Self> {
        ACTIVE
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < MAX_STREAMS).then_some(n + 1)
            })
            .ok()?;
        Some(Self)
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Stream {
    pub fn start(identifier: &str) -> Option<Self> {
        if identifier.is_empty()
            || cfg!(target_endian = "big")
            || std::env::var_os("WAYLAND_SOCKET").is_some()
        {
            return None;
        }
        let permit = Permit::acquire()?;
        let (cancel, stop) = UnixStream::pair().ok()?;
        let (tx, images) = async_channel::bounded(1);
        let id = identifier.to_owned();
        std::thread::Builder::new()
            .name("rusti-preview".into())
            .spawn(move || {
                // Unsupported protocols, refusal or disconnect all mean text only.
                let _permit = permit;
                let _ = run(id, tx, stop);
            })
            .ok()?;
        Some(Self {
            _cancel: cancel,
            images,
        })
    }
}

#[derive(Default)]
struct Offer {
    size: Option<(u32, u32)>,
    format: Option<wl_shm::Format>,
}

impl Offer {
    fn layout(&self) -> Option<Layout> {
        let (w, h) = self.size?;
        if w == 0 || h == 0 || w > 4096 || h > 4096 || w * h > 2_097_152 {
            return None;
        }
        let shm = self.format?;
        let format = match shm {
            wl_shm::Format::Argb8888 => Format::Bgra,
            wl_shm::Format::Xrgb8888 => Format::Bgrx,
            wl_shm::Format::Abgr8888 => Format::Rgba,
            wl_shm::Format::Xbgr8888 => Format::Rgbx,
            _ => return None,
        };
        Some(Layout {
            w: w as i32,
            h: h as i32,
            shm,
            format,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Layout {
    w: i32,
    h: i32,
    shm: wl_shm::Format,
    format: Format,
}

struct Buffer {
    file: File,
    proxy: wl_buffer::WlBuffer,
    layout: Layout,
}

impl Layout {
    fn len(self) -> i32 {
        self.w * self.h * 4
    }
    fn allocate(self, shm: &wl_shm::WlShm, qh: &QueueHandle<Client>) -> Option<Buffer> {
        let file = File::from(memfd_create("rusti-preview", MemfdFlags::CLOEXEC).ok()?);
        file.set_len(self.len() as u64).ok()?;
        let pool = shm.create_pool(file.as_fd(), self.len(), qh, ());
        let proxy = pool.create_buffer(0, self.w, self.h, self.w * 4, self.shm, qh, ());
        pool.destroy();
        Some(Buffer {
            file,
            proxy,
            layout: self,
        })
    }
}

#[derive(Default)]
struct Client {
    id: String,
    target: Option<handle::ExtForeignToplevelHandleV1>,
    shm: Option<wl_shm::WlShm>,
    scale: Option<scales::UmbrielCaptureScaleManagerV1>,
    sources: Option<sources::ExtForeignToplevelImageCaptureSourceManagerV1>,
    copy: Option<capture::ExtImageCopyCaptureManagerV1>,
    session: Option<session::ExtImageCopyCaptureSessionV1>,
    offer: Offer,
    layout: Option<Layout>,
    buffer: Option<Buffer>,
    pending: bool,
    ready: bool,
    stopped: bool,
    retried: bool,
}

impl Client {
    fn begin(&mut self, qh: &QueueHandle<Self>) -> Option<()> {
        let handle = self.target.as_ref()?;
        // Umbriel requires scale negotiation *before* the first source request.
        self.scale
            .as_ref()?
            .get_toplevel_scale(handle, 0.25, qh, ());
        let source = self.sources.as_ref()?.create_source(handle, qh, ());
        self.session = Some(self.copy.as_ref()?.create_session(
            &source,
            capture::Options::empty(),
            qh,
            (),
        ));
        source.destroy();
        Some(())
    }

    fn request(&mut self, qh: &QueueHandle<Self>) -> Option<()> {
        let layout = self.layout?;
        let session = self.session.as_ref()?;
        if self.buffer.as_ref().map(|b| b.layout) != Some(layout) {
            if let Some(old) = self.buffer.take() {
                old.proxy.destroy();
            }
            self.buffer = Some(layout.allocate(self.shm.as_ref()?, qh)?);
        }
        let frame = session.create_frame(qh, ());
        frame.attach_buffer(&self.buffer.as_ref()?.proxy);
        frame.damage_buffer(0, 0, layout.w, layout.h);
        frame.capture();
        self.pending = true;
        Some(())
    }

    fn snapshot(&self) -> Option<Image> {
        let buffer = self.buffer.as_ref()?;
        let l = buffer.layout;
        let mut pixels = vec![0; l.len() as usize];
        buffer.file.read_exact_at(&mut pixels, 0).ok()?;
        Some(Image {
            width: l.w,
            height: l.h,
            format: l.format,
            pixels,
        })
    }
}

fn run(id: String, tx: async_channel::Sender<Image>, stop: UnixStream) -> Option<()> {
    let c = Connection::connect_to_env().ok()?;
    let mut queue = c.new_event_queue::<Client>();
    let qh = queue.handle();
    c.display().get_registry(&qh, ());
    let mut client = Client {
        id,
        ..Default::default()
    };
    let mut next = Instant::now();
    let mut startup = Some(next + STARTUP);
    loop {
        queue.dispatch_pending(&mut client).ok()?;
        let now = Instant::now();
        if client.stopped || tx.is_closed() || startup.is_some_and(|t| now >= t) {
            return None;
        }
        if client.target.is_some() && client.session.is_none() {
            client.begin(&qh)?;
        }
        if client.ready {
            client.ready = false;
            if client.buffer.as_ref().map(|b| b.layout) == client.layout {
                tx.force_send(client.snapshot()?).ok()?;
                startup = None;
            }
        }
        let mut wake = startup;
        if !client.pending && client.layout.is_some() {
            if now >= next {
                client.request(&qh)?;
                next = now + INTERVAL;
            } else {
                wake = Some(wake.map_or(next, |t| t.min(next)));
            }
        }
        queue.flush().ok()?;
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        let fd = guard.connection_fd();
        let mut fds = [
            PollFd::new(&fd, PollFlags::IN),
            PollFd::new(&stop, PollFlags::IN),
        ];
        let timeout = wake
            .map(|end| Timespec::try_from(end.saturating_duration_since(Instant::now())))
            .transpose()
            .ok()?;
        match poll(&mut fds, timeout.as_ref()) {
            Ok(0) | Err(rustix::io::Errno::INTR) => continue,
            Ok(_) if fds[1].revents().is_empty() => {
                guard.read().ok()?;
            }
            _ => return None,
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for Client {
    fn event(
        s: &mut Self,
        reg: &wl_registry::WlRegistry,
        e: wl_registry::Event,
        _: &(),
        _: &Connection,
        q: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name, interface, ..
        } = e
        {
            match interface.as_str() {
                "wl_shm" => s.shm = Some(reg.bind(name, 1, q, ())),
                "ext_foreign_toplevel_list_v1" => {
                    reg.bind::<list::ExtForeignToplevelListV1, _, _>(name, 1, q, ());
                }
                "ext_foreign_toplevel_image_capture_source_manager_v1" => {
                    s.sources = Some(reg.bind(name, 1, q, ()))
                }
                "ext_image_copy_capture_manager_v1" => s.copy = Some(reg.bind(name, 1, q, ())),
                "umbriel_capture_scale_manager_v1" => s.scale = Some(reg.bind(name, 1, q, ())),
                _ => {}
            }
        }
    }
}

impl Dispatch<list::ExtForeignToplevelListV1, ()> for Client {
    event_created_child!(Client,list::ExtForeignToplevelListV1,[
        list::EVT_TOPLEVEL_OPCODE => (handle::ExtForeignToplevelHandleV1,())
    ]);
    fn event(
        s: &mut Self,
        _: &list::ExtForeignToplevelListV1,
        e: list::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(e, list::Event::Finished) {
            s.stopped = true;
        }
    }
}

impl Dispatch<handle::ExtForeignToplevelHandleV1, ()> for Client {
    fn event(
        s: &mut Self,
        h: &handle::ExtForeignToplevelHandleV1,
        e: handle::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match e {
            handle::Event::Identifier { identifier } if identifier == s.id => {
                if s.target.is_some() {
                    s.stopped = true;
                } else {
                    s.target = Some(h.clone());
                }
            }
            handle::Event::Closed => {
                if s.target.as_ref() == Some(h) {
                    s.stopped = true;
                }
                h.destroy();
            }
            _ => {}
        }
    }
}

impl Dispatch<session::ExtImageCopyCaptureSessionV1, ()> for Client {
    fn event(
        s: &mut Self,
        _: &session::ExtImageCopyCaptureSessionV1,
        e: session::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match e {
            session::Event::BufferSize { width, height } => s.offer.size = Some((width, height)),
            session::Event::ShmFormat {
                format:
                    WEnum::Value(
                        fmt @ (wl_shm::Format::Argb8888
                        | wl_shm::Format::Xrgb8888
                        | wl_shm::Format::Abgr8888
                        | wl_shm::Format::Xbgr8888),
                    ),
            } => s.offer.format = Some(fmt),
            session::Event::Done => {
                s.layout = std::mem::take(&mut s.offer).layout();
                if s.layout.is_none() {
                    s.stopped = true;
                }
            }
            session::Event::Stopped => s.stopped = true,
            _ => {}
        }
    }
}

impl Dispatch<frame::ExtImageCopyCaptureFrameV1, ()> for Client {
    fn event(
        s: &mut Self,
        f: &frame::ExtImageCopyCaptureFrameV1,
        e: frame::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match e {
            frame::Event::Transform { transform }
                if transform != WEnum::Value(wl_output::Transform::Normal) =>
            {
                s.stopped = true
            }
            frame::Event::Ready => {
                f.destroy();
                s.pending = false;
                s.ready = true;
                s.retried = false;
            }
            frame::Event::Failed { reason } => {
                f.destroy();
                s.pending = false;
                if reason != WEnum::Value(frame::FailureReason::BufferConstraints) || s.retried {
                    s.stopped = true;
                }
                s.retried = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<scale_control::UmbrielCaptureScaleV1, ()> for Client {
    fn event(
        s: &mut Self,
        _: &scale_control::UmbrielCaptureScaleV1,
        _: scale_control::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        s.stopped = true;
    }
}
delegate_noop!(Client: ignore wl_shm::WlShm);
delegate_noop!(Client: ignore wl_shm_pool::WlShmPool);
delegate_noop!(Client: ignore wl_buffer::WlBuffer);
delegate_noop!(Client: ignore scales::UmbrielCaptureScaleManagerV1);
delegate_noop!(Client: ignore capture::ExtImageCopyCaptureManagerV1);
delegate_noop!(Client: ignore sources::ExtForeignToplevelImageCaptureSourceManagerV1);
delegate_noop!(Client: ignore source::ExtImageCaptureSourceV1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_incomplete_or_excessive_offers_before_allocation() {
        let mut offer = Offer::default();
        assert!(offer.layout().is_none());
        offer.format = Some(wl_shm::Format::Argb8888);
        assert!(offer.layout().is_none());
        for size in [
            (0, 100),
            (1, 0),
            (4097, 1),
            (1, 4097),
            (2048, 1025),
            (u32::MAX, u32::MAX),
        ] {
            offer.size = Some(size);
            assert!(offer.layout().is_none(), "{size:?}");
        }
        offer.size = Some((4096, 512));
        assert_eq!(offer.layout().expect("within cap").len(), 8 * 1024 * 1024);
        offer.format = Some(wl_shm::Format::Rgb565);
        assert!(offer.layout().is_none());
        offer.format = None;
        assert!(offer.layout().is_none());
    }

    #[test]
    fn shm_channel_order_and_stride() {
        use wl_shm::Format::*;
        for (shm, pixels) in [
            (Argb8888, Format::Bgra),
            (Xrgb8888, Format::Bgrx),
            (Abgr8888, Format::Rgba),
            (Xbgr8888, Format::Rgbx),
        ] {
            let layout = Offer {
                size: Some((241, 135)),
                format: Some(shm),
            }
            .layout()
            .expect("valid shm layout");
            assert_eq!(layout.format, pixels);
            assert_eq!(layout.len(), 241 * 135 * 4);
        }
    }

    #[test]
    fn eight_workers_share_a_hard_limit_and_return_their_permits() {
        let mut permits: Vec<_> = (0..8).filter_map(|_| Permit::acquire()).collect();
        assert_eq!(permits.len(), 8);
        assert!(Permit::acquire().is_none());
        permits.pop();
        assert!(Permit::acquire().is_some());
        drop(permits);
        assert_eq!(ACTIVE.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn missing_handle_never_connects() {
        assert!(Stream::start("").is_none());
    }
}

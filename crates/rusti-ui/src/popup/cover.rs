//! Local artwork is optional. No URI handlers, network requests or background polling.
use gtk4::{Image, gdk, glib, prelude::*};
use rusti_services::{ArtUrl, MediaState};
use rustix::fs::{Mode, OFlags, ResolveFlags, open, openat2};
use std::{
    cell::RefCell,
    fs::File,
    io::{Cursor, Read},
    os::unix::fs::MetadataExt,
    path::{Component, Path},
    rc::Rc,
};

const MAX_BYTES: u64 = 2 * 1024 * 1024;
const SIDE: u32 = 42;
pub(crate) const TINTS: [&str; 6] = [
    "cover-rose",
    "cover-amber",
    "cover-green",
    "cover-teal",
    "cover-blue",
    "cover-violet",
];
static DECODER: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

fn read_local(cache: &Path, uri: &str) -> Option<Vec<u8>> {
    let (path, host) = glib::filename_from_uri(uri).ok()?;
    let rel = path.strip_prefix(cache).ok()?;
    if host.is_some()
        || !cache.is_absolute()
        || !rel.components().all(|c| matches!(c, Component::Normal(_)))
        || !["media-art", "vlc/art", "rhythmbox/covers", "rusti/covers"]
            .iter()
            .any(|dir| rel.starts_with(dir))
    {
        return None;
    }
    let flags = OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let root = open(
        cache,
        flags | OFlags::PATH | OFlags::DIRECTORY,
        Mode::empty(),
    )
    .ok()?;
    let file = File::from(
        openat2(
            &root,
            rel,
            flags | OFlags::RDONLY | OFlags::NONBLOCK,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
        )
        .ok()?,
    );
    let meta = file.metadata().ok()?;
    if !meta.is_file()
        || meta.uid() != rustix::process::getuid().as_raw()
        || meta.nlink() != 1
        || meta.len() > MAX_BYTES
    {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= MAX_BYTES).then_some(bytes)
}

struct Thumbnail {
    pixels: Vec<u8>,
    tint: Option<&'static str>,
}

// Weight opaque, colorful pixels; select a theme-safe CSS tint, never player CSS.
fn tint(pixels: &[u8]) -> Option<&'static str> {
    let mut weights = [0u32; 6];
    for &[r, g, b, a] in pixels.as_chunks::<4>().0 {
        let hi = r.max(g).max(b);
        let lo = r.min(g).min(b);
        if a < 128 || hi - lo < 32 {
            continue;
        }
        let mid = lo + (hi - lo) / 2;
        let bin = match (r > mid, g > mid, b > mid) {
            (true, false, false) => 0,
            (true, true, false) => 1,
            (false, true, false) => 2,
            (false, true, true) => 3,
            (false, false, true) => 4,
            _ => 5,
        };
        weights[bin] += u32::from(hi - lo);
    }
    weights
        .into_iter()
        .zip(TINTS)
        .max_by_key(|p| p.0)
        .filter(|p| p.0 > 0)
        .map(|p| p.1)
}

fn decode(bytes: &[u8], size: u32) -> Option<Thumbnail> {
    let format = image::guess_format(bytes).ok()?;
    if !matches!(format, image::ImageFormat::Png | image::ImageFormat::Jpeg) {
        return None;
    }
    let mut reader = image::ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(2048);
    limits.max_image_height = Some(2048);
    limits.max_alloc = Some(24 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode().ok()?;
    let (w, h) = (image.width(), image.height());
    let side = w.min(h);
    let pixels = image
        .crop_imm((w - side) / 2, (h - side) / 2, side, side)
        .resize_exact(size, size, image::imageops::FilterType::Triangle)
        .into_rgba8()
        .into_raw();
    Some(Thumbnail {
        tint: tint(&pixels),
        pixels,
    })
}

fn load(cache: &Path, uri: &str) -> Option<Thumbnail> {
    decode(&read_local(cache, uri)?, SIDE)
}

/// Decode one shared artwork texture for both sizes of the music card.
/// The same file policy and decoder budget apply as in Control Center.
pub(crate) async fn dock_texture(
    uri: ArtUrl,
) -> Option<(gdk::MemoryTexture, Option<&'static str>)> {
    const SIZE: u32 = 86;
    let cache = glib::user_cache_dir();
    let permit = DECODER.acquire().await.ok()?;
    let thumbnail = gtk4::gio::spawn_blocking(move || {
        let _permit = permit;
        decode(&read_local(&cache, uri.as_str())?, SIZE)
    })
    .await
    .ok()??;
    Some((
        gdk::MemoryTexture::new(
            SIZE as i32,
            SIZE as i32,
            gdk::MemoryFormat::R8g8b8a8,
            &glib::Bytes::from_owned(thumbnail.pixels),
            SIZE as usize * 4,
        ),
        thumbnail.tint,
    ))
}

type Key = (ArtUrl, String, String, String);
pub(super) struct Cover {
    card: gtk4::Box,
    image: Image,
    runtime: tokio::runtime::Handle,
    key: RefCell<Option<Key>>,
    task: RefCell<Option<glib::JoinHandle<()>>>,
}

impl Cover {
    pub(super) fn attach(
        card: &gtk4::Box,
        image: &Image,
        runtime: tokio::runtime::Handle,
    ) -> Rc<Self> {
        image.set_overflow(gtk4::Overflow::Hidden);
        let this = Rc::new(Self {
            card: card.clone(),
            image: image.clone(),
            runtime,
            key: RefCell::default(),
            task: RefCell::default(),
        });
        let weak = Rc::downgrade(&this);
        card.connect_map(move |_| {
            if let Some(this) = weak.upgrade() {
                this.refresh();
            }
        });
        let weak = Rc::downgrade(&this);
        card.connect_unmap(move |_| {
            if let Some(this) = weak.upgrade() {
                this.reset();
            }
        });
        this
    }

    pub(super) fn update(self: &Rc<Self>, media: Option<&MediaState>) {
        let next =
            media.and_then(|m| Some((m.art_url.as_ref()?, &m.player_name, &m.title, &m.artist)));
        if self.key.borrow().as_ref().map(|(u, p, t, a)| (u, p, t, a)) == next {
            return;
        }
        self.key
            .replace(next.map(|(u, p, t, a)| (u.clone(), p.clone(), t.clone(), a.clone())));
        if self.card.is_mapped() {
            self.refresh();
        }
    }

    fn reset(&self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        for tint in TINTS {
            self.card.remove_css_class(tint);
        }
        self.image.remove_css_class("has-cover");
        self.image.set_pixel_size(22);
        self.image.set_icon_name(Some("audio-x-generic-symbolic"));
    }

    fn refresh(self: &Rc<Self>) {
        self.reset();
        let Some(uri) = self.key.borrow().as_ref().map(|k| k.0.clone()) else {
            return;
        };
        let weak = Rc::downgrade(self);
        let runtime = self.runtime.clone();
        let cache = glib::user_cache_dir();
        self.task.replace(Some(glib::spawn_future_local(async move {
            // Cancel queued jobs on track changes. An in-flight decode keeps the permit.
            let Ok(permit) = DECODER.acquire().await else {
                return;
            };
            let result = runtime
                .spawn_blocking(move || {
                    let _guard = permit;
                    load(&cache, uri.as_str())
                })
                .await;
            let (Ok(Some(thumbnail)), Some(this)) = (result, weak.upgrade()) else {
                return;
            };
            let texture = gdk::MemoryTexture::new(
                SIDE as i32,
                SIDE as i32,
                gdk::MemoryFormat::R8g8b8a8,
                &glib::Bytes::from_owned(thumbnail.pixels),
                SIDE as usize * 4,
            );
            this.image.add_css_class("has-cover");
            this.image.set_pixel_size(SIDE as i32);
            this.image.set_paintable(Some(&texture));
            if let Some(tint) = thumbnail.tint {
                this.card.add_css_class(tint);
            }
        })));
    }
}

impl Drop for Cover {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn local_cover_only_from_dedicated_cache() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let cache = tmp.path();
        let dir = cache.join("media-art");
        fs::create_dir(&dir)?;
        let art = dir.join("a b.jpg");
        let uri = |p: &Path| {
            glib::filename_to_uri(p, None)
                .expect("test path")
                .to_string()
        };
        image::RgbImage::from_pixel(120, 60, image::Rgb([30, 190, 180])).save(&art)?;
        let result = load(cache, &uri(&art)).expect("jpeg thumbnail");
        assert_eq!(result.pixels.len(), SIDE as usize * SIDE as usize * 4);
        assert_eq!(result.tint, Some("cover-teal"));
        let outside = cache.join("private.jpg");
        fs::copy(&art, &outside)?;
        symlink(&outside, dir.join("link"))?;
        for path in [
            outside.clone(),
            dir.join("../private.jpg"),
            dir.join("link"),
        ] {
            assert!(load(cache, &uri(&path)).is_none());
        }
        fs::hard_link(&outside, dir.join("alias"))?;
        assert!(load(cache, &uri(&dir.join("alias"))).is_none());
        fs::File::create(&art)?.set_len(MAX_BYTES + 1)?;
        assert!(read_local(cache, &uri(&art)).is_none());
        Ok(())
    }

    #[test]
    fn refuse_oversized_or_non_raster_images_and_ignore_neutral_colors() {
        let mut png = std::io::Cursor::new(Vec::new());
        image::RgbImage::new(2049, 1)
            .write_to(&mut png, image::ImageFormat::Png)
            .expect("png");
        assert!(decode(png.get_ref(), SIDE).is_none());
        assert!(decode(b"<svg/>", SIDE).is_none());
        assert_eq!(tint(&[190, 190, 195, 255, 255, 0, 0, 0]), None);
    }
}

//! Companion to scripts/check-window-previews.py, for private synthetic windows only.
use rusti_umbriel::preview::{Image, Stream};
use std::path::Path;
use std::time::{Duration, Instant};
use std::{env, fs, thread};

fn frame(stream: &Stream) -> Image {
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(img) = stream.images.try_recv() {
            return img;
        }
        assert!(!stream.images.is_closed(), "preview ended before frame");
        assert!(Instant::now() < end, "frame timeout");
        thread::sleep(Duration::from_millis(10));
    }
}

fn fd_count() -> usize {
    fs::read_dir("/proc/self/fd")
        .expect("read descriptors")
        .count()
}

fn main() {
    let dir = env::current_dir().expect("private temporary directory");
    assert_eq!(
        dir.join("runtime"),
        Path::new(&env::var_os("XDG_RUNTIME_DIR").expect("runtime"))
    );
    assert!(Path::new("login.ready").exists());
    let ids: Vec<_> = env::args().skip(1).collect();
    assert_eq!(ids.len(), 8);
    let initial = fd_count();
    let streams: Vec<_> = ids
        .iter()
        .map(|id| Stream::start(id).expect("start stream"))
        .collect();
    assert!(Stream::start(&ids[0]).is_none());
    for (i, s) in streams.iter().enumerate() {
        let img = frame(s);
        if i == 0 {
            assert_eq!((img.width, img.height), (960, 540));
        }
        assert_eq!(img.pixels.len(), (img.width * img.height * 4) as usize);
    }
    thread::sleep(Duration::from_secs(2));
    assert!(streams.iter().all(|s| !s.images.is_closed()));
    fs::write("large.ready", []).expect("ready");
    let end = Instant::now() + Duration::from_secs(6);
    loop {
        let img = frame(&streams[0]);
        if img.width < 960 && img.height < 540 {
            println!(
                "Eight active streams, 960x540 -> {}x{}",
                img.width, img.height
            );
            break;
        }
        assert!(Instant::now() < end, "resize timeout");
    }
    drop(streams);
    let end = Instant::now() + Duration::from_secs(3);
    while fd_count() != initial {
        assert!(
            Instant::now() < end,
            "descriptors still open: {} vs {}",
            fd_count(),
            initial
        );
        thread::sleep(Duration::from_millis(20));
    }
}

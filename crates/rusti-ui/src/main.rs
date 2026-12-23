//! `rustid` — GTK4 layer-shell desktop shell daemon for Umbriel.

use std::process::ExitCode;

use tracing_subscriber::EnvFilter;

fn main() -> ExitCode {
    // Answer before touching GTK, D-Bus or the control socket of a running shell.
    if let Some(arg) = std::env::args_os().nth(1) {
        if arg == "--version" || arg == "-V" {
            println!("rustid {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        eprintln!("usage: rustid [--version]\nUse rustictl to control a running shell.");
        return ExitCode::from(2);
    }
    configure_allocator();
    configure_gsk_renderer();
    init_tracing();

    match rusti_ui::app::run_daemon() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!(error = %err, "rustid exited with error");
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

/// Returns freed image buffers to the system instead of keeping them for the whole session.
///
/// glibc raises its mmap and trim thresholds to the largest block ever freed. One decoded
/// wallpaper then lets every heap keep tens of MiB of free memory. Setting either value
/// pins both.
fn configure_allocator() {
    #[cfg(target_env = "gnu")]
    {
        use std::ffi::c_int;
        const M_TRIM_THRESHOLD: c_int = -1;
        const M_MMAP_THRESHOLD: c_int = -3;
        unsafe extern "C" {
            fn mallopt(param: c_int, value: c_int) -> c_int;
        }
        // SAFETY: plain glibc call with documented parameters, before any other thread exists.
        unsafe {
            mallopt(M_MMAP_THRESHOLD, 128 * 1024);
            mallopt(M_TRIM_THRESHOLD, 256 * 1024);
        }
    }
}

fn configure_gsk_renderer() {
    let renderer = std::env::var("RUSTI_RENDERER")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "cairo".to_owned());

    // SAFETY: called single-threaded at process start before any threads or GTK init.
    unsafe {
        std::env::set_var("GSK_RENDERER", renderer);
    }
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new("rusti_ui=info,rusti_core=info,rusti_umbriel=info,rusti_services=info,warn")
    });
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(true)
        .init();
}

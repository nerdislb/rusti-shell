//! Configuration, theme tokens, and control protocol for rusti.

pub mod config;
pub mod control;
pub mod panel;
pub mod recovery;
pub mod storage;
pub mod theme;
pub mod wallpaper_theme;
pub mod widget;

pub use config::{
    BarConfig, ClockConfig, Config, ConfigError, ConfigPaths, ConfigStore, DockConfig, GroupConfig,
    ModuleId, ProjectShortcutConfig, ServicesConfig, ThemeConfig, WallpaperCollection,
};
pub use control::{
    ControlError, ControlRequest, ControlResponse, OsdAction, StatusReport, bind_control_socket,
    default_control_socket_path, read_self_memory_kib, resolve_control_socket_path,
    run_control_server, send_control_request,
};
pub use theme::generate_theme_css;
pub use wallpaper_theme::{
    ActiveThemeState, DerivedTheme, MIN_ACCENT_CONTRAST, Rgb, WallpaperSample, WallpaperThemeError,
    contrast_ratio, derive_wallpaper_theme, extract_dominant_accent,
    extract_dominant_accent_strided, parse_css_rgb, relative_luminance,
};

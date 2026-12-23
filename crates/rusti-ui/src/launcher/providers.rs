use super::model::{Item, Target};
use crate::{DesktopIndex, FALLBACK_ICON_NAME};
use gtk4::glib;
use rusti_umbriel::{UmbrielAction, Window};
use std::path::Path;

pub trait LauncherProvider {
    fn items(&self) -> Vec<Item>;
}
impl LauncherProvider for DesktopIndex {
    fn items(&self) -> Vec<Item> {
        let mut rows: Vec<_> = self
            .visible_entries()
            .into_iter()
            .filter(|e| e.exec.is_some() && e.path.is_absolute())
            .map(|e| {
                Item::new(
                    &e.name,
                    &e.desktop_id,
                    e.icon.as_deref().unwrap_or(FALLBACK_ICON_NAME),
                    Target::App(e.desktop_id.clone(), e.path.clone()),
                )
            })
            .collect();
        rows.sort_by_cached_key(|r| r.name.to_lowercase());
        rows
    }
}
pub struct WindowSource<'a>(pub &'a [Window], pub &'a DesktopIndex);
impl LauncherProvider for WindowSource<'_> {
    fn items(&self) -> Vec<Item> {
        self.0
            .iter()
            .filter(|w| !w.id.is_empty())
            .map(|w| {
                let entry = self.1.find_entry(&w.app_id);
                let app = entry.map_or(w.app_id.as_str(), |e| e.name.as_str());
                let icon = entry
                    .and_then(|e| e.icon.as_deref())
                    .unwrap_or(FALLBACK_ICON_NAME);
                Item::new(
                    if w.title.is_empty() { app } else { &w.title },
                    &format!("{app} · WS {}", w.workspace),
                    icon,
                    Target::Window(w.id.clone()),
                )
            })
            .collect()
    }
}

pub fn action(target: &Target) -> Option<UmbrielAction> {
    match target {
        // Umbriel Spawn takes a single shell command. Only quote the trusted XDG
        // path as one argument; let GIO handle Exec field codes, never run raw Exec.
        Target::App(_, path)
            if path.is_absolute() && !path.to_str()?.contains(['\n', '\r', '\0']) =>
        {
            Some(UmbrielAction::Spawn {
                command: format!("gio launch {}", glib::shell_quote(path).to_str()?),
            })
        }
        Target::Window(window) => Some(UmbrielAction::WindowFocus {
            window: window.clone(),
        }),
        _ => None,
    }
}

pub struct History<'a>(pub &'a str);
impl LauncherProvider for History<'_> {
    fn items(&self) -> Vec<Item> {
        self.0
            .lines()
            .filter_map(|line| {
                let (id, preview) = line.split_once('\t')?;
                if id.is_empty()
                    || !id.bytes().all(|b| b.is_ascii_digit())
                    || preview.is_empty()
                    || line.len() > 8192
                    || line.contains('\0')
                {
                    return None;
                }
                let binary = preview.starts_with("[[ binary data");
                Some(Item::new(
                    preview,
                    if binary { "Binary" } else { "Text" },
                    if binary {
                        "image-x-generic-symbolic"
                    } else {
                        "edit-paste-symbolic"
                    },
                    Target::Clip(line.to_owned()),
                ))
            })
            .take(500)
            .collect()
    }
}
pub struct Pictures<'a>(pub &'a Path);
impl LauncherProvider for Pictures<'_> {
    fn items(&self) -> Vec<Item> {
        self.load().unwrap_or_default()
    }
}
impl Pictures<'_> {
    pub(super) fn load(&self) -> super::backend::Result<Vec<Item>> {
        self.load_with_favorites(&super::rotation::Favorites::default())
    }

    pub(super) fn load_with_favorites(
        &self,
        favorites: &super::rotation::Favorites,
    ) -> super::backend::Result<Vec<Item>> {
        let mut rows: Vec<_> = super::folders::open(self.0)?
            .flatten()
            .filter_map(|entry| {
                let path = entry.path();
                let name = entry.file_name().into_string().ok()?;
                if name.starts_with('.') || !super::rotation::is_valid_wallpaper_file(&path) {
                    return None;
                }
                let is_fav = favorites.contains(&path);
                Some(Item::new(
                    &name,
                    if is_fav { "Favorite" } else { "Wallpaper" },
                    if is_fav {
                        "starred-symbolic"
                    } else {
                        "image-x-generic-symbolic"
                    },
                    Target::Wallpaper(path),
                ))
            })
            .take(2000)
            .collect();
        rows.sort_by_cached_key(|r| r.name.to_lowercase());
        Ok(rows)
    }
}

/// Lists valid, readable, symlink-free favorite wallpapers for the launcher Favorites collection.
pub fn favorite_wallpaper_items(favorites: &super::rotation::Favorites) -> Vec<Item> {
    super::rotation::collect_candidates(
        Path::new(""),
        favorites,
        rusti_core::config::WallpaperCollection::Favorites,
    )
    .into_iter()
    .filter_map(|path| {
        let name = path.file_name()?.to_str()?.to_owned();
        Some(Item::new(
            &name,
            "Favorite",
            "starred-symbolic",
            Target::Wallpaper(path),
        ))
    })
    .collect()
}

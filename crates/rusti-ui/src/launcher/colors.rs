//! Color identity is the exact workspace name, never a window title, path or CSS input.
use super::{Item, LauncherConfig, Target, workspace};
use gtk4::prelude::*;
use rusti_core::panel::ProjectColor::{self, *};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) const PALETTE: &[(ProjectColor, &str, &str, &str)] = &[
    (Lavender, "Lavender", "#b79bff", "project-Lavender"),
    (Sky, "Sky", "#74bffc", "project-Sky"),
    (Mint, "Mint", "#61d8b1", "project-Mint"),
    (Amber, "Amber", "#f1bd61", "project-Amber"),
    (Rose, "Rose", "#ee8fbc", "project-Rose"),
    (Coral, "Coral", "#f38b74", "project-Coral"),
];

fn resolve(config: &LauncherConfig, name: &str) -> ProjectColor {
    match config.project_colors.get(name).copied().unwrap_or_default() {
        Auto => {
            // Deterministic over UTF-8 bytes, independent of ordering and monitor.
            let seed = name
                .bytes()
                .fold(0u32, |seed, b| seed.wrapping_mul(31).wrapping_add(b.into()));
            PALETTE[seed as usize % PALETTE.len()].0
        }
        color => color,
    }
}

fn named(rows: &[Item]) -> impl Iterator<Item = (&str, &str)> {
    rows.iter().filter_map(|row| match &row.target {
        Target::Project { workspace, .. }
            if !workspace.chars().all(|ch| ch.is_ascii_digit())
                && workspace::unique_project(rows, workspace).is_some() =>
        {
            Some((workspace.as_str(), row.name.as_str()))
        }
        _ => None,
    })
}
pub(crate) fn choices(config: &LauncherConfig) -> (Vec<(String, String)>, BTreeSet<String>) {
    let rows = workspace::projects(config);
    let mut seen = BTreeSet::new();
    let mut duplicates = BTreeSet::new();
    for row in &rows {
        if let Target::Project { workspace, .. } = &row.target
            && !workspace.trim().is_empty()
            && !workspace.chars().all(|c| c.is_ascii_digit())
            && !seen.insert(workspace)
        {
            duplicates.insert(workspace.clone());
        }
    }
    let choices = named(&rows)
        .map(|(key, name)| (key.to_owned(), name.to_owned()))
        .collect();
    (choices, duplicates)
}
pub(crate) type Colors = BTreeMap<String, ProjectColor>;
pub(crate) fn collect(config: &LauncherConfig, rows: &[Item]) -> Colors {
    named(rows)
        .map(|(key, _)| (key.to_owned(), resolve(config, key)))
        .collect()
}

/// Watch the file name, including Desk's atomic replacements. One refresh
/// covers all outputs, even if a monitor appeared during the edit.
pub(crate) fn monitor() -> Option<gtk4::gio::FileMonitor> {
    let dir = super::folders::state_dir();
    if !super::folders::check_directory(&dir, true) {
        return None;
    }
    gtk4::gio::File::for_path(dir.join("desk-projects.json"))
        .monitor_file(
            gtk4::gio::FileMonitorFlags::NONE,
            gtk4::gio::Cancellable::NONE,
        )
        .ok()
}
pub(super) fn project(
    config: &LauncherConfig,
    rows: &[Item],
    target: &Target,
    conflicts: &BTreeSet<String>,
) -> Option<ProjectColor> {
    if let Target::Project { workspace, .. } = target
        && !conflicts.contains(workspace)
        && !workspace.chars().all(|ch| ch.is_ascii_digit())
        && workspace::unique_project(rows, workspace).is_some()
    {
        return Some(resolve(config, workspace));
    }
    None
}

pub(crate) fn apply(widget: &impl IsA<gtk4::Widget>, color: Option<ProjectColor>) {
    for &(key, _, _, class) in PALETTE {
        if color == Some(key) {
            widget.add_css_class(class);
        } else {
            widget.remove_css_class(class);
        }
    }
}

pub(crate) fn css(out: &mut String) {
    for &(_, _, hex, class) in PALETTE {
        out.push_str(&format!(
            "
.rusti-bar .workspace.{class}:not(.urgent),
.rusti-launcher .preview.{class},
.rusti-launcher .palette .result.{class} {{ box-shadow: inset 3px 0 {hex}; }}
.rusti-control-center .cc-swatch.{class} {{ background: {hex}; color: #20192d; }}
"
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_unique_workspaces_only() {
        let c: LauncherConfig = toml::from_str(
            r#"
            project_colors = { App = "mint", app = "rose", Other = "off" }
            [[projects]]
            name = "Example"
            workspace = "App"
            command = ["foot"]
        "#,
        )
        .expect("project");
        let mut rows = super::super::sources::project_items(&c.projects);
        let mut conflicts = BTreeSet::from(["app".to_string()]);
        assert_eq!(project(&c, &rows, &rows[0].target, &conflicts), Some(Mint));
        conflicts.insert("App".into());
        assert_eq!(project(&c, &rows, &rows[0].target, &conflicts), None);
        assert_eq!(resolve(&c, "Other"), Off);
        assert_eq!(resolve(&c, "app"), Rose);
        assert_ne!(resolve(&c, "Unknown"), Auto);
        rows.push(rows[0].clone());
        assert_eq!(named(&rows).count(), 0);
        assert_eq!(project(&c, &rows, &rows[0].target, &BTreeSet::new()), None);
        for id in ["", "12"] {
            if let Target::Project { workspace, .. } = &mut rows[0].target {
                *workspace = id.to_owned();
            }
            assert_eq!(named(&rows).count(), 1);
        }
    }
}

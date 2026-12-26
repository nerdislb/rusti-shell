//! Full-snapshot compositor state derived from Umbriel IPC events.

use crate::protocol::{Output, Overview, UmbrielEvent, Window, Workspace};
use std::collections::BTreeSet;

/// In-memory snapshot of the compositor state maintained from Umbriel's event stream.
///
/// Every event family is replaced atomically on arrival rather than incrementally merged.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CompositorState {
    workspaces: Vec<Workspace>,
    ambiguous_names: BTreeSet<String>,
    windows: Vec<Window>,
    outputs: Vec<Output>,
    overview: Overview,
}

impl CompositorState {
    /// Creates an empty compositor state snapshot.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Applies an [`UmbrielEvent`] by replacing the matching snapshot family in full.
    pub fn apply_event(&mut self, event: UmbrielEvent) {
        match event {
            UmbrielEvent::Workspaces(workspaces) => {
                self.ambiguous_names.clear();
                let mut seen = BTreeSet::new();
                for ws in workspaces.iter().filter(|w| w.named) {
                    if !seen.insert(ws.name.as_str()) {
                        self.ambiguous_names.insert(ws.name.clone());
                    }
                }
                self.workspaces = workspaces;
            }
            UmbrielEvent::Windows(windows) => self.windows = windows,
            UmbrielEvent::Outputs(outputs) => self.outputs = outputs,
            UmbrielEvent::Overview(overview) => self.overview = overview,
            UmbrielEvent::Unknown { .. } => {}
        }
    }

    /// Returns all workspaces from the latest snapshot.
    #[must_use]
    pub fn workspaces(&self) -> &[Workspace] {
        &self.workspaces
    }

    /// Named workspaces that cannot identify a unique project across all outputs.
    #[must_use]
    pub fn ambiguous_names(&self) -> &BTreeSet<String> {
        &self.ambiguous_names
    }

    /// Returns all windows from the latest snapshot.
    #[must_use]
    pub fn windows(&self) -> &[Window] {
        &self.windows
    }

    /// Returns all outputs from the latest snapshot.
    #[must_use]
    pub fn outputs(&self) -> &[Output] {
        &self.outputs
    }

    /// Returns the latest overview snapshot.
    #[must_use]
    pub fn overview(&self) -> &Overview {
        &self.overview
    }

    /// Returns the globally focused window, if any.
    ///
    /// Umbriel reports `window.focused` as workspace-local remembered focus, so multiple windows on
    /// different workspaces can report `focused == true`. Only a window belonging to a workspace
    /// with `workspace.focused == true` is globally active.
    #[must_use]
    pub fn globally_focused_window(&self) -> Option<&Window> {
        self.windows.iter().find(|window| {
            window.focused
                && self
                    .workspaces
                    .iter()
                    .any(|ws| ws.focused && ws.id == window.workspace)
        })
    }

    /// Returns all workspaces assigned to `output`, sorted by ascending `index`.
    #[must_use]
    pub fn workspaces_for_output(&self, output: &str) -> Vec<&Workspace> {
        let mut result: Vec<&Workspace> = self
            .workspaces
            .iter()
            .filter(|ws| ws.output == output)
            .collect();
        result.sort_by(|a, b| a.index.cmp(&b.index).then_with(|| a.id.cmp(&b.id)));
        result
    }

    /// Returns all windows currently placed on `output`, preserving snapshot order.
    #[must_use]
    pub fn windows_for_output(&self, output: &str) -> Vec<&Window> {
        self.windows
            .iter()
            .filter(|window| window.output == output)
            .collect()
    }
}

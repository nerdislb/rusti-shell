//! Umbriel 1.0 JSON-lines wire protocol types for events and typed actions.

use serde::ser::SerializeStruct;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Logical pixel dimensions of an output.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LogicalSize {
    pub width: i32,
    pub height: i32,
}

/// Rectangular area in compositor layout coordinates (such as an output's usable area).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

/// Logical layout origin of an output.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Position {
    pub x: i32,
    pub y: i32,
}

/// Workspace snapshot entry emitted by Umbriel's `workspaces` event stream.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workspace {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub index: u32,
    #[serde(default)]
    pub output: String,
    #[serde(default)]
    pub layout: String,
    #[serde(default)]
    pub layout_override: bool,
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub focused: bool,
    #[serde(default)]
    pub occupied: bool,
    #[serde(default)]
    pub named: bool,
    #[serde(default)]
    pub persistent: bool,
    #[serde(default)]
    pub previous: bool,
    #[serde(default)]
    pub urgent: bool,
    #[serde(default)]
    pub window_count: u32,
    #[serde(default)]
    pub focused_window: String,
    #[serde(default)]
    pub home_output: Option<String>,
}

/// Window snapshot entry emitted by Umbriel's `windows` event stream.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Window {
    pub id: String,
    #[serde(default)]
    pub app_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub workspace: String,
    #[serde(default)]
    pub output: String,
    #[serde(default)]
    pub pid: i32,
    #[serde(default)]
    pub x: i32,
    #[serde(default)]
    pub y: i32,
    #[serde(default)]
    pub w: i32,
    #[serde(default)]
    pub h: i32,
    #[serde(default)]
    pub focused: bool,
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub floating: bool,
    #[serde(default)]
    pub fullscreen: bool,
    #[serde(default)]
    pub windowed_fullscreen: bool,
    #[serde(default)]
    pub maximized: bool,
    #[serde(default)]
    pub maximized_to_edges: bool,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub minimized: bool,
    #[serde(default)]
    pub minimizable: bool,
    #[serde(default)]
    pub visible: bool,
    #[serde(default)]
    pub urgent: bool,
    #[serde(default)]
    pub tabbed: bool,
    #[serde(default)]
    pub tab_index: i32,
    #[serde(default)]
    pub tab_hidden: bool,
    #[serde(default)]
    pub column: i32,
    #[serde(default)]
    pub row: i32,
    #[serde(default)]
    pub parent: String,
    #[serde(default)]
    pub scratchpad: String,
    #[serde(default)]
    pub region: Option<String>,
    #[serde(default)]
    pub xwayland: bool,
}

fn default_scale() -> f64 {
    1.0
}

/// Output snapshot entry emitted by Umbriel's `outputs` event stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Output {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub make: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub serial: String,
    #[serde(default)]
    pub config_name: Option<String>,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub powered: bool,
    #[serde(default)]
    pub focused: bool,
    #[serde(default)]
    pub active_workspace: Option<String>,
    #[serde(default)]
    pub position: Position,
    #[serde(default)]
    pub logical_size: LogicalSize,
    #[serde(default)]
    pub usable_area: Rect,
    #[serde(default)]
    pub transform: String,
    #[serde(default = "default_scale")]
    pub scale: f64,
    #[serde(default)]
    pub hdr_active: bool,
}

impl Default for Output {
    fn default() -> Self {
        Self {
            name: String::new(),
            description: String::new(),
            make: String::new(),
            model: String::new(),
            serial: String::new(),
            config_name: None,
            enabled: false,
            powered: false,
            focused: false,
            active_workspace: None,
            position: Position::default(),
            logical_size: LogicalSize::default(),
            usable_area: Rect::default(),
            transform: String::new(),
            scale: default_scale(),
            hdr_active: false,
        }
    }
}

/// Compositor overview state emitted by Umbriel's `overview` event stream.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Overview {
    pub open: bool,
    pub mode: String,
}

/// Full-snapshot event line received from Umbriel's `subscribe` stream.
#[derive(Debug, Clone, PartialEq)]
pub enum UmbrielEvent {
    Workspaces(Vec<Workspace>),
    Windows(Vec<Window>),
    Outputs(Vec<Output>),
    Overview(Overview),
    /// Forward-compatible catch-all for event families not yet modeled explicitly.
    Unknown {
        event: String,
        data: serde_json::Value,
    },
}

#[derive(Deserialize)]
struct RawEventEnvelope {
    event: String,
    data: serde_json::Value,
}

impl<'de> Deserialize<'de> for UmbrielEvent {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = RawEventEnvelope::deserialize(deserializer)?;
        if raw.event.is_empty() {
            return Err(serde::de::Error::custom("event name must not be empty"));
        }

        match raw.event.as_str() {
            "workspaces" => serde_json::from_value(raw.data)
                .map(Self::Workspaces)
                .map_err(serde::de::Error::custom),
            "windows" => serde_json::from_value(raw.data)
                .map(Self::Windows)
                .map_err(serde::de::Error::custom),
            "outputs" => serde_json::from_value(raw.data)
                .map(Self::Outputs)
                .map_err(serde::de::Error::custom),
            "overview" => serde_json::from_value(raw.data)
                .map(Self::Overview)
                .map_err(serde::de::Error::custom),
            _ => Ok(Self::Unknown {
                event: raw.event,
                data: raw.data,
            }),
        }
    }
}

impl Serialize for UmbrielEvent {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut state = serializer.serialize_struct("UmbrielEvent", 2)?;
        match self {
            Self::Workspaces(workspaces) => {
                state.serialize_field("event", "workspaces")?;
                state.serialize_field("data", workspaces)?;
            }
            Self::Windows(windows) => {
                state.serialize_field("event", "windows")?;
                state.serialize_field("data", windows)?;
            }
            Self::Outputs(outputs) => {
                state.serialize_field("event", "outputs")?;
                state.serialize_field("data", outputs)?;
            }
            Self::Overview(overview) => {
                state.serialize_field("event", "overview")?;
                state.serialize_field("data", overview)?;
            }
            Self::Unknown { event, data } => {
                state.serialize_field("event", event)?;
                state.serialize_field("data", data)?;
            }
        }
        state.end()
    }
}

/// Typed action request sent to Umbriel over IPC (`{"cmd":"action","action":"...",...}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UmbrielAction {
    WorkspaceSwitch {
        workspace: u32,
        output: Option<String>,
    },
    /// Switches to the workspace with this name and creates it when it does not exist.
    WorkspaceOpen {
        name: String,
    },
    WorkspaceNext,
    WorkspacePrevious,
    WorkspaceSetLayout {
        layout: &'static str,
    },
    WindowToggleFloating {
        window: String,
    },
    OverviewOpen,
    OverviewClose,
    WindowFocus {
        window: String,
    },
    Spawn {
        command: String,
    },
    SessionQuit,
}

#[derive(Serialize)]
struct ActionEnvelope<'a> {
    cmd: &'static str,
    #[serde(flatten)]
    body: ActionBody<'a>,
}

#[derive(Serialize)]
#[serde(tag = "action", rename_all = "kebab-case")]
enum ActionBody<'a> {
    WorkspaceSwitch {
        workspace: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        output: Option<&'a str>,
    },
    #[serde(rename = "workspace-switch")]
    WorkspaceOpen {
        workspace: &'a str,
        create: bool,
    },
    WorkspaceNext,
    WorkspacePrevious,
    WorkspaceSetLayout {
        layout: &'static str,
    },
    WindowToggleFloating {
        window: &'a str,
    },
    OverviewOpen,
    OverviewClose,
    WindowFocus {
        window: &'a str,
    },
    Spawn {
        command: &'a str,
    },
    SessionQuit,
}

impl Serialize for UmbrielAction {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let body = match self {
            Self::WorkspaceSwitch { workspace, output } => ActionBody::WorkspaceSwitch {
                workspace: *workspace,
                output: output.as_deref().filter(|s| !s.trim().is_empty()),
            },
            Self::WorkspaceOpen { name } => ActionBody::WorkspaceOpen {
                workspace: name,
                create: true,
            },
            Self::OverviewOpen => ActionBody::OverviewOpen,
            Self::OverviewClose => ActionBody::OverviewClose,
            Self::WorkspaceNext => ActionBody::WorkspaceNext,
            Self::WorkspacePrevious => ActionBody::WorkspacePrevious,
            Self::WorkspaceSetLayout { layout } => ActionBody::WorkspaceSetLayout { layout },
            Self::WindowToggleFloating { window } => ActionBody::WindowToggleFloating { window },
            Self::WindowFocus { window } => ActionBody::WindowFocus { window },
            Self::Spawn { command } => ActionBody::Spawn { command },
            Self::SessionQuit => ActionBody::SessionQuit,
        };

        ActionEnvelope {
            cmd: "action",
            body,
        }
        .serialize(serializer)
    }
}

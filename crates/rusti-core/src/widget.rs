//! Trusted configuration and untrusted display data are deliberately different types.
use serde::{Deserialize, Deserializer, Serialize, de::Error};
use std::collections::BTreeMap;

pub const MAX_WIDGET_BYTES: usize = 8192;

pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct WidgetConfig {
    pub command: Vec<String>,
    pub interval_secs: Option<u64>,
    pub stream: bool,
    pub on_click: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub on_update: Vec<String>,
    pub on_scroll_up: Vec<String>,
    pub on_scroll_down: Vec<String>,
}

pub(crate) fn deserialize_widgets<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<BTreeMap<String, WidgetConfig>, D::Error> {
    let widgets = BTreeMap::<String, WidgetConfig>::deserialize(d)?;
    if widgets.len() > 32 {
        return Err(D::Error::custom("at most 32 widgets are allowed"));
    }
    for (id, w) in &widgets {
        if !valid_id(id) {
            return Err(D::Error::custom("invalid widget id"));
        }
        if (w.stream && w.command.is_empty())
            || w.interval_secs
                .is_some_and(|s| w.stream || w.command.is_empty() || !(1..=86400).contains(&s))
        {
            return Err(D::Error::custom(
                "widget commands use stream = true or interval_secs = 1..86400",
            ));
        }
        if let Some(program) = w.on_update.first()
            && (id != "updates"
                || !w.stream
                || !w.on_click.is_empty()
                || !std::path::Path::new(program).is_absolute())
        {
            return Err(D::Error::custom(
                "on_update requires an absolute executable and an updates stream without on_click",
            ));
        }
        for argv in [
            &w.command,
            &w.on_click,
            &w.on_scroll_up,
            &w.on_scroll_down,
            &w.on_update,
        ] {
            if argv.first().is_some_and(|s| s.trim().is_empty())
                || argv.iter().any(|a| a.contains('\0'))
            {
                return Err(D::Error::custom("invalid widget command arguments"));
            }
        }
    }
    Ok(widgets)
}

pub const MAX_WIDGET_PANEL_SECTIONS: usize = 16;
pub const MAX_WIDGET_PANEL_METERS_PER_SECTION: usize = 16;
pub const MAX_WIDGET_PANEL_TOTAL_METERS: usize = 64;

/// Visual availability or severity state for a widget dashboard panel, section, or meter.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum WidgetPanelState {
    #[default]
    Ready,
    Warning,
    Critical,
    Stale,
    Unavailable,
}

/// Single labeled usage window inside a [`WidgetPanelSection`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WidgetPanelMeter {
    pub label: String,
    /// Optional reset instant, in Unix seconds. Never infer a year from display text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent: Option<u8>,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub state: WidgetPanelState,
}

/// Grouped provider or category section inside a [`WidgetPanel`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WidgetPanelSection {
    pub title: String,
    #[serde(default)]
    pub state: WidgetPanelState,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub meters: Vec<WidgetPanelMeter>,
}

/// Optional structured detail panel expanded when clicking a bar widget without an `on_click` command.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WidgetPanel {
    pub title: String,
    #[serde(default)]
    pub subtitle: String,
    #[serde(default)]
    pub state: WidgetPanelState,
    #[serde(default)]
    pub warning: String,
    #[serde(default)]
    pub sections: Vec<WidgetPanelSection>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WidgetData {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub icon: String,
    #[serde(default)]
    pub tooltip: String,
    #[serde(default)]
    pub class: String,
    #[serde(default)]
    pub percent: Option<u8>,
    #[serde(default = "visible")]
    pub visible: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub panel: Option<Box<WidgetPanel>>,
}
fn visible() -> bool {
    true
}

/// Serde also accepts positional arrays for structs. The public socket is object-only.
/// Forward the map directly so duplicate keys are not silently overwritten.
pub(crate) fn deserialize_object<'de, D: Deserializer<'de>>(d: D) -> Result<WidgetData, D::Error> {
    use serde::de::{MapAccess, Visitor, value::MapAccessDeserializer};
    struct Object;
    impl<'de> Visitor<'de> for Object {
        type Value = WidgetData;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a widget JSON object")
        }
        fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<WidgetData, M::Error> {
            WidgetData::deserialize(MapAccessDeserializer::new(map))
        }
    }
    d.deserialize_map(Object)
}

/// A bounded single-line label with no controls or direction overrides.
pub fn valid_panel_text(text: &str, max_bytes: usize, require_non_empty: bool) -> bool {
    if text.len() > max_bytes {
        return false;
    }
    if require_non_empty && text.trim().is_empty() {
        return false;
    }
    !text.chars().any(|ch| {
        ch.is_control()
            || matches!(
                ch,
                '\u{061c}'
                    | '\u{200b}'..='\u{200f}'
                    | '\u{202a}'..='\u{202e}'
                    | '\u{2066}'..='\u{2069}'
                    | '\u{feff}'
            )
    })
}

impl WidgetPanel {
    fn validate(&self) -> Result<(), &'static str> {
        if !valid_panel_text(&self.title, 64, true)
            || !valid_panel_text(&self.subtitle, 160, false)
            || !valid_panel_text(&self.warning, 160, false)
            || self.sections.len() > MAX_WIDGET_PANEL_SECTIONS
        {
            return Err("invalid widget panel field or size");
        }
        let mut total_meters = 0usize;
        for section in &self.sections {
            if !valid_panel_text(&section.title, 64, true)
                || !valid_panel_text(&section.summary, 96, false)
                || section.meters.len() > MAX_WIDGET_PANEL_METERS_PER_SECTION
            {
                return Err("invalid widget panel section");
            }
            total_meters = total_meters.saturating_add(section.meters.len());
            if total_meters > MAX_WIDGET_PANEL_TOTAL_METERS {
                return Err("too many widget panel meters");
            }
            for meter in &section.meters {
                if !valid_panel_text(&meter.label, 64, true)
                    || !valid_panel_text(&meter.detail, 128, false)
                    || meter
                        .reset_at
                        .is_some_and(|s| !(0..=253_402_300_799).contains(&s))
                    || meter.percent.is_some_and(|p| p > 100)
                {
                    return Err("invalid widget panel meter");
                }
            }
        }
        Ok(())
    }
}

impl WidgetData {
    pub fn parse(json: &str) -> Result<Self, &'static str> {
        if json.len() > MAX_WIDGET_BYTES || !json.trim_start().starts_with('{') {
            return Err("expected a widget JSON object of at most 8192 bytes");
        }
        let data: Self = serde_json::from_str(json).map_err(|_| "invalid widget JSON")?;
        data.validate()?;
        Ok(data)
    }

    /// Check at the daemon too: callers can write to the socket without using rustictl.
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.text.len() > 256
            || self.text.chars().any(char::is_control)
            || self.tooltip.len() > 1024
            || self.tooltip.contains('\0')
            || (!self.class.is_empty() && !valid_id(&self.class))
            || self.icon.len() > 128
            || !self
                .icon
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
            || self.percent.is_some_and(|p| p > 100)
        {
            return Err("invalid widget field or size");
        }
        if let Some(panel) = &self.panel {
            panel.validate()?;
        }
        Ok(())
    }
}

//! Only typed controls are accepted. Timer names are display text, never commands.
use serde::{Deserialize, Deserializer, Serialize};

pub const MAX_TILES: usize = 12;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Control {
    Wifi,
    Bluetooth,
    Quiet,
    Power,
    Caffeine,
    LidAwake,
    Microphone,
    Sound,
    Overview,
    Projects,
    Agents,
    Files,
    Tasks,
    Spaces,
    Desk,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TimerKind {
    Focus,
    Quiet,
    Caffeine,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Timer {
    pub timer: TimerKind,
    pub label: String,
    pub minutes: u16,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Tile {
    Builtin(Control),
    Timer(Timer),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Panel {
    #[serde(deserialize_with = "tiles")]
    pub tiles: Vec<Tile>,
}

impl Default for Panel {
    fn default() -> Self {
        use Control::*;
        Self {
            tiles: [Wifi, Bluetooth, Quiet, Power, Caffeine, LidAwake]
                .into_iter()
                .map(Tile::Builtin)
                .collect(),
        }
    }
}

impl Panel {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.tiles.len() > MAX_TILES {
            return Err("Use up to 12 quick controls.");
        }
        for (i, tile) in self.tiles.iter().enumerate() {
            let previous = &self.tiles[..i];
            match tile {
                Tile::Builtin(_) if previous.contains(tile) => {
                    return Err("Control already added.");
                }
                Tile::Timer(t) => {
                    if !(1..=1440).contains(&t.minutes) {
                        return Err("Choose 1 to 1440 minutes.");
                    }
                    if t.label.trim() != t.label
                        || t.label.is_empty()
                        || t.label.chars().count() > 24
                        || t.label.chars().any(|c| {
                            c.is_control()
                                || matches!(c,'\u{2028}'..='\u{202e}'|'\u{2066}'..='\u{2069}')
                        })
                    {
                        return Err("Use a single-line name of up to 24 characters.");
                    }
                    if previous.iter().any(|old| matches!(old,Tile::Timer(other) if other.label.to_lowercase()==t.label.to_lowercase())) {
                        return Err("Choose a different timer name.");
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}

fn tiles<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Tile>, D::Error> {
    let panel = Panel {
        tiles: Vec::deserialize(d)?,
    };
    panel.validate().map_err(serde::de::Error::custom)?;
    Ok(panel.tiles)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProjectColor {
    #[default]
    Auto,
    Lavender,
    Sky,
    Mint,
    Amber,
    Rose,
    Coral,
    Off,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;

    #[test]
    fn original_order_is_the_default_and_all_tiles_can_be_removed() {
        let c: Config = toml::from_str("[bar]\nwidth=36").expect("legacy");
        assert_eq!(c.control_center.tiles.len(), 6);
        assert_eq!(c.control_center.tiles[4], Tile::Builtin(Control::Caffeine));
        let c: Config = toml::from_str("[control_center]\ntiles=[]").expect("empty");
        assert!(c.control_center.tiles.is_empty());
    }
    #[test]
    fn reject_unknown_duplicate_and_invalid_tiles() {
        for value in [
            "'wifi','wifi'",
            "'logout'",
            "{timer='focus', label='A', minutes=0}",
            "{timer='quiet', label='A', minutes=-1}",
            "{timer='caffeine', label='A', minutes=65536}",
            "{timer='quiet', label='A', minutes=1441}",
            "{timer='focus', label=' ', minutes=15}",
            "{timer='quiet', label='A', minutes=30, command='foo'}",
            "{timer='focus', label='ABC', minutes=1},{timer='quiet', label='abc', minutes=3}",
            "'wifi','bluetooth','quiet','power','caffeine','lid-awake','microphone','sound','overview','projects','agents','files','desk'",
        ] {
            assert!(
                toml::from_str::<Config>(&format!("[control_center]\ntiles=[{value}]")).is_err(),
                "{value}"
            );
        }
        assert!(
            toml::from_str::<Config>("[launcher.project_colors]\nExample='red; padding: 1px'")
                .is_err()
        );
    }
}

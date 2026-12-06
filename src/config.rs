//! `%APPDATA%\BluGHub\BluGHub.toml`.
//!
//! Hand-editable, and every field defaults, so a partial file still loads.
//! A file that fails to parse is reported and the app runs on defaults, but
//! nothing is ever saved over it. Saving from the settings window writes the
//! whole file afresh (hand-written comments do not survive) and keeps the
//! version it replaces as `BluGHub.toml.bak`.

use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::input::ButtonAction;

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub settings: Settings,
    pub keyboard: Keyboard,
    pub headset: Headset,
    pub prox2: ProX2,
    /// For the G-keys, by name.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub macros: Vec<crate::gkeys::Macro>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Keyboard {
    pub lighting: KeyboardLighting,
    pub gkeys: crate::gkeys::GKeys,
    pub power: KeyboardPower,
}

/// When the G915's lighting dims and goes off. Unset: the keyboard's own
/// timers (it forgets ours at a power cycle, so they are sent at every
/// connect and wake), and blu-ghub's layout never dims.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct KeyboardPower {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dim: Option<Dim>,
    /// Seconds without a key press until the keyboard switches its
    /// lighting off (its own sleep, 0x8071 fn7).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lights_off_after: Option<u32>,
}

/// Dimming when idle. blu-ghub's layout fades to `to` % over `fade`
/// seconds once nothing (keyboard or mouse) was touched for `after`
/// seconds; with its stored layout the keyboard dims by itself after
/// `after` seconds without a key, to its own level.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Dim {
    pub after: u32,
    pub fade: f32,
    pub to: u8,
}

impl Default for Dim {
    fn default() -> Self {
        Dim { after: 60, fade: 3.0, to: 25 }
    }
}

impl KeyboardPower {
    pub const AFTER: std::ops::RangeInclusive<u32> = 5..=3600;
    pub const FADE: std::ops::RangeInclusive<f32> = 0.0..=60.0;
    pub const LIGHTS_OFF: std::ops::RangeInclusive<u32> = 10..=65535;

    fn sanitized(mut self) -> Self {
        if let Some(d) = &mut self.dim {
            d.after = d.after.clamp(*Self::AFTER.start(), *Self::AFTER.end());
            d.fade = if d.fade.is_finite() {
                d.fade.clamp(*Self::FADE.start(), *Self::FADE.end())
            } else {
                Dim::default().fade
            };
            d.to = d.to.min(100);
        }
        if let Some(s) = &mut self.lights_off_after {
            *s = (*s).clamp(*Self::LIGHTS_OFF.start(), *Self::LIGHTS_OFF.end());
        }
        self
    }
}

/// A per-key layout for the G915, by key name ([`crate::keymap`]), and
/// whether blu-ghub keeps it shown.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct KeyboardLighting {
    pub show: ShowLayout,
    pub keys: std::collections::BTreeMap<String, crate::lighting::Rgb>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShowLayout {
    /// The layout stored in the keyboard; blu-ghub sends nothing.
    #[default]
    Stored,
    /// `keys`, painted at every connect and wake with the lighting claimed
    /// from the keyboard's own effects (in its RAM only).
    Layout,
}

impl KeyboardLighting {
    /// The layout as (zone, colour), for the keyboard.
    pub fn frame(&self) -> Vec<(u8, crate::lighting::Rgb)> {
        self.keys
            .iter()
            .filter_map(|(k, c)| crate::keymap::by_name(k).map(|key| (key.zone, *c)))
            .collect()
    }

    /// What blu-ghub keeps shown: `None` leaves the keyboard to its own.
    pub fn shown(&self) -> Option<Vec<(u8, crate::lighting::Rgb)>> {
        (self.show == ShowLayout::Layout && !self.keys.is_empty()).then(|| self.frame())
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Headset {
    pub buttons: HeadsetButtons,
    pub lighting: crate::lighting::HeadsetLighting,
    /// How much of the microphone the headset plays back, set each time it
    /// switches on; unset (never configured) leaves the headset's own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sidetone: Option<Sidetone>,
    /// The equaliser Windows plays the headset through (Logitech's audio
    /// processing): a gain in dB for each of its 10 bands, 40 Hz up. Unset
    /// leaves it as it is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub equaliser: Option<Vec<f32>>,
    /// Equaliser curves saved by name, offered beside blu-ghub's own.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub eq_presets: Vec<EqPreset>,
}

/// The PRO X 2 LIGHTSPEED headset. Each setting is sent when the headset
/// connects, and only if it holds another value; unset leaves its own.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ProX2 {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sidetone: Option<Sidetone>,
    /// Minutes without sound before it turns itself off; 0 never.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_off_minutes: Option<u8>,
    /// The headset's own equaliser: whole dB for each of its bands, 80 Hz
    /// up, sent each time it connects (it forgets it when switched off).
    /// Unset: the headset's own, the curve it starts with.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub equaliser: Option<Vec<f32>>,
    /// Equaliser curves saved by name, for its bands.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub eq_presets: Vec<EqPreset>,
}

impl ProX2 {
    /// What the settings window offers for `auto_off_minutes`.
    pub const AUTO_OFF: [u8; 9] = [0, 5, 10, 15, 20, 30, 45, 60, 90];
}

/// An equaliser curve saved by name: a gain in dB for each band.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EqPreset {
    pub name: String,
    pub gains: Vec<f32>,
}

/// The headset's sidetone: on, `level` (0-100) is set at each power-on;
/// off, 0 is, and `level` is kept for when it is on again. The file may
/// also hold a plain number (`sidetone = 30`), which is on at that level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "SidetoneFile")]
pub struct Sidetone {
    pub on: bool,
    pub level: u8,
}

impl Sidetone {
    /// What the headset is to be set to.
    pub fn applied(self) -> u8 {
        if self.on { self.level.min(100) } else { 0 }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SidetoneFile {
    Level(u8),
    Table {
        #[serde(default = "yes")]
        on: bool,
        #[serde(default)]
        level: u8,
    },
}

fn yes() -> bool {
    true
}

impl From<SidetoneFile> for Sidetone {
    fn from(f: SidetoneFile) -> Self {
        match f {
            SidetoneFile::Level(level) => Sidetone { on: true, level },
            SidetoneFile::Table { on, level } => Sidetone { on, level },
        }
    }
}

/// What the G935's G1-G3 do while blu-ghub runs. By default nothing is
/// taken over: the buttons do what the headset's own firmware does with
/// them, and the headset handles its microphone mute by itself.
///
/// Setting any button takes all three over (the headset hands over all or
/// none), and with them the mute button and the boom, which blu-ghub then
/// turns into muting the microphone in Windows. A button left at `default`
/// then does nothing.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HeadsetButtons {
    pub g1: ButtonAction,
    pub g2: ButtonAction,
    pub g3: ButtonAction,
}

impl HeadsetButtons {
    pub fn as_array(&self) -> [ButtonAction; 3] {
        [self.g1, self.g2, self.g3]
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Below this, a device's battery raises a notification (0 = never).
    pub low_battery_percent: u8,
    /// How often a connected device's battery is read when it has not
    /// reported a change by itself, in minutes. Both devices also report on
    /// their own; this is the fallback.
    pub battery_check_minutes: u64,
    pub log_retention_days: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self { low_battery_percent: 15, battery_check_minutes: 30, log_retention_days: 7 }
    }
}

impl Config {
    /// Clamp hand-edited values into sane ranges, saying so in the log.
    pub fn sanitized(mut self) -> Config {
        let s = &mut self.settings;
        let clamp = |name: &str, v: u64, lo: u64, hi: u64| -> u64 {
            let c = v.clamp(lo, hi);
            if c != v {
                tracing::warn!("config: {name} = {v} is out of range; using {c}");
            }
            c
        };
        s.low_battery_percent =
            clamp("low_battery_percent", s.low_battery_percent as u64, 0, 100) as u8;
        s.battery_check_minutes = clamp("battery_check_minutes", s.battery_check_minutes, 5, 1440);
        s.log_retention_days = clamp("log_retention_days", s.log_retention_days, 1, 3650);
        self.keyboard.power = self.keyboard.power.sanitized();
        self.keyboard.lighting.keys.retain(|name, _| {
            let known = crate::keymap::by_name(name).is_some();
            if !known {
                tracing::warn!("config: keyboard.lighting.keys: no key called {name:?}; left out");
            }
            known
        });
        for s in [&mut self.headset.sidetone, &mut self.prox2.sidetone].into_iter().flatten() {
            s.level = s.level.min(100);
        }
        let gains = |eq: &mut Vec<f32>| {
            eq.resize(10, 0.0);
            for g in eq.iter_mut() {
                *g = if g.is_finite() { g.clamp(-12.0, 12.0) } else { 0.0 };
            }
        };
        if let Some(eq) = &mut self.headset.equaliser {
            gains(eq);
        }
        let whole = |eq: &mut Vec<f32>| {
            eq.truncate(32);
            for g in eq.iter_mut() {
                *g = if g.is_finite() { g.round().clamp(-12.0, 12.0) + 0.0 } else { 0.0 };
            }
        };
        if let Some(eq) = &mut self.prox2.equaliser {
            whole(eq);
        }
        let mut names = std::collections::HashSet::new();
        self.prox2.eq_presets.retain_mut(|p| {
            p.name = p.name.trim().to_owned();
            let keep = !p.name.is_empty() && names.insert(p.name.to_lowercase());
            if !keep {
                tracing::warn!("config: prox2.eq_presets: {:?} unnamed or twice; left out", p.name);
            }
            whole(&mut p.gains);
            keep
        });
        let mut names = std::collections::HashSet::new();
        self.headset.eq_presets.retain_mut(|p| {
            p.name = p.name.trim().to_owned();
            let keep = !p.name.is_empty() && names.insert(p.name.to_lowercase());
            if !keep {
                tracing::warn!(
                    "config: headset.eq_presets: {:?} unnamed or twice; left out",
                    p.name
                );
            }
            gains(&mut p.gains);
            keep
        });
        let l = &mut self.headset.lighting;
        l.sides = l.sides.map(|z| z.sanitized());
        l.logo = l.logo.map(|z| z.sanitized());
        self
    }

    /// Write to `path` atomically: a temporary file in the same directory,
    /// then a rename (across volumes a rename is a copy, and not atomic).
    /// The version replaced is copied to `<name>.bak` first: atomicity
    /// guards against a torn write, not against a well-formed wrong one.
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let text = toml::to_string_pretty(self).context("writing the settings out")?;
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
        // Best effort: a backup that cannot be made must not stop the save.
        if path.exists()
            && let Err(e) = std::fs::copy(path, backup_path(path))
        {
            tracing::warn!("could not back up {}: {e}", path.display());
        }
        std::fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))
    }

    /// A missing file is a first run: defaults. An unreadable or invalid one
    /// is an error, so the caller can say so and refuse to overwrite it.
    pub fn load(path: &Path) -> Result<Config> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Config::default()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
        };
        toml::from_str(&text).with_context(|| format!("parsing {}", path.display()))
    }
}

/// `<name>.bak` beside `path`.
pub fn backup_path(path: &Path) -> std::path::PathBuf {
    let name = path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
    path.with_file_name(format!("{name}.bak"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_config_reads_back_the_same_and_keeps_a_backup() {
        let dir = std::env::temp_dir().join(format!("blughub-test-{}", std::process::id()));
        let path = dir.join("BluGHub.toml");
        let mut c = Config::default();
        c.settings.low_battery_percent = 25;
        c.headset.buttons.g2 = ButtonAction::NextTrack;
        c.save(&path).unwrap();
        assert_eq!(Config::load(&path).unwrap(), c);
        c.settings.low_battery_percent = 30;
        c.save(&path).unwrap();
        assert_eq!(Config::load(&path).unwrap(), c);
        assert_eq!(Config::load(&backup_path(&path)).unwrap().settings.low_battery_percent, 25);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_missing_file_is_the_defaults() {
        let c = Config::load(Path::new(r"C:\does\not\exist\BluGHub.toml")).unwrap();
        assert_eq!(c, Config::default());
    }

    #[test]
    fn a_partial_file_keeps_the_other_defaults() {
        let c: Config = toml::from_str("[settings]\nlow_battery_percent = 25\n").unwrap();
        assert_eq!(c.settings.low_battery_percent, 25);
        assert_eq!(c.settings.battery_check_minutes, 30);
    }

    #[test]
    fn out_of_range_values_are_clamped() {
        let c: Config = toml::from_str(
            "[settings]\nlow_battery_percent = 250\nbattery_check_minutes = 0\nlog_retention_days = 0\n",
        )
        .unwrap();
        let s = c.sanitized().settings;
        assert_eq!(
            (s.low_battery_percent, s.battery_check_minutes, s.log_retention_days),
            (100, 5, 1)
        );
    }

    #[test]
    fn headset_buttons_read_from_the_file() {
        let c: Config =
            toml::from_str("[headset.buttons]\ng1 = \"next_track\"\ng3 = \"disabled\"\n").unwrap();
        assert_eq!(c.headset.buttons.g1, ButtonAction::NextTrack);
        assert_eq!(c.headset.buttons.g2, ButtonAction::Default);
        assert_eq!(c.headset.buttons.g3, ButtonAction::Off);
    }

    #[test]
    fn the_default_config_carries_no_colours_macros_or_overrides() {
        let c = Config::default();
        assert_eq!(c.headset.buttons.as_array(), [ButtonAction::Default; 3]);
        assert!(c.keyboard.lighting.keys.is_empty());
        assert_eq!(c.headset.lighting, Default::default());
    }

    #[test]
    fn the_stored_layout_is_the_default_and_an_empty_one_is_never_shown() {
        let c: Config = toml::from_str("[keyboard.lighting.keys]\nesc = \"#102030\"\n").unwrap();
        assert_eq!(c.keyboard.lighting.show, ShowLayout::Stored);
        assert_eq!(c.keyboard.lighting.shown(), None);
        let c: Config = toml::from_str("[keyboard.lighting]\nshow = \"layout\"\n").unwrap();
        assert_eq!(c.keyboard.lighting.shown(), None);
        let c: Config = toml::from_str(
            "[keyboard.lighting]\nshow = \"layout\"\n[keyboard.lighting.keys]\nesc = \"#102030\"\n",
        )
        .unwrap();
        assert_eq!(c.keyboard.lighting.shown().unwrap()[0].0, 0x26);
    }

    #[test]
    fn key_colours_read_and_unknown_keys_are_left_out() {
        let c: Config = toml::from_str(
            "[keyboard.lighting.keys]\nesc = \"#102030\"\nnot_a_key = \"#405060\"\n",
        )
        .unwrap();
        let keys = c.sanitized().keyboard.lighting.keys;
        assert_eq!(keys.len(), 1);
        assert_eq!(keys["esc"].to_string(), "#102030");
    }

    #[test]
    fn every_action_name_reads() {
        for name in [
            "default",
            "off",
            "play_pause",
            "stop",
            "next_track",
            "previous_track",
            "mute",
            "volume_up",
            "volume_down",
        ] {
            let text = format!("[headset.buttons]\ng2 = \"{name}\"\n");
            assert!(toml::from_str::<Config>(&text).is_ok(), "{name}");
        }
    }

    #[test]
    fn action_names_are_lower_case_only() {
        assert!(toml::from_str::<Config>("[headset.buttons]\ng2 = \"PlayPause\"\n").is_err());
    }

    #[test]
    fn the_readme_example_reads() {
        let readme = include_str!("../README.md");
        let start = readme.find("```toml").unwrap();
        let body = &readme[start..];
        let body = &body[body.find('\n').unwrap() + 1..];
        let text = &body[..body.find("```").unwrap()];
        let c: Config = toml::from_str(text).unwrap();
        assert!(c.keyboard.gkeys.wanted());
        assert!(c.macros.iter().all(|m| m.problems().is_empty()));
        assert_eq!(c.clone().sanitized(), c);
    }

    #[test]
    fn sidetone_off_means_zero_and_a_plain_number_means_on() {
        let c: Config = toml::from_str("[headset]\nsidetone = 30\n").unwrap();
        assert_eq!(c.headset.sidetone, Some(Sidetone { on: true, level: 30 }));
        let c: Config = toml::from_str("[headset.sidetone]\non = false\nlevel = 40\n").unwrap();
        let s = c.headset.sidetone.unwrap();
        assert_eq!((s.level, s.applied()), (40, 0));
        assert_eq!(Config::default().headset.sidetone, None);
        let again: Config = toml::from_str(&toml::to_string(&c).unwrap()).unwrap();
        assert_eq!(again, c);
    }

    #[test]
    fn the_pro_x_2_leaves_the_headsets_own_settings_unless_set() {
        assert_eq!(Config::default().prox2, ProX2::default());
        assert!(!toml::to_string(&Config::default()).unwrap().contains("prox2."));
        let c: Config = toml::from_str("[prox2]\nsidetone = 150\nauto_off_minutes = 0\n").unwrap();
        let c = c.sanitized();
        assert_eq!(c.prox2.sidetone, Some(Sidetone { on: true, level: 100 }));
        assert_eq!(c.prox2.auto_off_minutes, Some(0));
        assert_eq!(c.prox2.equaliser, None);
    }

    #[test]
    fn the_pro_x_2s_equaliser_is_whole_db_within_range() {
        let c: Config =
            toml::from_str("[prox2]\nequaliser = [2.6, -20.0, 0.4, 13.0, -0.4]\n").unwrap();
        assert_eq!(c.sanitized().prox2.equaliser, Some(vec![3.0, -12.0, 0.0, 12.0, 0.0]));
    }

    #[test]
    fn keyboard_power_reads_and_is_kept_in_range() {
        let c: Config = toml::from_str(
            "[keyboard.power]
lights_off_after = 1

[keyboard.power.dim]
after = 99999
             fade = -1.0
to = 150
",
        )
        .unwrap();
        let p = c.sanitized().keyboard.power;
        assert_eq!(p.lights_off_after, Some(10));
        assert_eq!(p.dim, Some(Dim { after: 3600, fade: 0.0, to: 100 }));
        let c: Config = toml::from_str(
            "[keyboard.power.dim]
after = 30
",
        )
        .unwrap();
        assert_eq!(c.keyboard.power.dim, Some(Dim { after: 30, ..Dim::default() }));
        assert_eq!(Config::default().keyboard.power, KeyboardPower::default());
        let again: Config = toml::from_str(&toml::to_string(&c).unwrap()).unwrap();
        assert_eq!(again, c);
    }

    #[test]
    fn eq_presets_are_named_once_and_kept_in_range() {
        let c: Config = toml::from_str(
            "[headset]\nequaliser = [1.0]\n\n[[headset.eq_presets]]\nname = \" Night \"\ngains = \
             [20.0, -3.5]\n\n[[headset.eq_presets]]\nname = \"night\"\ngains = []\n\n\
             [[headset.eq_presets]]\nname = \"\"\ngains = []\n",
        )
        .unwrap();
        let c = c.sanitized();
        assert_eq!(c.headset.eq_presets.len(), 1);
        let p = &c.headset.eq_presets[0];
        assert_eq!(p.name, "Night");
        assert_eq!(p.gains.len(), 10);
        assert_eq!(p.gains[..3], [12.0, -3.5, 0.0]);
        let again: Config = toml::from_str(&toml::to_string(&c).unwrap()).unwrap();
        assert_eq!(again, c);
        assert!(Config::default().headset.eq_presets.is_empty());
    }

    #[test]
    fn a_broken_file_is_an_error_not_an_empty_config() {
        assert!(toml::from_str::<Config>("[settings\nlow_battery_percent = ").is_err());
    }
}

//! The few things the app should remember between launches.
//!
//! One plain `key = value` file, read at start and rewritten when a value
//! changes. Nothing clever about it: unknown lines are ignored, and a
//! missing or unreadable file simply means defaults.

use std::path::PathBuf;

/// How far the instrument's ramp really moves per K/min commanded. On
/// this unit (22C, firmware 3.39F) it is 0.84 — the same in every ramp
/// ever logged: heating and cooling, 2.9–6 K/min commanded, 80–340 K
/// (seven ramps from 2026-09-30 to 2026-12-15, all within 0.841–0.849).
/// The app divides commanded rates by it, so that ramps move at the rate
/// that was asked for.
pub const DEFAULT_RAMP_SCALE: f64 = 0.84;
/// what counts as a plausible value at all — a typo guard for the file
/// and for the settings field alike
pub const RAMP_SCALE_RANGE: (f64, f64) = (0.3, 1.5);

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub ramp_scale: f64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            ramp_scale: DEFAULT_RAMP_SCALE,
        }
    }
}

impl Settings {
    /// `~/Library/Application Support/cryocon-gui/settings.conf`
    pub fn path() -> Option<PathBuf> {
        std::env::var("HOME").ok().map(|home| {
            PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("cryocon-gui")
                .join("settings.conf")
        })
    }

    /// The saved settings, or the defaults when there are none (or the
    /// file cannot be read — that is not worth interrupting anybody for).
    pub fn load() -> Settings {
        Settings::path()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .map(|text| Settings::parse(&text))
            .unwrap_or_default()
    }

    pub fn save(&self) -> std::io::Result<()> {
        // no home to remember it in: nothing to do, and no reason to fail
        let Some(path) = Settings::path() else {
            return Ok(());
        };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(path, self.render())
    }

    /// One `key = value` per line; `#` starts a comment.
    pub fn parse(text: &str) -> Settings {
        let mut s = Settings::default();
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or("").trim();
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let (key, value) = (key.trim(), value.trim());
            // a key from another version is simply left alone
            if key == "ramp_scale"
                && let Ok(v) = value.parse::<f64>()
                && (RAMP_SCALE_RANGE.0..=RAMP_SCALE_RANGE.1).contains(&v)
            {
                s.ramp_scale = v;
            }
        }
        s
    }

    pub fn render(&self) -> String {
        format!(
            "# cryocon-gui settings — written by the app; edited by hand at your own risk\n\
             # ramp_scale: how far the instrument's ramp really moves per K/min commanded\n\
             ramp_scale = {:.4}\n",
            self.ramp_scale
        )
    }
}

// --------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_written_file_reads_back() {
        let saved = Settings { ramp_scale: 0.837 };
        let text = saved.render();
        assert_eq!(Settings::parse(&text), saved);
    }

    #[test]
    fn missing_unknown_and_broken_lines_mean_defaults() {
        assert_eq!(Settings::parse(""), Settings::default());
        assert_eq!(
            Settings::parse("# only a comment\nfrom_the_future = 1\nramp_scale = abc\n"),
            Settings::default()
        );
        // out of range: not trusted
        assert_eq!(Settings::parse("ramp_scale = 8.4\n"), Settings::default());
        // a good line still counts when others are broken
        assert_eq!(
            Settings::parse("x = ?\nramp_scale=0.9 # measured\n").ramp_scale,
            0.9
        );
    }

    #[test]
    fn round_trip_through_a_file() {
        let dir = std::env::temp_dir().join(format!("cryocon-settings-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("settings.conf");
        let saved = Settings { ramp_scale: 0.9 };
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, saved.render()).unwrap();
        assert_eq!(
            Settings::parse(&std::fs::read_to_string(&path).unwrap()),
            saved
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

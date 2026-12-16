//! CSV logging, byte-compatible with the bash `cryocon.sh` logs so that
//! `match_temps.py` and `plot_ramp.py` keep working unchanged.
//!
//! Header (identical to cryocon.sh):
//!   timestamp,event,setpoint_loop1_K,setpoint_loop2_K,input_A_K,input_B_K
//! Filenames: cryocon_YYYYMMDD_HHMMSS.csv in a user-chosen folder.
//!
//! A reading is stamped with the moment it was *taken*, an action with the
//! moment it happened — never with the moment the row happens to be
//! written. Rows can still arrive late (the UI thread writes them), but
//! their timestamps are then still true and the file stays in order.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::device::Snapshot;

pub struct CsvLog {
    file: File,
    pub path: PathBuf,
}

fn fmt(v: Option<f64>) -> String {
    match v {
        // six decimals mirrors the instrument's own answer format
        Some(x) => format!("{x:.6}"),
        None => "?".to_string(), // same placeholder as the bash log
    }
}

fn stamp(at: SystemTime) -> String {
    chrono::DateTime::<chrono::Local>::from(at)
        .format("%Y-%m-%d %H:%M:%S")
        .to_string()
}

impl CsvLog {
    pub fn create(dir: &Path) -> std::io::Result<Self> {
        fs::create_dir_all(dir)?;
        let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
        let path = dir.join(format!("cryocon_{stamp}.csv"));
        let mut file = File::create(&path)?;
        writeln!(
            file,
            "timestamp,event,setpoint_loop1_K,setpoint_loop2_K,input_A_K,input_B_K"
        )?;
        Ok(Self { file, path })
    }

    /// Append one row for a *reading*, stamped with the reading's own time
    /// (`Snapshot::at`). Rows used to be stamped when they were written, so
    /// whenever the UI thread was held up — for minutes, under macOS App
    /// Nap — a backlog of readings landed under a single timestamp
    /// (2026-12-08: forty minutes of them).
    pub fn sample(&mut self, event: &str, s: &Snapshot) {
        self.write(s.at, event, s);
    }

    /// Append one row for something the app just did, stamped now.
    pub fn event(&mut self, event: &str, s: &Snapshot) {
        self.write(SystemTime::now(), event, s);
    }

    fn write(&mut self, at: SystemTime, event: &str, s: &Snapshot) {
        let ts = stamp(at);
        let _ = writeln!(
            self.file,
            "{ts},{event},{},{},{},{}",
            fmt(s.setpoint_1),
            "?", // loop 2 has no meaning on this instrument; keep the column
            fmt(s.t_a),
            fmt(s.t_b),
        );
        let _ = self.file.flush();
    }
}

// --------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    /// A private folder per test: the file name only has one-second
    /// resolution, and parallel tests must not share a file.
    fn fresh_log(tag: &str) -> (CsvLog, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "cryocon-log-test-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let log = CsvLog::create(&dir).unwrap();
        let path = log.path.clone();
        (log, path)
    }

    fn rows(path: &Path) -> Vec<String> {
        let mut text = String::new();
        File::open(path).unwrap().read_to_string(&mut text).unwrap();
        text.lines().skip(1).map(str::to_string).collect()
    }

    /// Two readings taken at different moments keep those moments even
    /// when they are written back-to-back — the exact case of the UI
    /// thread catching up after a stall.
    #[test]
    fn readings_keep_their_own_time_when_written_late() {
        let (mut log, path) = fresh_log("late");
        let t = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_800_000_000);
        for i in 0..3 {
            let s = Snapshot {
                at: t + std::time::Duration::from_secs(i * 60),
                t_a: Some(100.0 + i as f64),
                ..Snapshot::default()
            };
            log.sample("poll loop1 T=… sp=…", &s); // all three "written now"
        }
        let stamps: Vec<String> = rows(&path)
            .iter()
            .map(|r| r[..19].to_string())
            .collect();
        let want: Vec<String> = (0..3)
            .map(|i| stamp(t + std::time::Duration::from_secs(i * 60)))
            .collect();
        assert_eq!(stamps, want);
        assert_ne!(stamps[0], stamps[1], "one minute apart must not collapse");
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// An action is stamped when it is written (which is when it happens).
    #[test]
    fn actions_are_stamped_now() {
        let (mut log, path) = fresh_log("now");
        let s = Snapshot {
            at: SystemTime::UNIX_EPOCH, // long ago: must NOT be used
            setpoint_1: Some(298.0),
            ..Snapshot::default()
        };
        log.event("control on", &s);
        let rows = rows(&path);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].starts_with(&stamp(SystemTime::now())[..17]), "{}", rows[0]);
        assert!(rows[0].contains(",control on,298.000000,?,?"), "{}", rows[0]);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}

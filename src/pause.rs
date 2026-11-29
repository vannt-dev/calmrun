//! `calmrun pause` / `calmrun resume`: no waiting job starts while the machine is paused.
//!
//! The pause is one small file, `pause.json`, in the state directory (not in a queue's
//! `state.json`): it holds for every queue, and a calmrun that does not know pauses neither
//! honours nor drops it. It always has an end (`until_ms`), so a forgotten pause lapses by
//! itself; nothing has to remove the file. It is written and removed under `machine.lock`,
//! which every admission holds, so no job starts after `calmrun pause` has returned.

use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The file in the state directory.
const FILE: &str = "pause.json";
/// `calmrun pause` without a duration.
pub const DEFAULT_MS: u64 = 60 * 60_000;
/// Attempts to read or replace the file while Windows briefly holds it open.
const RETRIES: u64 = 20;
const BACKOFF_MS: u64 = 10;

/// A pause in force.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Pause {
    /// The pause ends by itself at this time.
    pub until_ms: u64,
    /// When it was set.
    #[serde(default)]
    pub at_ms: u64,
    /// The calmrun that set it (for display).
    #[serde(default)]
    pub pid: u32,
    /// Why, as given with `--reason`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

fn path(home: &Path) -> PathBuf {
    home.join(FILE)
}

/// The pause in force at `now`, if any. A missing, lapsed or unreadable-as-JSON file is no
/// pause; a file that exists but cannot be read is an error, never "not paused".
pub fn read(home: &Path, now: u64) -> io::Result<Option<Pause>> {
    let mut attempt = 0;
    let bytes = loop {
        match std::fs::read(path(home)) {
            Ok(b) => break b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) if attempt + 1 >= RETRIES => return Err(e),
            Err(_) => {
                attempt += 1;
                std::thread::sleep(Duration::from_millis(BACKOFF_MS * attempt));
            }
        }
    };
    Ok(serde_json::from_slice::<Pause>(&bytes)
        .ok()
        .filter(|p| p.until_ms > now))
}

/// [`read`] for display: an unreadable file counts as no pause.
pub fn current(home: &Path, now: u64) -> Option<Pause> {
    read(home, now).ok().flatten()
}

/// Record a pause (replacing one in force). Call with `machine.lock` held.
pub fn set(home: &Path, pause: &Pause) -> io::Result<()> {
    let tmp = home.join(format!("{FILE}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, serde_json::to_vec(pause).map_err(io::Error::other)?)?;
    let mut last = None;
    for attempt in 0..RETRIES {
        match std::fs::rename(&tmp, path(home)) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last = Some(e);
                std::thread::sleep(Duration::from_millis(BACKOFF_MS * (attempt + 1)));
            }
        }
    }
    let _ = std::fs::remove_file(&tmp);
    Err(last.unwrap_or_else(|| io::Error::other("rename failed")))
}

/// End the pause. Returns the one that was in force at `now`, if any. Call with
/// `machine.lock` held.
pub fn clear(home: &Path, now: u64) -> io::Result<Option<Pause>> {
    let was = read(home, now)?;
    let mut last = None;
    for attempt in 0..RETRIES {
        match std::fs::remove_file(path(home)) {
            Ok(()) => return Ok(was),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(was),
            Err(e) => {
                last = Some(e);
                std::thread::sleep(Duration::from_millis(BACKOFF_MS * (attempt + 1)));
            }
        }
    }
    Err(last.unwrap_or_else(|| io::Error::other("remove failed")))
}

/// A duration as typed: seconds (`90`), or parts with a unit (`90s`, `30m`, `2h`, `1h30m`).
/// More than zero.
pub fn parse_duration(text: &str) -> Result<u64, String> {
    let bad = || format!("\"{text}\" is not a duration: use seconds (90) or units (90s, 30m, 2h, 1h30m)");
    let t = text.trim();
    let mut total: u64 = 0;
    let mut digits = String::new();
    let mut parts = 0;
    for c in t.chars() {
        if c.is_ascii_digit() {
            digits.push(c);
            continue;
        }
        let unit: u64 = match c.to_ascii_lowercase() {
            's' => 1_000,
            'm' => 60_000,
            'h' => 3_600_000,
            _ => return Err(bad()),
        };
        let n: u64 = digits.parse().map_err(|_| bad())?;
        total = n
            .checked_mul(unit)
            .and_then(|v| total.checked_add(v))
            .ok_or_else(bad)?;
        digits.clear();
        parts += 1;
    }
    if !digits.is_empty() {
        // A bare number is seconds, like every other SECS flag; "1h30" is not accepted.
        if parts > 0 {
            return Err(bad());
        }
        let n: u64 = digits.parse().map_err(|_| bad())?;
        total = n.checked_mul(1_000).ok_or_else(bad)?;
    } else if parts == 0 {
        return Err(bad());
    }
    if total == 0 {
        return Err(format!(
            "\"{text}\" is no time at all: to end a pause run `calmrun resume`"
        ));
    }
    Ok(total)
}

/// "45s", "12m", "1h05m": how much longer a pause lasts, rounded up to what a person reads.
pub fn left(ms: u64) -> String {
    let s = ms.div_ceil(1000);
    let m = s.div_ceil(60);
    if s < 60 {
        format!("{s}s")
    } else if m < 60 {
        format!("{m}m")
    } else {
        format!("{}h{:02}m", m / 60, m % 60)
    }
}

/// "the user paused the queue for another 12m (meeting)": the reason a job waits.
pub fn describe(until_ms: u64, reason: Option<&str>, now: u64) -> String {
    let why = reason.map(|r| format!(" ({r})")).unwrap_or_default();
    format!(
        "the queue is paused by the user for another {}{why}",
        left(until_ms.saturating_sub(now))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_are_seconds_or_units() {
        assert_eq!(parse_duration("90"), Ok(90_000));
        assert_eq!(parse_duration("90s"), Ok(90_000));
        assert_eq!(parse_duration("30m"), Ok(1_800_000));
        assert_eq!(parse_duration("2h"), Ok(7_200_000));
        assert_eq!(parse_duration("1h30m"), Ok(5_400_000));
        assert_eq!(parse_duration("1H30M"), Ok(5_400_000));
        for bad in [
            "",
            "m",
            "1h30",
            "1.5h",
            "-5",
            "5 m",
            "2d",
            "soon",
            "99999999999999999999h",
        ] {
            assert!(parse_duration(bad).is_err(), "{bad}");
        }
        let zero = parse_duration("0").unwrap_err();
        assert!(zero.contains("calmrun resume"), "{zero}");
        assert!(parse_duration("0m").is_err());
    }

    #[test]
    fn a_pause_is_read_back_until_it_lapses() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read(dir.path(), 1_000).unwrap(), None);
        let p = Pause {
            until_ms: 5_000,
            at_ms: 1_000,
            pid: 7,
            reason: Some("meeting".into()),
        };
        set(dir.path(), &p).unwrap();
        assert_eq!(read(dir.path(), 4_999).unwrap(), Some(p.clone()));
        // At its end it is over, with the file still there.
        assert_eq!(read(dir.path(), 5_000).unwrap(), None);
        assert!(dir.path().join(FILE).exists());
        // A second one replaces the first.
        let longer = Pause {
            until_ms: 9_000,
            ..p.clone()
        };
        set(dir.path(), &longer).unwrap();
        assert_eq!(read(dir.path(), 6_000).unwrap(), Some(longer.clone()));
        assert_eq!(clear(dir.path(), 6_000).unwrap(), Some(longer));
        assert!(!dir.path().join(FILE).exists());
        assert_eq!(clear(dir.path(), 6_000).unwrap(), None);
    }

    #[test]
    fn a_file_that_is_not_a_pause_is_no_pause() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(FILE), "{ not json").unwrap();
        assert_eq!(read(dir.path(), 1_000).unwrap(), None);
        // A lapsed leftover is cleared without a word.
        assert_eq!(clear(dir.path(), 1_000).unwrap(), None);
        assert!(!dir.path().join(FILE).exists());
    }

    #[test]
    fn the_time_left_reads_like_a_person_says_it() {
        assert_eq!(left(400), "1s");
        assert_eq!(left(45_000), "45s");
        assert_eq!(left(60_000), "1m");
        assert_eq!(left(11 * 60_000 + 1), "12m");
        assert_eq!(left(3_598_600), "1h00m");
        assert_eq!(left(3_600_000), "1h00m");
        assert_eq!(left(65 * 60_000), "1h05m");
        assert_eq!(
            describe(13 * 60_000, Some("meeting"), 60_000),
            "the queue is paused by the user for another 12m (meeting)"
        );
        assert_eq!(
            describe(31_000, None, 1_000),
            "the queue is paused by the user for another 30s"
        );
    }
}

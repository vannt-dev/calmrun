//! Telling the person that a long job ended: a terminal notification (OSC 9 or OSC 777) on
//! the waiting client's terminal, and the optional `notify_command`.

use crate::config::Config;
use crate::queue::Outcome;
use std::io::Write;
use std::path::Path;
use std::process::Stdio;
use std::time::{Duration, Instant};

/// How long calmrun waits for `notify_command` before it exits and leaves it running.
const COMMAND_WAIT: Duration = Duration::from_secs(5);

/// The run's own choice: `--notify` (whatever the run took) or `--no-notify`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Choice {
    #[default]
    Config,
    Always,
    Never,
}

/// `Some(true)` when the job finished with exit 0, `Some(false)` when it failed, `None` when
/// it never ran or a person or agent stopped it (Ctrl+C, `calmrun stop`, a cancelled task).
pub fn ended_ok(out: &Outcome) -> Option<bool> {
    out.job_id?;
    match out.status.as_str() {
        "interrupted" | "cancelled" | "stopped" | "spawn-failed" | "error" | "refused" => None,
        _ => Some(out.code == 0),
    }
}

/// Whether this outcome is worth a notification.
pub fn wanted(cfg: &Config, out: &Outcome, choice: Choice) -> bool {
    if ended_ok(out).is_none() {
        return false;
    }
    match choice {
        Choice::Never => false,
        Choice::Always => true,
        Choice::Config => {
            let took = out.wait_ms.saturating_add(out.run_ms);
            cfg.notify && took as f64 >= cfg.notify_after_s * 1000.0
        }
    }
}

/// `calmrun: cargo test finished (exit 0) in 2m05s` (and `, waited 1m10s` after a wait).
pub fn message(out: &Outcome) -> String {
    let word = if out.code == 0 { "finished" } else { "failed" };
    let mut s = format!(
        "calmrun: {} {word} (exit {}) in {}",
        out.label,
        out.code,
        crate::history::human_ms(out.run_ms)
    );
    if out.wait_ms >= 1000 {
        s += &format!(", waited {}", crate::history::human_ms(out.wait_ms));
    }
    s
}

/// The escape sequence that asks the terminal for a desktop notification, or `None` where
/// it would show as text (a Windows console that is not a terminal emulator).
///
/// OSC 777 (`notify;title;body`) for terminals known to read it rather than OSC 9 (VTE-based
/// ones, rxvt, foot); OSC 9 for the rest (Windows Terminal, iTerm2, WezTerm, Ghostty, kitty).
/// Inside tmux the sequence is wrapped for passthrough.
pub fn osc(text: &str, env: &dyn Fn(&str) -> Option<String>, windows: bool) -> Option<String> {
    let set = |k: &str| env(k).is_some_and(|v| !v.is_empty());
    if windows && !(set("WT_SESSION") || set("TERM_PROGRAM") || set("TERM")) {
        return None;
    }
    let clean: String = text.chars().filter(|c| !c.is_control()).collect();
    let term = env("TERM").unwrap_or_default();
    let seq = if set("VTE_VERSION") || term.starts_with("rxvt") || term.starts_with("foot") {
        let body = clean.strip_prefix("calmrun: ").unwrap_or(&clean);
        format!("\x1b]777;notify;calmrun;{body}\x07")
    } else {
        format!("\x1b]9;{clean}\x07")
    };
    if set("TMUX") {
        return Some(format!("\x1bPtmux;{}\x1b\\", seq.replace('\x1b', "\x1b\x1b")));
    }
    Some(seq)
}

/// Replace `{name}` in `arg` by each value.
pub fn fill(arg: &str, values: &[(&str, String)]) -> String {
    values
        .iter()
        .fold(arg.to_string(), |s, (k, v)| s.replace(&format!("{{{k}}}"), v))
}

/// The values a notify command gets, as `{name}` placeholders and `CALMRUN_NOTIFY_<NAME>`.
pub fn values(out: &Outcome) -> Vec<(&'static str, String)> {
    let status = if out.code == 0 { "finished" } else { "failed" };
    vec![
        ("message", message(out)),
        ("label", out.label.clone()),
        ("status", status.to_string()),
        ("code", out.code.to_string()),
        ("duration", crate::history::human_ms(out.run_ms)),
        ("run_ms", out.run_ms.to_string()),
        ("wait_ms", out.wait_ms.to_string()),
    ]
}

/// The notify command's words: placeholders filled in, except in one string that runs in the
/// shell (a label must not become shell code there; it reads the variables instead).
pub fn command_words(argv: &[String], values: &[(&str, String)]) -> Vec<String> {
    if crate::shell::is_shell_string(argv) {
        return argv.to_vec();
    }
    argv.iter().map(|a| fill(a, values)).collect()
}

/// Notify about `out` as the config and the run's choice say. `stderr_tty`: whether stderr is
/// a terminal (the escape sequence is only written there, so piped output stays clean).
pub fn after_run(cfg: &Config, out: &Outcome, choice: Choice, stderr_tty: bool) {
    if !wanted(cfg, out, choice) {
        return;
    }
    let text = message(out);
    if stderr_tty {
        if let Some(seq) = osc(&text, &|k| std::env::var(k).ok(), cfg!(windows)) {
            let mut err = std::io::stderr().lock();
            let _ = err.write_all(seq.as_bytes());
            let _ = err.flush();
        }
    }
    if !cfg.notify_command.is_empty() {
        if let Err(e) = run_command(&cfg.notify_command, &values(out)) {
            eprintln!("calmrun: notify_command: {e}");
        }
    }
}

/// Start the notify command with the values and wait a little for it.
fn run_command(argv: &[String], values: &[(&str, String)]) -> Result<(), String> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| Path::new(".").to_path_buf());
    let words = command_words(argv, values);
    let mut c = crate::runner::build(&words, &cwd).map_err(|e| e.to_string())?;
    for (k, v) in values {
        c.env(format!("CALMRUN_NOTIFY_{}", k.to_uppercase()), v);
    }
    c.env_remove("CALMRUN_HELD")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut child = c.spawn().map_err(|e| format!("{}: {e}", words[0]))?;
    let start = Instant::now();
    while start.elapsed() < COMMAND_WAIT {
        match child.try_wait() {
            Ok(Some(s)) if s.success() => return Ok(()),
            Ok(Some(s)) => return Err(format!("{} exited {}", words[0], crate::runner::code_of(s))),
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{resolve, FileConfig, Machine};

    fn cfg(file: &str) -> Config {
        let m = Machine {
            logical_cores: 8,
            total_ram: 16 << 30,
        };
        resolve(m, toml::from_str::<FileConfig>(file).unwrap(), &|_| None)
    }

    fn out(code: i32, status: &str, run_ms: u64, wait_ms: u64) -> Outcome {
        Outcome {
            code,
            status: status.into(),
            label: "cargo test".into(),
            run_ms,
            wait_ms,
            job_id: Some(7),
            ..Outcome::default()
        }
    }

    #[test]
    fn only_jobs_that_ran_and_ended_by_themselves() {
        assert_eq!(ended_ok(&out(0, "0", 1, 0)), Some(true));
        assert_eq!(ended_ok(&out(1, "1", 1, 0)), Some(false));
        assert_eq!(ended_ok(&out(124, "timeout", 1, 0)), Some(false));
        assert_eq!(ended_ok(&out(137, "ceiling", 1, 0)), Some(false));
        for s in ["interrupted", "cancelled", "stopped", "spawn-failed"] {
            assert_eq!(ended_ok(&out(130, s, 1, 0)), None, "{s}");
        }
        let never_ran = Outcome {
            job_id: None,
            ..out(75, "wait-timeout", 0, 0)
        };
        assert_eq!(ended_ok(&never_ran), None);
    }

    #[test]
    fn threshold_counts_wait_and_run() {
        let c = cfg("");
        assert!(c.notify, "on by default");
        assert_eq!(c.notify_after_s, 60.0);
        assert!(!wanted(&c, &out(0, "0", 59_000, 0), Choice::Config));
        assert!(wanted(&c, &out(0, "0", 30_000, 30_000), Choice::Config));
        assert!(wanted(&c, &out(0, "0", 10, 0), Choice::Always));
        assert!(!wanted(&c, &out(0, "0", 600_000, 0), Choice::Never));
        let off = cfg("notify = false");
        assert!(!wanted(&off, &out(0, "0", 600_000, 0), Choice::Config));
        assert!(wanted(&off, &out(0, "0", 10, 0), Choice::Always), "--notify wins");
        let zero = cfg("notify_after_s = 0");
        assert!(wanted(&zero, &out(1, "1", 0, 0), Choice::Config));
    }

    #[test]
    fn settings_from_file_and_env() {
        let file: FileConfig = toml::from_str(
            "notify = false\nnotify_after_s = 120\nnotify_command = [\"notify-send\", \"{message}\"]\n",
        )
        .unwrap();
        let m = Machine {
            logical_cores: 8,
            total_ram: 16 << 30,
        };
        let c = resolve(m, file.clone(), &|_| None);
        assert!(!c.notify);
        assert_eq!(c.notify_after_s, 120.0);
        assert_eq!(c.notify_command, ["notify-send", "{message}"]);
        let env = |k: &str| match k {
            "CALMRUN_NOTIFY" => Some("1".to_string()),
            "CALMRUN_NOTIFY_AFTER_S" => Some("5".to_string()),
            _ => None,
        };
        let c = resolve(m, file, &env);
        assert!(c.notify, "env beats the file");
        assert_eq!(c.notify_after_s, 5.0);
    }

    #[test]
    fn message_names_the_command_the_exit_and_the_time() {
        assert_eq!(
            message(&out(0, "0", 125_000, 0)),
            "calmrun: cargo test finished (exit 0) in 2m05s"
        );
        assert_eq!(
            message(&out(101, "101", 4_500, 70_000)),
            "calmrun: cargo test failed (exit 101) in 4.5s, waited 1m10s"
        );
    }

    fn env_of(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |k| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())
    }

    #[test]
    fn osc_9_by_default_and_777_where_the_terminal_reads_it() {
        let text = "calmrun: npm test finished (exit 0) in 1m00s";
        assert_eq!(
            osc(text, &env_of(&[("TERM", "xterm-256color")]), false).unwrap(),
            format!("\x1b]9;{text}\x07")
        );
        assert_eq!(
            osc(text, &env_of(&[("VTE_VERSION", "7600")]), false).unwrap(),
            "\x1b]777;notify;calmrun;npm test finished (exit 0) in 1m00s\x07"
        );
        assert!(osc(text, &env_of(&[("TERM", "foot")]), false)
            .unwrap()
            .starts_with("\x1b]777;"));
        assert_eq!(
            osc(text, &env_of(&[("TMUX", "/tmp/x,1,0")]), false).unwrap(),
            format!("\x1bPtmux;\x1b\x1b]9;{text}\x07\x1b\\")
        );
    }

    #[test]
    fn osc_on_windows_only_in_a_terminal_emulator() {
        assert_eq!(osc("calmrun: x", &env_of(&[]), true), None, "classic console");
        assert!(osc("calmrun: x", &env_of(&[("WT_SESSION", "1")]), true).is_some());
        assert!(osc("calmrun: x", &env_of(&[("TERM", "xterm")]), true).is_some());
    }

    #[test]
    fn control_characters_never_reach_the_terminal() {
        let s = osc("calmrun: a\x1b]0;x\x07b\nc", &env_of(&[]), false).unwrap();
        assert_eq!(s, "\x1b]9;calmrun: a]0;xbc\x07");
    }

    #[test]
    fn placeholders_fill_words_but_not_a_shell_string() {
        let v = values(&out(1, "1", 2_000, 0));
        let words = command_words(&["notify-send".into(), "{label}: {status} ({code})".into()], &v);
        assert_eq!(words, ["notify-send", "cargo test: failed (1)"]);
        let shell = vec!["echo {label} > f".to_string()];
        assert_eq!(command_words(&shell, &v), shell);
    }
}

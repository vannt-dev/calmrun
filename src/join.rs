//! Joining an identical job. When a new request has the same command line, folder and
//! environment as a job that already runs or waits in the same queue, the new caller does not
//! start it again: it follows that job's log from the start and ends with its exit code.
//!
//! A job can be joined only when calmrun keeps its log (MCP tasks, `--log`, and CLI runs whose
//! stdout and stderr are not a terminal). Its entry then carries a [`key`]: a hash of the
//! command line, the folder as a path key and the environment minus [`ignored`] variables.
//! Callers following it are listed on the entry (`Job::joiners`) so `status` can count them.

use crate::history::{self, Record};
use crate::joblog::Terminal;
use crate::queue::Notify;
use crate::state::{Job, Store};
use crate::sys::Sys;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How often a joined caller looks for new output and at the job's entry.
const FOLLOW_EVERY: Duration = Duration::from_millis(200);
/// How often it checks that the job's owner still lives.
const ALIVE_EVERY: Duration = Duration::from_secs(1);
/// How long it looks for the job's history line after the entry is gone (the owner removes
/// its entry just before it appends that line).
const RECORD_WAIT: Duration = Duration::from_secs(5);
/// The joined caller repeats its waiting line this often.
const MESSAGE_EVERY: Duration = Duration::from_secs(30);

/// Variables that never make two runs different: calmrun's own, agents' and terminals' per
/// session values, and the shell's bookkeeping. Compared in upper case.
const IGNORED: &[&str] = &[
    "_",
    "PWD",
    "OLDPWD",
    "SHLVL",
    "PS1",
    "PS2",
    "PS3",
    "PS4",
    "PROMPT",
    "TERM",
    "COLORTERM",
    "COLUMNS",
    "LINES",
    "WINDOWID",
    "STY",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "SESSIONNAME",
    "CLIENTNAME",
    "HISTFILE",
    "HISTSIZE",
    "HISTFILESIZE",
    "HISTCONTROL",
    "GPG_TTY",
    "PAGER",
    "GIT_PAGER",
    "EDITOR",
    "VISUAL",
    "GIT_EDITOR",
    // Prompts for credentials and the like, set per agent or shell.
    "GIT_ASKPASS",
    "GIT_TERMINAL_PROMPT",
    "GCM_INTERACTIVE",
    "PSEXECUTIONPOLICYPREFERENCE",
    "SECURITYSESSIONID",
];

/// Prefixes of such variables (upper case).
const IGNORED_PREFIXES: &[&str] = &[
    "CALMRUN_",
    "CLAUDE",
    "CODEX",
    "ANTHROPIC",
    "OPENAI",
    "GEMINI",
    "OPENCODE",
    "ANTIGRAVITY",
    "CURSOR",
    "COPILOT",
    "VSCODE_",
    "TERM_",
    "WT_",
    "TMUX",
    "SSH_",
    "KITTY_",
    "ITERM",
    "WEZTERM",
    "ALACRITTY",
    "KONSOLE",
    "VTE_",
    "XDG_SESSION",
    "DBUS_",
    "__CF",
];

/// Whether a variable is left out of the job identity.
pub fn ignored(name: &str) -> bool {
    let up = name.to_ascii_uppercase();
    // Windows keeps the current folder of each drive in hidden `=C:` variables.
    up.starts_with('=')
        || IGNORED.contains(&up.as_str())
        || IGNORED_PREFIXES.iter().any(|p| up.starts_with(p))
}

/// The environment a command gets (`process`, then the request's own `extra`), minus the
/// ignored variables, sorted by name. Names are upper case on Windows, where case does not
/// matter.
pub fn relevant_env(
    process: impl IntoIterator<Item = (String, String)>,
    extra: &[(String, String)],
) -> Vec<(String, String)> {
    let mut m = BTreeMap::new();
    for (k, v) in process.into_iter().chain(extra.iter().cloned()) {
        let name = if cfg!(windows) { k.to_uppercase() } else { k };
        if !ignored(&name) {
            m.insert(name, v);
        }
    }
    m.into_iter().collect()
}

/// This process's environment (lossy for names or values that are not UTF-8).
pub fn process_env() -> Vec<(String, String)> {
    std::env::vars_os()
        .map(|(k, v)| (k.to_string_lossy().into_owned(), v.to_string_lossy().into_owned()))
        .collect()
}

/// The identity of a job: what must match for a new request to join it. `cwd_key` is the
/// folder as a path key (normalised; lower case on Windows); `env` comes from
/// [`relevant_env`]. Only this hash is stored, never the variables themselves.
pub fn key(argv: &[String], shell: bool, cwd_key: &str, env: &[(String, String)]) -> String {
    let canonical = serde_json::json!({
        "argv": argv,
        "shell": shell,
        "cwd": cwd_key,
        "env": env,
    });
    format!("{:016x}", fnv1a(canonical.to_string().as_bytes()))
}

/// FNV-1a, 64 bits: stable across builds and versions, unlike the std hasher.
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// What a request may do about identical jobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mode {
    /// Join an identical job instead of running the command.
    pub join: bool,
    /// Publish the key so later identical requests can join this one.
    pub joinable: bool,
}

/// `setting`: `join` in the config; `no_join`: `--no-join` (MCP `join: false`); `pinned`: the
/// request holds resources (`--needs`, a lease), which an identical command line may not
/// share; `has_log`: calmrun keeps the run's output, so others can follow it.
pub fn mode(setting: bool, no_join: bool, pinned: bool, has_log: bool) -> Mode {
    Mode {
        join: setting && !no_join && !pinned,
        joinable: !pinned && has_log,
    }
}

/// Whether `j` is a job a request with `key` (and maybe a `ticket`) may join now.
pub fn can_join(j: &Job, key: &str, ticket: Option<u64>) -> bool {
    j.join_key.as_deref() == Some(key)
        && j.log_path.is_some()
        && !j.parked()
        && !j.is_hold()
        && j.stop_ms.is_none()
        // A re-run with a ticket joins only the job that ticket names.
        && ticket.is_none_or(|t| t == j.id)
}

/// Whether a request may follow `j` now, given the working tree's fingerprint (`tree`,
/// [`fingerprint`]) it computed just before. A job that still waits reads the files when it
/// starts, so it can always be joined. A running one only when the tree is the same as when
/// it started: else the caller would get the result of files that have changed since.
pub fn tree_allows(j: &Job, tree: Option<&str>) -> bool {
    !j.running() || (j.tree_fp.is_some() && j.tree_fp.as_deref() == tree)
}

/// How long one git call for [`fingerprint`] may take.
const GIT_TIMEOUT: Duration = Duration::from_secs(2);

/// A cheap fingerprint of the git work tree around `dir`: its HEAD, `git status` (untracked
/// files too) and the size and modification time of each path it lists, so editing a file
/// that was already changed changes it as well. `None` when git is missing, `dir` is not in
/// a work tree, or git takes longer than 2 s: a running job is then never joined.
pub fn fingerprint(dir: &Path) -> Option<String> {
    let head = git(dir, &["rev-parse", "--show-toplevel", "HEAD"])?;
    let head = String::from_utf8_lossy(&head).into_owned();
    let root = PathBuf::from(head.lines().next()?.trim());
    let status = git(
        dir,
        &["status", "--porcelain=v1", "-z", "--untracked-files=normal"],
    )?;
    let mut text = head.into_bytes();
    text.extend_from_slice(&status);
    for path in status_paths(&status) {
        let stamp = std::fs::symlink_metadata(root.join(&path)).ok().map(|m| {
            let at = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok());
            (m.len(), at.map_or(0, |d| d.as_nanos()))
        });
        text.extend_from_slice(format!("\n{path} {stamp:?}").as_bytes());
    }
    Some(format!("{:016x}", fnv1a(&text)))
}

/// The paths in `git status --porcelain=v1 -z` output (both names of a rename or copy).
fn status_paths(out: &[u8]) -> Vec<String> {
    let mut paths = Vec::new();
    let mut fields = out.split(|b| *b == 0).filter(|f| !f.is_empty());
    while let Some(f) = fields.next() {
        if f.len() < 4 {
            continue;
        }
        paths.push(String::from_utf8_lossy(&f[3..]).into_owned());
        // A rename or copy is followed by the name it came from.
        if matches!(f[0], b'R' | b'C') {
            if let Some(from) = fields.next() {
                paths.push(String::from_utf8_lossy(from).into_owned());
            }
        }
    }
    paths
}

/// Run git in `dir` and return its stdout, or `None` on failure or after [`GIT_TIMEOUT`].
fn git(dir: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let mut cmd = std::process::Command::new("git");
    // Never wait for or take the index lock that an agent's own git command may hold.
    cmd.arg("--no-optional-locks")
        .args(args)
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    // A git hook's variables would point git at another repository.
    for v in ["GIT_DIR", "GIT_WORK_TREE", "GIT_INDEX_FILE"] {
        cmd.env_remove(v);
    }
    let mut child = cmd.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + GIT_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let out = reader.join().ok()?;
    status.success().then_some(out)
}

/// Where a joined caller writes the output it follows.
pub enum Sink {
    /// Its own log (an MCP task, read back with `task_status`).
    File(File),
    /// Our stdout (a CLI run).
    Terminal(Terminal),
}

impl Sink {
    /// The request's own log when it has one, else stdout.
    pub fn for_request(log: Option<&Path>) -> Sink {
        let file = log.and_then(|l| {
            if let Some(parent) = l.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            File::create(l).ok()
        });
        match file {
            Some(f) => Sink::File(f),
            None => Sink::Terminal(Terminal::stdout()),
        }
    }

    fn write(&mut self, bytes: &[u8]) {
        match self {
            Sink::File(f) => {
                let _ = f.write_all(bytes);
            }
            Sink::Terminal(t) => t.write(bytes),
        }
    }
}

/// How following a joined job ended.
#[derive(Debug)]
pub enum Ended {
    /// It ran and left the queue: its history line (`None` when none was found), when it
    /// started (ms since the epoch, as far as seen).
    Finished {
        record: Option<Box<Record>>,
        started_ms: Option<u64>,
    },
    /// It left the queue without ever starting (its caller gave up waiting or was cancelled):
    /// the joined caller runs the command itself.
    NeverStarted,
    /// `calmrun stop` stopped it while it waited.
    StoppedWaiting,
    /// This caller was cancelled (Ctrl+C, MCP `cancel_task`); the job goes on.
    Cancelled,
    /// This caller's `--wait-timeout` passed while the job still waited.
    WaitTimeout,
}

/// What [`follow`] needs.
pub struct Follow<'a> {
    pub store: &'a Store,
    /// The job's entry as it was when this caller joined it.
    pub job: Job,
    /// This caller (pid, start time), as listed in the job's joiners.
    pub me: (u32, u64),
    pub cancelled: &'a dyn Fn() -> bool,
    /// When this caller's `--wait-timeout` runs out.
    pub wait_until: Option<Instant>,
}

/// Follow the joined job until it ends: copy its log to `sink` from the start, report its
/// start to `notify`, and return how it ended. Never stops the job itself.
pub fn follow(f: &Follow, sys: &mut Sys, sink: &mut Sink, notify: &mut dyn Notify) -> Ended {
    let log = PathBuf::from(f.job.log_path.clone().unwrap_or_default());
    let joined = Instant::now();
    let mut offset = 0;
    let mut started_ms = f.job.started_ms;
    if let Some(s) = started_ms {
        notify.started(s.saturating_sub(f.job.queued_ms));
    }
    let mut alive_checked = Instant::now();
    let mut line_at: Option<Instant> = None;
    loop {
        if (f.cancelled)() {
            detach(f);
            return Ended::Cancelled;
        }
        let ours = |j: &Job| j.id == f.job.id && j.log_path == f.job.log_path;
        let entry = match f.store.peek().jobs.into_iter().find(|j| ours(j)) {
            Some(j) => Some(j),
            // An unlocked read that failed (the file replaced while read) looks empty: only a
            // miss under the lock means the job has left.
            None => match f.store.with_lock(|s| s.jobs.iter().find(|j| ours(j)).cloned()) {
                Ok(j) => j,
                Err(_) => {
                    sleep_unless(FOLLOW_EVERY, f.cancelled);
                    continue;
                }
            },
        };
        let Some(j) = entry else {
            offset = copy_new(&log, offset, sink);
            // A job that started created its log; one that never did, has none.
            if started_ms.is_none() && !log.exists() {
                return Ended::NeverStarted;
            }
            let record = find_record(f.store, &log).map(Box::new);
            copy_new(&log, offset, sink);
            return Ended::Finished { record, started_ms };
        };
        if !j.running() && j.stop_ms.is_some() {
            detach(f);
            return Ended::StoppedWaiting;
        }
        if j.parked() {
            detach(f);
            return Ended::NeverStarted;
        }
        if started_ms.is_none() && j.started_ms.is_some() {
            started_ms = j.started_ms;
            notify.started(joined.elapsed().as_millis() as u64);
        }
        if alive_checked.elapsed() >= ALIVE_EVERY {
            alive_checked = Instant::now();
            if !sys
                .alive_set(&[(j.pid, j.pid_start)])
                .first()
                .copied()
                .unwrap_or(true)
            {
                // Its calmrun was killed: prune it (that writes its history line) and read
                // the end on the next pass.
                let _ = crate::queue::locked(f.store, sys, |_| ());
                continue;
            }
        }
        if started_ms.is_none() {
            if f.wait_until.is_some_and(|d| Instant::now() >= d) {
                detach(f);
                return Ended::WaitTimeout;
            }
            if notify.wants_line() && line_at.is_none_or(|t| t.elapsed() >= MESSAGE_EVERY) {
                line_at = Some(Instant::now());
                notify.waiting(&format!(
                    "calmrun: following job {} ({}), which waits for its turn",
                    j.id, j.label
                ));
            }
        }
        offset = copy_new(&log, offset, sink);
        sleep_unless(FOLLOW_EVERY, f.cancelled);
    }
}

/// Leave the job's list of joined callers.
fn detach(f: &Follow) {
    let _ = f.store.with_lock(|s| {
        if let Some(j) = s.jobs.iter_mut().find(|j| j.id == f.job.id) {
            j.joiners.retain(|x| *x != f.me);
        }
    });
}

/// Copy what the log holds past `offset`; returns the new offset.
fn copy_new(log: &Path, offset: u64, sink: &mut Sink) -> u64 {
    let Ok(mut file) = File::open(log) else {
        return offset;
    };
    let len = file.metadata().map_or(0, |m| m.len());
    if len <= offset || file.seek(SeekFrom::Start(offset)).is_err() {
        return offset;
    }
    let mut buf = vec![0u8; 64 * 1024];
    let mut at = offset;
    while at < len {
        let want = ((len - at) as usize).min(buf.len());
        match file.read(&mut buf[..want]) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                sink.write(&buf[..n]);
                at += n as u64;
            }
        }
    }
    at
}

/// The history line of the run that wrote `log`, waiting a little for it to appear.
fn find_record(store: &Store, log: &Path) -> Option<Record> {
    let want = log.to_string_lossy().to_string();
    let t = Instant::now();
    loop {
        let found = history::read_all(store.history_path())
            .lines()
            .rev()
            .filter_map(|l| serde_json::from_str::<Record>(l).ok())
            .find(|r| r.log.as_deref() == Some(want.as_str()));
        if found.is_some() || t.elapsed() >= RECORD_WAIT {
            return found;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn sleep_unless(total: Duration, stop: &dyn Fn() -> bool) {
    let end = Instant::now() + total;
    while Instant::now() < end && !stop() {
        std::thread::sleep(Duration::from_millis(50).min(end.saturating_duration_since(Instant::now())));
    }
}

/// The exit code of a finished run from its history line: the recorded code, else the
/// status when it is a number, else 1.
pub fn exit_code(r: &Record) -> i32 {
    r.code.or_else(|| r.status.parse().ok()).unwrap_or(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Vec<String> {
        s.split(' ').map(String::from).collect()
    }

    fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn k(argv: &str, cwd: &str, e: &[(&str, &str)]) -> String {
        key(&v(argv), false, cwd, &relevant_env(env(e), &[]))
    }

    #[test]
    fn same_command_folder_and_env_give_the_same_key() {
        let e = [("PATH", "/bin"), ("NODE_ENV", "test")];
        assert_eq!(k("npm test", "/r", &e), k("npm test", "/r", &e));
        // The order the variables come in does not matter.
        let swapped = [("NODE_ENV", "test"), ("PATH", "/bin")];
        assert_eq!(k("npm test", "/r", &e), k("npm test", "/r", &swapped));
        assert_eq!(k("npm test", "/r", &e).len(), 16);
    }

    #[test]
    fn another_folder_env_or_arguments_give_another_key() {
        let e = [("PATH", "/bin"), ("NODE_ENV", "test")];
        let base = k("npm test", "/r", &e);
        assert_ne!(base, k("npm test", "/other", &e), "folder");
        assert_ne!(base, k("npm test -- --watch=false", "/r", &e), "arguments");
        assert_ne!(
            base,
            k("npm test", "/r", &[("PATH", "/bin"), ("NODE_ENV", "dev")]),
            "value"
        );
        assert_ne!(base, k("npm test", "/r", &[("PATH", "/bin")]), "a variable less");
        // The request's own variables count like the process's.
        let extra = relevant_env(env(&e), &env(&[("CI", "1")]));
        assert_ne!(base, key(&v("npm test"), false, "/r", &extra), "extra env");
        // The same line run by the shell is another command.
        let plain = relevant_env(env(&e), &[]);
        assert_ne!(base, key(&v("npm test"), true, "/r", &plain), "shell");
    }

    #[test]
    fn per_session_variables_do_not_count() {
        let e = [("PATH", "/bin")];
        let base = k("npm test", "/r", &e);
        let noisy = [
            ("PATH", "/bin"),
            ("CALMRUN_HELD", "42"),
            ("CLAUDECODE", "1"),
            ("CODEX_SANDBOX", "x"),
            ("PWD", "/somewhere"),
            ("SHLVL", "3"),
            ("WT_SESSION", "abc"),
            ("=C:", "C:\\x"),
        ];
        assert_eq!(base, k("npm test", "/r", &noisy));
        assert!(ignored("calmrun_budget") && ignored("TERM") && !ignored("NODE_ENV"));
    }

    #[test]
    fn windows_variable_names_ignore_case() {
        let a = relevant_env(env(&[("Path", "x")]), &[]);
        let b = relevant_env(env(&[("PATH", "x")]), &[]);
        assert_eq!(a == b, cfg!(windows));
    }

    #[test]
    fn no_join_and_resources_turn_joining_off() {
        assert_eq!(
            mode(true, false, false, true),
            Mode {
                join: true,
                joinable: true
            }
        );
        // --no-join: this run does not join, but others may still join it.
        assert_eq!(
            mode(true, true, false, true),
            Mode {
                join: false,
                joinable: true
            }
        );
        assert!(
            !mode(false, false, false, true).join,
            "join = false in the config"
        );
        let pinned = mode(true, false, true, true);
        assert!(!pinned.join && !pinned.joinable, "--needs or a lease");
        assert!(!mode(true, false, false, false).joinable, "no log to follow");
    }

    #[test]
    fn only_a_live_entry_with_the_same_key_can_be_joined() {
        let j = Job {
            id: 4,
            join_key: Some("k".into()),
            log_path: Some("l".into()),
            ..Job::default()
        };
        assert!(can_join(&j, "k", None));
        assert!(!can_join(&j, "other", None));
        assert!(can_join(&j, "k", Some(4)), "a ticket naming it");
        assert!(!can_join(&j, "k", Some(5)), "a ticket naming another job");
        let parked = Job {
            parked_until: Some(1),
            ..j.clone()
        };
        assert!(!can_join(&parked, "k", None));
        let stopping = Job {
            stop_ms: Some(1),
            ..j.clone()
        };
        assert!(!can_join(&stopping, "k", None));
        let no_log = Job { log_path: None, ..j };
        assert!(!can_join(&no_log, "k", None));
    }

    #[test]
    fn status_paths_take_both_names_of_a_rename() {
        let out = b" M src/a.rs\0R  new.rs\0old.rs\0?? notes/\0";
        assert_eq!(status_paths(out), vec!["src/a.rs", "new.rs", "old.rs", "notes/"]);
        assert!(status_paths(b"").is_empty());
    }

    #[test]
    fn a_running_job_needs_the_same_tree() {
        let waiting = Job {
            tree_fp: None,
            ..Job::default()
        };
        assert!(
            tree_allows(&waiting, None),
            "a waiting job reads the files when it starts"
        );
        let running = Job {
            started_ms: Some(1),
            tree_fp: Some("t1".into()),
            ..Job::default()
        };
        assert!(tree_allows(&running, Some("t1")));
        assert!(!tree_allows(&running, Some("t2")), "files changed");
        assert!(!tree_allows(&running, None), "no fingerprint now");
        let unknown = Job {
            tree_fp: None,
            ..running
        };
        assert!(!tree_allows(&unknown, None), "not a git work tree");
    }

    #[test]
    fn the_fingerprint_follows_edits_in_a_git_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "core.autocrlf=false",
                ])
                .args(args)
                .current_dir(d)
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        };
        if !git(&["init", "-q"]) {
            return; // No git on this machine: nothing to fingerprint.
        }
        assert_eq!(fingerprint(d), None, "no HEAD yet");
        std::fs::write(d.join("a.txt"), "one\n").unwrap();
        assert!(git(&["add", "a.txt"]) && git(&["commit", "-q", "-m", "x"]));
        let clean = fingerprint(d).expect("a work tree");
        assert_eq!(fingerprint(d).as_deref(), Some(clean.as_str()), "stable");
        std::fs::write(d.join("a.txt"), "two\n").unwrap();
        let dirty = fingerprint(d).unwrap();
        assert_ne!(dirty, clean, "a tracked file changed");
        std::fs::write(d.join("a.txt"), "three\n").unwrap();
        assert_ne!(
            fingerprint(d).unwrap(),
            dirty,
            "an already changed file changed again"
        );
        let plain = tempfile::tempdir().unwrap();
        assert_eq!(fingerprint(plain.path()), None, "not a work tree");
    }

    #[test]
    fn exit_codes_come_from_the_record() {
        let r = |status: &str, code| Record {
            status: status.into(),
            code,
            ..Record::default()
        };
        assert_eq!(exit_code(&r("3", None)), 3);
        assert_eq!(exit_code(&r("timeout", Some(124))), 124);
        assert_eq!(exit_code(&r("killed", None)), 1);
    }
}

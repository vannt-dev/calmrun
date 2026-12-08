//! Joining an identical job: a second caller with the same command line, folder and
//! environment follows the first one's output instead of running the command again.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const EXE: &str = env!("CARGO_BIN_EXE_calmrun");
/// Every wait in these tests ends by this; a hang fails instead of stalling CI.
const DEADLINE: Duration = Duration::from_secs(60);

struct Env {
    home: tempfile::TempDir,
    /// The folder the probes run in.
    dir: tempfile::TempDir,
    /// The probe's start/end lines: one `start` line per real run.
    counter: PathBuf,
}

/// Run git in `dir` (with an identity, so commits work on a bare CI machine).
fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "core.autocrlf=false",
        ])
        .args(args)
        .current_dir(dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?}");
}

impl Env {
    /// The probes run in a git work tree with one committed file, `a.txt`: a running job is
    /// joined only while the tree stays the same.
    fn new() -> Env {
        let env = Env::plain();
        git(env.dir.path(), &["init", "-q"]);
        std::fs::write(env.dir.path().join("a.txt"), "one\n").unwrap();
        git(env.dir.path(), &["add", "a.txt"]);
        git(env.dir.path(), &["commit", "-q", "-m", "first"]);
        env
    }

    /// The probes run in a folder that is not a git work tree.
    fn plain() -> Env {
        let home = tempfile::tempdir().unwrap();
        let counter = home.path().join("counter.log");
        Env {
            home,
            dir: tempfile::tempdir().unwrap(),
            counter,
        }
    }

    /// calmrun with a clean environment (no CALMRUN_* from an outer calmrun) and our home.
    fn cmd(&self, budget: u32) -> Command {
        let mut c = Command::new(EXE);
        for (k, _) in std::env::vars() {
            if k.starts_with("CALMRUN_") {
                c.env_remove(k);
            }
        }
        c.env("CALMRUN_HOME", self.home.path())
            .env("CALMRUN_BUDGET", budget.to_string())
            .env("CALMRUN_MIN_FREE_GB", "0")
            .env("CALMRUN_MIN_FREE_DISK_GB", "0")
            .env("CALMRUN_CRITICAL_FREE_GB", "0")
            .env("CALMRUN_NOTIFY", "0")
            .current_dir(self.dir.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        c
    }

    /// `calmrun <flags> -- calmrun __probe --name same --ticks 3 --tick-ms 300 ...`: prints
    /// three ticks, sleeps, appends to the counter and exits with `exit`.
    fn probe(&self, flags: &[&str], sleep_ms: u64, exit: i32, cwd: Option<&Path>) -> Command {
        let mut c = self.cmd(4);
        c.args(flags)
            .arg("--")
            .arg(EXE)
            .args(["__probe", "--name", "same", "--ticks", "3", "--tick-ms", "300"])
            .args(["--sleep-ms", &sleep_ms.to_string(), "--exit", &exit.to_string()])
            .arg("--log")
            .arg(&self.counter);
        if let Some(d) = cwd {
            c.current_dir(d);
        }
        c
    }

    fn starts(&self) -> usize {
        std::fs::read_to_string(&self.counter)
            .unwrap_or_default()
            .lines()
            .filter(|l| l.starts_with("start "))
            .count()
    }

    fn status(&self) -> serde_json::Value {
        let out = self.cmd(4).args(["status", "--json"]).output().unwrap();
        serde_json::from_slice(&out.stdout).unwrap_or(serde_json::Value::Null)
    }

    /// Poll `status --json` until `f` holds.
    fn wait_status(&self, what: &str, f: impl Fn(&serde_json::Value) -> bool) -> serde_json::Value {
        let t = Instant::now();
        loop {
            let v = self.status();
            if f(&v) {
                return v;
            }
            assert!(t.elapsed() < DEADLINE, "timed out waiting for {what}: {v}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Wait until a job is in the queue (running, or waiting when `running` is false).
    fn wait_queued(&self, running: bool) {
        let list = if running { "running" } else { "waiting" };
        self.wait_status(list, |v| v[list].as_array().is_some_and(|a| !a.is_empty()));
    }
}

/// Wait for a child with a deadline; a hang kills it and fails the test.
fn finish(mut c: Child, what: &str) -> Output {
    let t = Instant::now();
    while c.try_wait().unwrap().is_none() {
        if t.elapsed() > DEADLINE {
            let _ = c.kill();
            panic!("{what} hung");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    c.wait_with_output().unwrap()
}

fn text(o: &Output) -> String {
    format!(
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn has_ticks(o: &Output) -> bool {
    let s = String::from_utf8_lossy(&o.stdout);
    (0..3).all(|i| s.contains(&format!("tick {i}")))
}

#[test]
fn a_second_identical_run_joins_the_first_and_shares_its_output() {
    let env = Env::new();
    // Long enough for the second caller to join it even on a slow machine.
    let first = env.probe(&[], 4000, 0, None).spawn().unwrap();
    env.wait_queued(true);
    let second = env.probe(&[], 4000, 0, None).spawn().unwrap();
    // While the second follows, the job shows one joined caller.
    let v = env.wait_status("a joined caller", |v| v["running"][0]["joined"] == 1);
    assert_eq!(v["running"].as_array().unwrap().len(), 1, "{v}");
    let (a, b) = (finish(first, "first"), finish(second, "second"));
    assert_eq!(a.status.code(), Some(0), "{}", text(&a));
    assert_eq!(b.status.code(), Some(0), "{}", text(&b));
    assert_eq!(env.starts(), 1, "the command ran once");
    assert!(has_ticks(&a), "{}", text(&a));
    assert!(
        has_ticks(&b),
        "the joined caller sees all the output: {}",
        text(&b)
    );
    assert!(
        String::from_utf8_lossy(&b.stderr).contains("--no-join"),
        "the joined caller is told what happened: {}",
        text(&b)
    );
}

#[test]
fn a_joined_caller_gets_a_non_zero_exit_code() {
    let env = Env::new();
    let first = env.probe(&[], 4000, 3, None).spawn().unwrap();
    env.wait_queued(true);
    let second = env.probe(&[], 4000, 3, None).spawn().unwrap();
    env.wait_status("a joined caller", |v| v["running"][0]["joined"] == 1);
    let (a, b) = (finish(first, "first"), finish(second, "second"));
    assert_eq!(a.status.code(), Some(3), "{}", text(&a));
    assert_eq!(b.status.code(), Some(3), "{}", text(&b));
    assert_eq!(env.starts(), 1);
    assert!(has_ticks(&b), "{}", text(&b));
}

#[test]
fn a_waiting_job_can_be_joined_too() {
    // Even outside a git work tree: a waiting job reads the files when it starts.
    let env = Env::plain();
    // A blocker takes the whole budget, so the first identical run waits.
    let blocker = env
        .cmd(1)
        .args(["--", EXE, "__probe", "--name", "blocker", "--sleep-ms", "5000"])
        .spawn()
        .unwrap();
    env.wait_queued(true);
    let first = env
        .probe(&["--cost", "1"], 200, 0, None)
        .env("CALMRUN_BUDGET", "1")
        .spawn()
        .unwrap();
    env.wait_queued(false);
    let second = env
        .probe(&["--cost", "1"], 200, 0, None)
        .env("CALMRUN_BUDGET", "1")
        .spawn()
        .unwrap();
    env.wait_status("a joined waiter", |v| v["waiting"][0]["joined"] == 1);
    let (a, b) = (finish(first, "first"), finish(second, "second"));
    finish(blocker, "blocker");
    assert_eq!(
        (a.status.code(), b.status.code()),
        (Some(0), Some(0)),
        "{}\n{}",
        text(&a),
        text(&b)
    );
    assert_eq!(env.starts(), 1);
    assert!(has_ticks(&b), "{}", text(&b));
}

#[test]
fn no_join_another_folder_or_another_env_runs_again() {
    let env = Env::new();
    let other = tempfile::tempdir().unwrap();
    let first = env.probe(&[], 2500, 0, None).spawn().unwrap();
    env.wait_queued(true);
    let runs = [
        env.probe(&["--no-join"], 0, 0, None).spawn().unwrap(),
        env.probe(&[], 0, 0, Some(other.path())).spawn().unwrap(),
        env.probe(&[], 0, 0, None)
            .env("JOIN_TEST_FLAVOUR", "b")
            .spawn()
            .unwrap(),
    ];
    for (i, r) in runs.into_iter().enumerate() {
        let o = finish(r, "second");
        assert_eq!(o.status.code(), Some(0), "run {i}: {}", text(&o));
    }
    finish(first, "first");
    assert_eq!(env.starts(), 4, "each of them ran on its own");
}

#[test]
fn a_joined_caller_does_not_hang_when_the_first_caller_is_killed() {
    let env = Env::new();
    let mut first = env.probe(&[], 20_000, 0, None).spawn().unwrap();
    env.wait_queued(true);
    let second = env.probe(&[], 20_000, 0, None).spawn().unwrap();
    env.wait_status("a joined caller", |v| v["running"][0]["joined"] == 1);
    first.kill().unwrap();
    let _ = first.wait();
    let b = finish(second, "the joined caller");
    assert_ne!(b.status.code(), Some(0), "{}", text(&b));
    assert!(
        String::from_utf8_lossy(&b.stderr).contains("killed"),
        "it says how the job ended: {}",
        text(&b)
    );
    // The probe marks its start after its ticks; the killed one may not have got there.
    assert!(env.starts() <= 1, "the joined caller does not start it again");
}

/// A blocker that takes the whole budget of 1 for `ms`.
fn blocker(env: &Env, ms: u64) -> Child {
    let b = env
        .cmd(1)
        .args([
            "--",
            EXE,
            "__probe",
            "--name",
            "blocker",
            "--sleep-ms",
            &ms.to_string(),
        ])
        .spawn()
        .unwrap();
    env.wait_queued(true);
    b
}

#[test]
fn a_joined_caller_runs_the_command_itself_when_the_first_gives_up_waiting() {
    let env = Env::new();
    let blocker = blocker(&env, 6000);
    // The first caller gives up after 3 s (its entry is parked for a ticket).
    let first = env
        .probe(&["--cost", "1", "--wait-timeout", "3"], 0, 0, None)
        .env("CALMRUN_BUDGET", "1")
        .spawn()
        .unwrap();
    env.wait_queued(false);
    let second = env
        .probe(&["--cost", "1"], 0, 0, None)
        .env("CALMRUN_BUDGET", "1")
        .spawn()
        .unwrap();
    env.wait_status("a joined waiter", |v| v["waiting"][0]["joined"] == 1);
    let a = finish(first, "first");
    assert_eq!(a.status.code(), Some(75), "{}", text(&a));
    let b = finish(second, "second");
    finish(blocker, "blocker");
    assert_eq!(b.status.code(), Some(0), "{}", text(&b));
    assert!(
        String::from_utf8_lossy(&b.stderr).contains("left the queue before it started"),
        "{}",
        text(&b)
    );
    assert!(has_ticks(&b), "{}", text(&b));
    assert_eq!(env.starts(), 1, "only the second caller ran it");
}

#[test]
fn a_joined_callers_wait_timeout_leaves_the_job_alone() {
    let env = Env::new();
    let mut blocker = blocker(&env, 20_000);
    let mut first = env
        .probe(&["--cost", "1"], 0, 0, None)
        .env("CALMRUN_BUDGET", "1")
        .spawn()
        .unwrap();
    env.wait_queued(false);
    let id = env.status()["waiting"][0]["id"].as_u64().unwrap();
    let second = env
        .probe(&["--cost", "1", "--wait-timeout", "2"], 0, 0, None)
        .env("CALMRUN_BUDGET", "1")
        .spawn()
        .unwrap();
    let b = finish(second, "second");
    assert_eq!(b.status.code(), Some(75), "{}", text(&b));
    let err = String::from_utf8_lossy(&b.stderr);
    assert!(err.contains("which this run joined"), "{err}");
    // The re-run it suggests joins the same job again.
    assert!(err.contains(&format!("--ticket {id} ")), "{err}");
    // The job itself still waits for its own caller.
    let v = env.status();
    assert_eq!(v["waiting"][0]["id"], id, "{v}");
    assert_eq!(v["waiting"][0]["joined"], 0, "{v}");
    for c in [&mut blocker, &mut first] {
        let _ = c.kill();
        let _ = c.wait();
    }
}

#[test]
fn one_wait_timeout_covers_following_and_then_waiting() {
    let env = Env::new();
    let mut blocker = blocker(&env, 20_000);
    let first = env
        .probe(&["--cost", "1", "--wait-timeout", "3"], 0, 0, None)
        .env("CALMRUN_BUDGET", "1")
        .spawn()
        .unwrap();
    env.wait_queued(false);
    // It joins the first, which gives up after 3 s; then it waits in line itself, but its
    // 5 s count from its own start, not again from there.
    let t = Instant::now();
    let second = env
        .probe(&["--cost", "1", "--wait-timeout", "5"], 0, 0, None)
        .env("CALMRUN_BUDGET", "1")
        .spawn()
        .unwrap();
    let b = finish(second, "second");
    let took = t.elapsed();
    assert_eq!(b.status.code(), Some(75), "{}", text(&b));
    assert!(took < Duration::from_secs(7), "took {took:?}: {}", text(&b));
    finish(first, "first");
    let _ = blocker.kill();
    let _ = blocker.wait();
    assert_eq!(env.starts(), 0);
}

/// Start a run (4 s), let it start, call `between`, then start an identical second run.
/// Returns how many times the command ran and the second run's output.
fn second_run_after(env: &Env, between: impl FnOnce(&Path)) -> (usize, Output) {
    let first = env.probe(&[], 4000, 0, None).spawn().unwrap();
    env.wait_queued(true);
    if env.dir.path().join(".git").exists() {
        // The job records its working tree just after it starts; edit only after that.
        let state = env.home.path().join("state.json");
        let t = Instant::now();
        while !std::fs::read_to_string(&state)
            .unwrap_or_default()
            .contains("\"tree_fp\"")
        {
            assert!(t.elapsed() < DEADLINE, "the job never recorded its working tree");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    between(env.dir.path());
    let b = finish(env.probe(&[], 4000, 0, None).spawn().unwrap(), "second");
    let a = finish(first, "first");
    assert_eq!(a.status.code(), Some(0), "{}", text(&a));
    assert_eq!(b.status.code(), Some(0), "{}", text(&b));
    (env.starts(), b)
}

#[test]
fn a_running_job_is_not_joined_after_a_tracked_file_changed() {
    let env = Env::new();
    let (runs, b) = second_run_after(&env, |d| std::fs::write(d.join("a.txt"), "two\n").unwrap());
    assert_eq!(runs, 2, "it ran again: {}", text(&b));
    assert!(
        String::from_utf8_lossy(&b.stderr).contains("files changed since job"),
        "{}",
        text(&b)
    );
}

#[test]
fn a_running_job_is_not_joined_after_a_changed_file_changed_again() {
    let env = Env::new();
    // Already changed before the first run starts; changed again while it runs.
    std::fs::write(env.dir.path().join("a.txt"), "two\n").unwrap();
    let (runs, b) = second_run_after(&env, |d| std::fs::write(d.join("a.txt"), "three\n").unwrap());
    assert_eq!(runs, 2, "it ran again: {}", text(&b));
}

#[test]
fn a_running_job_is_not_joined_outside_a_git_work_tree() {
    let env = Env::plain();
    let (runs, b) = second_run_after(&env, |_| {});
    assert_eq!(runs, 2, "it ran again: {}", text(&b));
    assert!(
        String::from_utf8_lossy(&b.stderr).contains("cannot tell whether"),
        "{}",
        text(&b)
    );
}

#[test]
fn a_running_job_is_joined_while_the_tree_is_unchanged() {
    let env = Env::new();
    // Changed before the first run starts and left alone: the same tree.
    std::fs::write(env.dir.path().join("a.txt"), "two\n").unwrap();
    let (runs, b) = second_run_after(&env, |_| {});
    assert_eq!(runs, 1, "joined: {}", text(&b));
    assert!(has_ticks(&b), "{}", text(&b));
}

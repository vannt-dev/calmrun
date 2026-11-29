//! `calmrun pause` / `calmrun resume`, with real calmrun processes against a temporary state dir.

use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const EXE: &str = env!("CARGO_BIN_EXE_calmrun");

fn calmrun(home: &Path) -> Command {
    let mut c = Command::new(EXE);
    for (k, _) in std::env::vars() {
        if k.starts_with("CALMRUN_") {
            c.env_remove(k);
        }
    }
    c.env("CALMRUN_HOME", home)
        .env("CALMRUN_BUDGET", "2")
        .env("CALMRUN_MIN_FREE_GB", "0")
        .env("CALMRUN_MIN_FREE_DISK_GB", "0")
        .env("CALMRUN_CRITICAL_FREE_GB", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    c
}

/// `calmrun <flags> -- calmrun __probe --sleep-ms <ms>`, with stderr captured.
fn job(home: &Path, flags: &[&str], sleep_ms: u64) -> Child {
    calmrun(home)
        .args(flags)
        .args(["--", EXE, "__probe", "--sleep-ms", &sleep_ms.to_string()])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn run(home: &Path, args: &[&str]) -> Output {
    calmrun(home)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).to_string()
}

fn status_of(home: &Path, queue: &[&str]) -> serde_json::Value {
    let mut args = vec!["status", "--json"];
    args.extend(queue);
    serde_json::from_slice(&run(home, &args).stdout).unwrap()
}

/// Poll `status --json` until `ok` holds for it.
fn wait_for(home: &Path, what: &str, ok: impl Fn(&serde_json::Value) -> bool) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let s = status_of(home, &[]);
        if ok(&s) {
            return s;
        }
        assert!(Instant::now() < deadline, "never {what}: {s}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn len(v: &serde_json::Value) -> usize {
    v.as_array().map_or(0, Vec::len)
}

/// Exit code and stderr of a child, which must end within `limit`.
fn finish(mut c: Child, limit: Duration) -> (i32, String) {
    let deadline = Instant::now() + limit;
    loop {
        if c.try_wait().unwrap().is_some() {
            let out = c.wait_with_output().unwrap();
            return (out.status.code().unwrap_or(-1), text(&out.stderr));
        }
        if Instant::now() > deadline {
            let _ = c.kill();
            panic!("did not finish in {limit:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Stdout of a child that must exit 0 within `limit`.
fn finish_stdout(mut c: Child, limit: Duration) -> String {
    let deadline = Instant::now() + limit;
    while c.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = c.kill();
            panic!("did not finish in {limit:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let out = c.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    text(&out.stdout).trim().to_string()
}

#[test]
fn a_paused_queue_starts_nothing_until_resume() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let out = run(home, &["pause", "1h", "--reason", "video call"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let said = text(&out.stdout);
    assert!(
        said.starts_with("paused for 1h00m: no waiting job starts"),
        "{said}"
    );
    assert!(said.contains("0 waiting; 0 running"), "{said}");

    // An idle machine with a free budget: the job still waits, and says why.
    let a = job(home, &["--label", "a"], 100);
    let s = wait_for(home, "a waiting", |s| len(&s["waiting"]) == 1);
    assert_eq!(len(&s["running"]), 0);
    assert_eq!(s["waiting"][0]["why_code"], "paused");
    let why = s["waiting"][0]["why"].as_str().unwrap();
    assert!(
        why.starts_with("the queue is paused by the user for another 1h00m (video call)"),
        "{why}"
    );
    assert_eq!(s["paused"]["reason"], "video call");
    let left = s["paused"]["remaining_ms"].as_u64().unwrap();
    assert!((3_500_000..=3_600_000).contains(&left), "{left}");
    assert!(s["paused"]["until_ms"].as_u64().unwrap() > s["paused"]["since_ms"].as_u64().unwrap());

    // It stays that way over several polls of the waiting job.
    std::thread::sleep(Duration::from_millis(1200));
    let s = status_of(home, &[]);
    assert_eq!((len(&s["running"]), len(&s["waiting"])), (0, 1), "{s}");
    let plain = text(&run(home, &["status"]).stdout);
    assert!(
        plain.contains("paused: the queue is paused by the user for another 1h00m (video call)"),
        "{plain}"
    );
    assert!(plain.contains("`calmrun resume` ends it now"), "{plain}");
    assert!(plain.contains("waits for: the queue is paused"), "{plain}");

    let out = run(home, &["resume"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(
        text(&out.stdout).starts_with("resumed: 1 waiting job(s)"),
        "{out:?}"
    );
    let (code, err) = finish(a, Duration::from_secs(30));
    assert_eq!(code, 0, "{err}");
    assert!(
        err.contains("calmrun: waiting - the queue is paused by the user for another 1h00m (video call)"),
        "{err}"
    );
    assert!(err.contains("1st in line"), "{err}");
    let s = status_of(home, &[]);
    assert!(s["paused"].is_null(), "{s}");

    // Resuming again is fine, and says so.
    let out = run(home, &["resume"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(text(&out.stderr).contains("was not paused"), "{out:?}");
}

#[test]
fn a_pause_ends_by_itself_and_running_jobs_go_on() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let running = job(home, &["--label", "running", "--cost", "1"], 4000);
    wait_for(home, "the first job running", |s| len(&s["running"]) == 1);

    let out = run(home, &["pause", "10m"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let said = text(&out.stdout);
    assert!(said.contains("paused for 10m"), "{said}");
    assert!(said.contains("0 waiting; 1 running"), "{said}");

    // Room for it (1 of 2 points), but paused.
    let waiter = job(home, &["--label", "waiter", "--cost", "1"], 100);
    let s = wait_for(home, "the second job waiting", |s| len(&s["waiting"]) == 1);
    assert_eq!(s["waiting"][0]["why_code"], "paused");

    // The job that ran before the pause ends normally during it; the waiter stays.
    let (code, err) = finish(running, Duration::from_secs(30));
    assert_eq!(code, 0, "{err}");
    let s = status_of(home, &[]);
    assert_eq!((len(&s["running"]), len(&s["waiting"])), (0, 1), "{s}");

    // A shorter pause replaces it. No resume: the waiter starts when the 2 s are over.
    let replaced_at = Instant::now();
    let said = text(&run(home, &["pause", "2"]).stdout);
    assert!(
        said.starts_with("paused for 2s (replacing the pause in force)"),
        "{said}"
    );
    let (code, err) = finish(waiter, Duration::from_secs(30));
    assert_eq!(code, 0, "{err}");
    assert!(
        replaced_at.elapsed() >= Duration::from_secs(2),
        "started {:?} after a 2 s pause",
        replaced_at.elapsed()
    );
    assert!(status_of(home, &[])["paused"].is_null());
    // The file is still there; it just no longer counts.
    assert!(home.join("pause.json").exists());
}

#[test]
fn a_pause_holds_for_every_queue_and_for_holds() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    // Given with --id, it still pauses the machine.
    let out = run(home, &["--id", "alpha", "pause", "10m"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));

    let a = job(home, &["--id", "alpha"], 100);
    let b = job(home, &["--id", "beta"], 100);
    let hold = calmrun(home)
        .args(["hold", "db"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let waits_paused = |queue: &[&str]| {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let s = status_of(home, queue);
            if len(&s["waiting"]) == 1 {
                assert_eq!(s["waiting"][0]["why_code"], "paused", "{s}");
                assert_eq!(
                    s["paused"]["text"],
                    "the queue is paused by the user for another 10m"
                );
                assert_eq!(len(&s["leases"]), 0);
                return;
            }
            assert!(Instant::now() < deadline, "no waiter in {queue:?}: {s}");
            std::thread::sleep(Duration::from_millis(100));
        }
    };
    waits_paused(&["--id", "alpha"]);
    waits_paused(&["--id", "beta"]);
    waits_paused(&[]);

    // A second pause replaces the first (here: a shorter one).
    let out = run(home, &["pause", "20m", "--reason", " "]);
    let said = text(&out.stdout);
    assert!(
        said.starts_with("paused for 20m (replacing the pause in force)"),
        "{said}"
    );
    assert!(said.contains("3 waiting; 0 running"), "{said}");
    let s = status_of(home, &[]);
    assert!(s["paused"]["reason"].is_null(), "a blank reason is none: {s}");

    let out = run(home, &["resume", "--id", "beta"]);
    assert!(
        text(&out.stdout).starts_with("resumed: 3 waiting job(s)"),
        "{out:?}"
    );
    for c in [a, b] {
        let (code, err) = finish(c, Duration::from_secs(30));
        assert_eq!(code, 0, "{err}");
    }
    let lease = finish_stdout(hold, Duration::from_secs(30));
    assert_eq!(run(home, &["release", &lease]).status.code(), Some(0));
}

#[test]
fn a_capped_wait_under_a_pause_keeps_its_place() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    assert_eq!(run(home, &["pause", "5m"]).status.code(), Some(0));
    let out = run(
        home,
        &["--wait-timeout", "1", "--", EXE, "__probe", "--sleep-ms", "50"],
    );
    assert_eq!(out.status.code(), Some(75), "{out:?}");
    let err = text(&out.stderr);
    assert!(err.contains("not started within 1s"), "{err}");
    assert!(err.contains("the queue is paused by the user"), "{err}");
    assert!(err.contains("--ticket 1"), "{err}");
    let s = status_of(home, &[]);
    assert_eq!((len(&s["parked"]), len(&s["waiting"])), (1, 0), "{s}");
    // No "is something stuck?" for anyone while paused; the hook tells agents about it.
    assert_eq!(len(&s["warnings"]), 0, "{s}");

    use std::io::Write;
    let mut hook = calmrun(home)
        .args(["hook", "claude"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let input = serde_json::json!({
        "hook_event_name": "PreToolUse",
        "tool_name": "Bash",
        "tool_input": {"command": "npx vitest run"}
    });
    hook.stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let v: serde_json::Value = serde_json::from_slice(&hook.wait_with_output().unwrap().stdout).unwrap();
    let reason = v["hookSpecificOutput"]["permissionDecisionReason"]
        .as_str()
        .unwrap();
    assert!(
        reason.contains("waiting. Note: the queue is paused by the user for another 5m; jobs wait in line"),
        "{reason}"
    );
}

#[test]
fn pause_refuses_what_is_not_a_duration() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    for bad in ["soon", "0", "1h30", "-5"] {
        let out = run(home, &["pause", bad]);
        assert_eq!(out.status.code(), Some(2), "{bad}: {out:?}");
    }
    assert!(text(&run(home, &["pause", "0"]).stderr).contains("calmrun resume"));
    assert!(!home.join("pause.json").exists());
    // The default is one hour. A command that runs outside the queue is not held up.
    let light = run(home, &["--wait-timeout", "10", "--", EXE, "--version"]);
    assert_eq!(light.status.code(), Some(0), "{light:?}");
    let said = text(&run(home, &["pause"]).stdout);
    assert!(said.starts_with("paused for 1h00m:"), "{said}");
    // A leftover file that is no pause does not stop the queue.
    std::fs::write(home.join("pause.json"), "{ not json").unwrap();
    let (code, err) = finish(job(home, &[], 50), Duration::from_secs(30));
    assert_eq!(code, 0, "{err}");
}

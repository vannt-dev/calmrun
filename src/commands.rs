//! The CLI subcommands. Each returns the process exit code.

use crate::cli::{Cli, HookTarget, PauseArgs, Prio, ProbeArgs, StopArgs};
use crate::config::{self, bytes_to_gb};
use crate::error::Error;
use crate::lease::{self, HoldArgs, ReleaseArgs};
use crate::queue::{self, now_ms, Ctx};
use crate::state::{Job, State};
use crate::{doctor, history, hook, kinds, notify, pause, runner, scheduler, setup, status, sys};
use std::io::Read;
use std::time::Duration;

/// Instructions for agents (`calmrun guide`).
pub const GUIDE: &str = "\
calmrun: a machine-wide queue for heavy commands. Several agents share this computer.

Wrap heavy commands (tests, type checks, linters, builds, Playwright, docker compose,
pytest, cargo/gradle/make/dotnet/go builds):
    calmrun -- npx vitest run
    calmrun -- cargo test
    calmrun \"npm ci && npm test\"     (one quoted string runs in the shell)
Do not wrap light commands (git, ls, cat, package installs).

Long runs: start them in the background and check back, or cap the wait:
    calmrun --wait-timeout 120 -- npx vitest run
If it has not started in 120 s it exits 75 and prints the exact command that resumes
the same place in line (calmrun --ticket <id> -- ...). The place is kept for 10 minutes.

If the same command already runs or waits in the same folder (with the same environment),
calmrun joins it: you get its output from the start and its exit code, and it runs once.
A running job is joined only in a git work tree whose files have not changed since it
started; `calmrun --no-join -- <command>` always runs it again.

See the queue:        calmrun status          (calmrun status --json for tools)
See a job's output:   calmrun logs <id> --follow   (jobs run with --log, or through MCP)
Move a job forward:   calmrun bump <label>      (or --pos N, the # in calmrun status)
Let others go first:  calmrun bump --back <label>, or run with --prio low
A running job shows its CPU use, `idle 5m` when its processes have used no CPU for a while,
and `usually 40s` from earlier runs. Idle is only a hint: a job waiting for docker or the
network uses no CPU and may still be working. Stop a hung job (yours, or one you were asked
to stop) with `calmrun stop <id>` (the id column of `calmrun status`).
Run time limit: test-like kinds stop after 60 min (exit 124); --timeout SECS sets one run
(--timeout 0 = no limit), max_run_min in the config sets the default.
If a waiting line says the queue is paused, the person at this machine paused it (`calmrun
pause`): keep waiting, the job starts by itself when the pause ends. Do not run `calmrun
resume` or `calmrun pause` yourself unless you are asked to.
Hold a device/resource without running anything (prints a lease id; default 4 h):
    calmrun hold emulator --label \"my task\"   ...   calmrun release <lease>
Exit codes: the command's own; 75 = not started in time (place kept); 2 = refused;
124 = run time limit; 127 = command not found; 130 = Ctrl+C or `calmrun stop`;
137 = stopped by the memory ceiling.
MCP: `calmrun mcp` offers run_task (returns a task_id when still busy after wait_seconds),
task_status, cancel_task, queue_status and bump to agents that speak MCP.
";

/// Print an error the way every subcommand does and return its exit code.
pub fn fail(e: &Error) -> i32 {
    eprintln!("calmrun: {e}");
    e.exit_code()
}

/// `calmrun [flags] -- <command>`.
pub fn run_queued(mut ctx: Ctx, cli: Cli) -> i32 {
    // Installed before anything runs so an inner (nested) calmrun also forwards signals.
    runner::install_signal_handler();
    if let Some(kind) = &cli.kind {
        let known =
            kinds::builtin_names().any(|k| k == kind) || kind == "other" || ctx.cfg.kinds.contains_key(kind);
        if !known {
            eprintln!(
                "calmrun: note: kind \"{kind}\" is not built in or in the config; cost defaults to {}",
                kinds::UNKNOWN_COST
            );
        }
    }
    // A run that no terminal shows (an agent's tool call) keeps a log too, so an identical
    // run started meanwhile can join it and print the same output; the command writes to a
    // pipe either way.
    let unseen = !std::io::IsTerminal::is_terminal(&std::io::stdout())
        && !std::io::IsTerminal::is_terminal(&std::io::stderr());
    let log = (cli.log || ctx.cfg.log || (ctx.cfg.join && unseen)) && !cli.no_log;
    let choice = match (cli.notify, cli.no_notify) {
        (true, _) => notify::Choice::Always,
        (_, true) => notify::Choice::Never,
        _ => notify::Choice::Config,
    };
    let req = queue::Request {
        tee: log.then(|| crate::joblog::new_log(&ctx.home)),
        rerun_hint: Some(rerun_hint(
            &runner::program_name(),
            std::env::args().skip(1).collect(),
        )),
        wait_timeout: cli.wait_timeout.filter(|t| *t > 0.0).map(Duration::from_secs_f64),
        // Zero (or less) means no limit for this run; absent takes the config's.
        timeout: cli.timeout.map(|t| Duration::from_secs_f64(t.clamp(0.0, 1e9))),
        ticket: cli.ticket,
        needs: cli.needs,
        argv: cli.command,
        kind: cli.kind,
        cost: cli.cost,
        high: cli.prio == Some(Prio::High),
        low: cli.prio == Some(Prio::Low),
        label: cli.label,
        no_join: cli.no_join,
        ..Default::default()
    };
    let out = queue::run(&mut ctx, req, &mut queue::StderrNotify::default());
    if let Some(m) = &out.message {
        eprintln!("{m}");
    }
    let stderr_tty = std::io::IsTerminal::is_terminal(&std::io::stderr());
    notify::after_run(&ctx.cfg, &out, choice, stderr_tty);
    out.code
}

/// The command line that resumes this run with its ticket: the same arguments with
/// `--ticket {ticket}` in front (an older --ticket is dropped). `program` starts calmrun.
pub fn rerun_hint(program: &str, args: Vec<String>) -> String {
    let mut out = vec![
        program.to_string(),
        "--ticket".to_string(),
        "{ticket}".to_string(),
    ];
    let mut in_command = false;
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        if !in_command && a == "--ticket" {
            it.next();
            continue;
        }
        if !in_command && a.starts_with("--ticket=") {
            continue;
        }
        in_command |= a == "--";
        out.push(runner::quote_for_display(&a));
    }
    out.join(" ")
}

/// `calmrun status [--json]`.
pub fn status(mut ctx: Ctx, as_json: bool) -> i32 {
    let state = match status::snapshot(&mut ctx) {
        Ok(s) => s,
        Err(e) => return fail(&e),
    };
    let v = status::status_json(&mut ctx, &state);
    if as_json {
        println!("{}", serde_json::to_string_pretty(&v).unwrap_or_default());
        return 0;
    }
    if let Some(q) = &ctx.queue {
        println!("queue: {q}");
    }
    let num = |k: &str| v[k].as_u64().unwrap_or(0);
    println!(
        "budget: {} of {} points in use, free RAM {:.1} GB (starts need {:.1} GB)",
        num("used"),
        num("budget"),
        bytes_to_gb(num("free_ram_bytes")),
        bytes_to_gb(num("min_free_bytes"))
    );
    let field = |list: &str, id: u64, key: &str| {
        v[list]
            .as_array()
            .into_iter()
            .flatten()
            .find(|w| w["id"].as_u64() == Some(id))
            .and_then(|w| w[key].as_str())
            .filter(|t| !t.is_empty())
            .map(str::to_string)
    };
    if let Some(text) = v["paused"]["text"].as_str() {
        println!("paused: {text}; `calmrun resume` ends it now");
    }
    let why = |id: u64| field("waiting", id, "why");
    let hint = |id: u64| field("running", id, "hint");
    print_jobs(&state, now_ms(), &why, &hint, ctx.queue.as_deref());
    for w in v["warnings"].as_array().into_iter().flatten() {
        println!("warning: {}", w.as_str().unwrap_or_default());
    }
    0
}

/// Marker after a waiter's place in `calmrun status`: `!` prio high, `^` bumped (later jobs
/// may not pass it while it waits for points or RAM), `-` prio low.
fn place_marker(j: &Job) -> &'static str {
    match (j.high, j.bumped, j.low) {
        (true, true, _) => "!^",
        (true, false, _) => "!",
        (false, true, _) => "^",
        (false, false, true) => "-",
        (false, false, false) => "",
    }
}

/// The extra `status` line under a job that other callers joined.
fn joined_line(j: &Job) -> Option<String> {
    match j.joiners.len() {
        0 => None,
        1 => Some("joined by 1 more caller (same command, folder and environment)".into()),
        n => Some(format!(
            "joined by {n} more callers (same command, folder and environment)"
        )),
    }
}

fn print_jobs(
    state: &State,
    now: u64,
    why: &dyn Fn(u64) -> Option<String>,
    hint: &dyn Fn(u64) -> Option<String>,
    queue: Option<&str>,
) {
    let header = |first: &str, time: &str| {
        println!(
            "  {first:<4} {:>5} {:<24} {:<8} {:>4} {:>7}  {time:>7}  cwd",
            "id", "label", "kind", "cost", "pid"
        );
    };
    let row = |j: &Job, first: String| {
        let since = now.saturating_sub(j.started_ms.unwrap_or(j.queued_ms));
        println!(
            "  {first:<4} {:>5} {:<24} {:<8} {:>4} {:>7}  {:>7}  {}",
            j.id,
            j.label,
            j.kind,
            j.cost,
            j.pid,
            history::human_ms(since),
            j.cwd
        );
    };
    let running: Vec<&Job> = state.jobs.iter().filter(|j| j.running()).collect();
    let waiting = scheduler::waiting_in_order(&state.jobs);
    println!("running ({}):", running.len());
    if !running.is_empty() {
        header("", "for");
    }
    for j in &running {
        row(j, String::new());
        if !j.instances.is_empty() {
            println!("       uses: {}", crate::pools::describe(&j.needs, &j.instances));
        }
        if let Some(h) = hint(j.id) {
            println!("       now: {h}");
        }
        if let Some(l) = crate::logs::status_line(j, now, queue) {
            println!("       {l}");
        }
        if let Some(l) = joined_line(j) {
            println!("       {l}");
        }
    }
    println!("waiting ({}):", waiting.len());
    if !waiting.is_empty() {
        header("#", "waited");
    }
    for (i, j) in waiting.iter().enumerate() {
        row(j, format!("{}{}", i + 1, place_marker(j)));
        if let Some(w) = why(j.id) {
            println!("       waits for: {w}");
        }
        if let Some(l) = joined_line(j) {
            println!("       {l}");
        }
    }
    // Resources with the instance each lease holds (`android=emulator-5554`) may be long.
    let held: Vec<String> = state
        .leases
        .iter()
        .map(|l| crate::pools::describe(&l.resources, &l.instances))
        .collect();
    let w = held.iter().map(String::len).max().unwrap_or(0).max(16);
    if !state.leases.is_empty() {
        println!("leases ({}):", state.leases.len());
        println!(
            "  {:<6}  {:<w$} {:<24} {:>7}  {:>10}  for",
            "lease", "resources", "label", "age", "expires in"
        );
    }
    for (l, what) in state.leases.iter().zip(&held) {
        println!(
            "  {:<6}  {:<w$} {:<24} {:>7}  {:>10}  {}",
            l.id,
            what,
            l.label,
            history::human_ms(now.saturating_sub(l.granted_ms)),
            history::human_ms(l.until_ms.saturating_sub(now)),
            l.for_dir.as_deref().unwrap_or("-")
        );
    }
    let kept: Vec<&Job> = state.jobs.iter().filter(|j| j.parked()).collect();
    if !kept.is_empty() {
        println!(
            "kept for a ticket ({}; `calmrun release --ticket <id>` gives one up):",
            kept.len()
        );
    }
    for j in kept {
        println!("  {}", crate::messages::kept_line(j, now));
    }
}

/// `calmrun hold <resource>[,…]` and `calmrun hold --renew <lease>`.
pub fn hold(mut ctx: Ctx, a: &HoldArgs) -> i32 {
    let ttl = a.ttl.map(Duration::from_secs);
    if let Some(raw) = &a.renew {
        let Some(id) = lease::parse_id(raw) else {
            return bad_lease_id(raw);
        };
        return match lease::renew(&mut ctx, &id, ttl) {
            Ok(Some(l)) => {
                println!("{id}");
                eprintln!("calmrun: renewed {}", lease::line(&l, now_ms()));
                0
            }
            Ok(None) => {
                eprintln!(
                    "calmrun: lease {id} is gone (released or expired); take a new one with `{} hold`",
                    runner::program_name()
                );
                1
            }
            Err(e) => fail(&e),
        };
    }
    if let Some(d) = a.for_dir.as_ref().filter(|d| !d.is_dir()) {
        eprintln!("calmrun: --for {}: not a folder", d.display());
        return 2;
    }
    runner::install_signal_handler();
    let req = queue::HoldRequest {
        resources: a.resources.clone(),
        ttl: ttl.unwrap_or(lease::DEFAULT_TTL),
        label: a.label.clone(),
        cost: a.cost,
        // 0 (or less) tries once.
        wait_timeout: a.wait_timeout.map(|t| Duration::from_secs_f64(t.clamp(0.0, 1e9))),
        for_dir: a.for_dir.clone(),
    };
    let (names, for_ms) = (req.resources.clone(), req.ttl.as_millis() as u64);
    match queue::hold(&mut ctx, req, &mut queue::StderrNotify::default()) {
        Ok((id, instances)) => {
            let env = crate::pools::env_for(&instances, &ctx.cfg.pools);
            match a.print_env {
                true => {
                    println!("CALMRUN_LEASE={id}");
                    for (k, v) in &env {
                        println!("{k}={v}");
                    }
                }
                false => println!("{id}"),
            }
            let what = crate::pools::describe(&names, &instances);
            eprintln!(
                "calmrun: holding {what} for {} (lease {id}); give it back with `{} release {id}{}`",
                history::human_ms(for_ms),
                runner::program_name(),
                queue_flag(&ctx)
            );
            if !env.is_empty() {
                let vars: Vec<String> = env.iter().map(|(k, v)| format!("{k}={v}")).collect();
                eprintln!(
                    "calmrun: jobs that use the lease (CALMRUN_LEASE={id}{}) get {}",
                    match a.for_dir {
                        Some(_) => ", or run inside --for",
                        None => "",
                    },
                    vars.join(" ")
                );
            }
            0
        }
        Err(out) => {
            if let Some(m) = &out.message {
                eprintln!("{m}");
            }
            out.code
        }
    }
}

/// `calmrun release <lease>` and `calmrun release --ticket <id>`.
pub fn release(mut ctx: Ctx, a: &ReleaseArgs) -> i32 {
    if let Some(t) = a.ticket {
        return match lease::drop_ticket(&mut ctx, t) {
            Ok(Some(j)) => {
                eprintln!(
                    "calmrun: dropped ticket {t} ({}); its place in line is gone",
                    j.label
                );
                0
            }
            Ok(None) => {
                eprintln!(
                    "calmrun: note: no place is kept for ticket {t} (expired, resumed or unknown); `calmrun status{}` lists the kept ones",
                    queue_flag(&ctx)
                );
                0
            }
            Err(e) => fail(&e),
        };
    }
    let raw = a.lease.as_deref().unwrap_or_default();
    let Some(id) = lease::parse_id(raw) else {
        return bad_lease_id(raw);
    };
    match lease::release(&mut ctx, &id) {
        Ok(Some(l)) => {
            eprintln!("calmrun: released {}", lease::line(&l, now_ms()));
            0
        }
        Ok(None) => {
            eprintln!("calmrun: note: lease {id} was already released or expired");
            0
        }
        Err(e) => fail(&e),
    }
}

fn bad_lease_id(raw: &str) -> i32 {
    eprintln!(
        "calmrun: \"{raw}\" is not a lease id ({} hex digits, as printed by `calmrun hold`)",
        lease::ID_LEN
    );
    2
}

fn queue_flag(ctx: &Ctx) -> String {
    ctx.queue
        .as_ref()
        .map(|q| format!(" --id {q}"))
        .unwrap_or_default()
}

/// `calmrun bump <label> | --pos N | --ticket ID | --dir PATH [--back]`.
pub fn bump(mut ctx: Ctx, a: &crate::cli::BumpArgs) -> i32 {
    let sel = a.selector();
    match status::bump(&mut ctx, &sel, a.back) {
        Ok(0) => {
            eprintln!(
                "calmrun: no waiting job matches {}; see `calmrun status{}`",
                sel.describe(),
                queue_flag(&ctx)
            );
            1
        }
        Ok(n) => {
            let to = if a.back { "the end (prio low)" } else { "the front" };
            println!("moved {n} waiting job(s) to {to}");
            0
        }
        Err(e) => fail(&e),
    }
}

/// How many jobs wait and run in every queue of this state directory, for the pause messages.
/// Reads the state files as they are (no lock of their own, nothing pruned): call it with
/// `machine.lock` held, so that no job starts while it counts.
fn machine_counts(store: &crate::state::Store) -> (usize, usize) {
    let mut states = vec![store.peek()];
    states.extend(store.others().unwrap_or_default().into_iter().map(|o| o.state));
    let waiting = states
        .iter()
        .map(|s| scheduler::waiting_in_order(&s.jobs).len())
        .sum();
    let running = states
        .iter()
        .flat_map(|s| &s.jobs)
        .filter(|j| j.running())
        .count();
    (waiting, running)
}

/// `calmrun pause [DURATION] [--reason TEXT]`.
pub fn pause(ctx: Ctx, a: &PauseArgs) -> i32 {
    let reason = a.reason.as_deref().map(str::trim).filter(|r| !r.is_empty());
    let length = a.duration.unwrap_or(pause::DEFAULT_MS);
    let set = || -> crate::error::Result<(bool, usize, usize)> {
        let store = ctx.store()?;
        // Under the lock every admission takes: no job starts once this has returned.
        let _machine = store.machine_lock().map_err(Error::State)?;
        let now = now_ms();
        let was = pause::read(&ctx.home, now).map_err(Error::State)?;
        let p = pause::Pause {
            until_ms: now.saturating_add(length),
            at_ms: now,
            pid: std::process::id(),
            reason: reason.map(str::to_string),
        };
        pause::set(&ctx.home, &p).map_err(Error::State)?;
        let (waiting, running) = machine_counts(&store);
        Ok((was.is_some(), waiting, running))
    };
    let (replaced, waiting, running) = match set() {
        Ok(r) => r,
        Err(e) => return fail(&e),
    };
    println!(
        "paused for {}{}: no waiting job starts until then or `calmrun resume` ({waiting} waiting; \
         {running} running job(s) keep running)",
        pause::left(length),
        if replaced {
            " (replacing the pause in force)"
        } else {
            ""
        },
    );
    0
}

/// `calmrun resume`.
pub fn resume(ctx: Ctx) -> i32 {
    let clear = || -> crate::error::Result<Option<usize>> {
        let store = ctx.store()?;
        let _machine = store.machine_lock().map_err(Error::State)?;
        // Counted before any of them can start.
        let waiting = machine_counts(&store).0;
        let was = pause::clear(&ctx.home, now_ms()).map_err(Error::State)?;
        Ok(was.map(|_| waiting))
    };
    match clear() {
        Ok(Some(waiting)) => {
            println!("resumed: {waiting} waiting job(s) start as the machine has room");
            0
        }
        Ok(None) => {
            eprintln!("calmrun: note: the queue was not paused");
            0
        }
        Err(e) => fail(&e),
    }
}

/// `calmrun stop <id>` / `calmrun stop --label TEXT`.
pub fn stop(mut ctx: Ctx, a: &StopArgs) -> i32 {
    let sel = match (&a.job, &a.label) {
        (Some(id), _) => crate::stop::Selector::Id(*id),
        (None, Some(l)) => crate::stop::Selector::Label(l.clone()),
        (None, None) => {
            eprintln!("calmrun: stop needs a job id (see `calmrun status`) or --label TEXT");
            return 2;
        }
    };
    let wait = Duration::from_secs_f64(a.wait.clamp(0.0, 3600.0));
    let mut say = |l: &str| eprintln!("{l}");
    let (job, how) = match crate::stop::stop(&mut ctx, &sel, wait, &mut say) {
        Ok(Ok(done)) => done,
        Ok(Err(no)) => {
            eprintln!("{}", no.0);
            return 2;
        }
        Err(e) => return fail(&e),
    };
    let what = format!("job {} ({})", job.id, job.label);
    match how {
        crate::stop::Stopped::ByOwner => eprintln!(
            "calmrun: stopped {what}: its calmrun {}",
            if job.running() {
                "stopped the command and its process tree"
            } else {
                "took it out of the line"
            }
        ),
        crate::stop::Stopped::Killed { processes } => eprintln!(
            "calmrun: stopped {what}: its calmrun (pid {}) did not react within {}s, so it was \
             killed directly with {processes} process(es) of its tree, and the entry removed",
            job.pid,
            wait.as_secs()
        ),
        crate::stop::Stopped::CommandKilled { processes } => eprintln!(
            "calmrun: stopped {what}: its calmrun (pid {}) did not react within {}s and also \
             runs other jobs, so only the command was killed ({processes} process(es)); that \
             calmrun keeps running",
            job.pid,
            wait.as_secs()
        ),
        crate::stop::Stopped::NotKilled(why) => {
            eprintln!("{why}");
            return 1;
        }
        crate::stop::Stopped::OwnerGone => {
            eprintln!("calmrun: stopped {what}: its calmrun was already gone; removed the entry")
        }
        crate::stop::Stopped::Ticket => {
            eprintln!("calmrun: {what} was only a place kept for a ticket; dropped it")
        }
    }
    0
}

/// `calmrun doctor`.
pub fn doctor(mut ctx: Ctx) -> i32 {
    let free_now = ctx.sys.free_ram();
    print!(
        "{}",
        doctor::report(
            ctx.machine,
            &ctx.cfg,
            &ctx.home,
            &ctx.config_path,
            sys::physical_cores(),
            free_now
        )
    );
    0
}

/// `calmrun stats [--days N] [--json]`.
pub fn stats(days: u32, as_json: bool) -> i32 {
    const DAY_MS: u64 = 86_400_000;
    let home = config::home_dir();
    let text = history::read_all(&home.join("history.jsonl"));
    let rows = history::summarize(&text, now_ms().saturating_sub(days as u64 * DAY_MS));
    if as_json {
        println!("{}", serde_json::to_string_pretty(&rows).unwrap_or_default());
        return 0;
    }
    if rows.is_empty() {
        println!("no runs in the last {days} days");
        return 0;
    }
    println!("last {days} days:");
    let line = |a: &str, b: &str, cols: [String; 7]| {
        let [c, d, e, f, g, m, h] = cols;
        println!("  {a:<24} {b:<8} {c:>5} {d:>5} {e:>9} {f:>9} {g:>9} {m:>8} {h:>7}");
    };
    line(
        "label",
        "kind",
        [
            "runs", "fail", "avg wait", "max wait", "avg run", "max RAM", "gave up",
        ]
        .map(String::from),
    );
    for r in rows {
        line(
            &r.label,
            &r.kind,
            [
                r.runs.to_string(),
                r.failures.to_string(),
                history::human_ms(r.avg_wait_ms),
                history::human_ms(r.max_wait_ms),
                history::human_ms(r.avg_run_ms),
                r.max_mem_bytes
                    .map_or("-".into(), |b| format!("{:.1} GB", config::bytes_to_gb(b))),
                r.gave_up.to_string(),
            ],
        );
    }
    0
}

/// `calmrun hook claude`. Fails open: any problem means no output and exit 0.
pub fn hook(target: &HookTarget) -> i32 {
    let agent = match target {
        HookTarget::Claude => hook::Agent::Claude,
        HookTarget::Codex => hook::Agent::Codex,
        HookTarget::Copilot => hook::Agent::Copilot,
        HookTarget::Antigravity => hook::Agent::Antigravity,
        HookTarget::Opencode => hook::Agent::OpenCode,
        HookTarget::Pi => hook::Agent::Pi,
    };
    let mut input = String::new();
    if std::io::stdin().read_to_string(&mut input).is_err() {
        return 0;
    }
    let home = config::home_dir();
    let kinds = config::read_file_config(&config::config_path(&home))
        .map(|f| f.kinds)
        .unwrap_or_default();
    let program = hook::program_name();
    let opts = hook::Opts {
        mode: hook::Mode::from_env(),
        kinds: &kinds,
        program: &program,
        load: &queue_load,
    };
    if let Some(out) = hook::run(agent, &input, &opts) {
        println!("{out}");
    }
    0
}

/// One line on the machine-wide queue for an agent that is told to wait in it:
/// `Queue now: 3 of 3 points in use, 1 waiting.` `None` when the state cannot be read.
fn queue_load() -> Option<String> {
    let mut ctx = Ctx::load().ok()?;
    let state = status::snapshot(&mut ctx).ok()?;
    let budget = queue::effective_limits(ctx.limits(), &state).budget;
    let used = scheduler::used_points(&state.jobs, budget) + scheduler::leased_points(&state.leases, budget);
    let waiting = scheduler::waiting_in_order(&state.jobs).len();
    let now = now_ms();
    let paused = pause::current(&ctx.home, now)
        .map(|p| {
            let text = pause::describe(p.until_ms, p.reason.as_deref(), now);
            format!(" Note: {text}; jobs wait in line until then.")
        })
        .unwrap_or_default();
    Some(format!(
        "Queue now: {used} of {budget} points in use, {waiting} waiting.{paused}"
    ))
}

/// `calmrun init [--force]`.
pub fn init(force: bool) -> i32 {
    let home = config::home_dir();
    let path = config::config_path(&home);
    if path.exists() && !force {
        println!("{}", path.display());
        eprintln!("calmrun: config already exists (use --force to overwrite)");
        return 0;
    }
    let machine = match sys::Sys::new() {
        Ok(mut s) => s.machine(),
        Err(e) => return fail(&e),
    };
    let res = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|_| std::fs::write(&path, config::default_config_text(machine)));
    match res {
        Ok(()) => {
            println!("{}", path.display());
            0
        }
        Err(source) => fail(&Error::Write { path, source }),
    }
}

/// `calmrun setup …`.
pub fn setup(opts: setup::Options) -> i32 {
    let (text, code) = setup::run(&opts, &|k| std::env::var(k).ok());
    print!("{text}");
    code
}

/// Hidden test helper: sleep, log start/end, allocate, print, spawn a daemon.
pub fn probe(a: &ProbeArgs) -> i32 {
    /// How long the probe's daemon lives.
    const DAEMON_MS: &str = "6000";
    if a.exists.as_ref().is_some_and(|p| !p.exists()) {
        return 1;
    }
    if let Some(p) = &a.print_file {
        print!("{}", std::fs::read_to_string(p).unwrap_or_default());
    }
    if a.cat {
        let mut input = Vec::new();
        let _ = std::io::stdin().read_to_end(&mut input);
        use std::io::Write;
        let _ = std::io::stdout().write_all(&input);
    }
    if let Some(text) = &a.stderr {
        eprintln!("{text}");
    }
    for i in 0..a.ticks {
        if i > 0 {
            std::thread::sleep(Duration::from_millis(a.tick_ms));
        }
        println!("tick {i}");
    }
    if let Some(var) = &a.print_env {
        println!("{}", std::env::var(var).unwrap_or_default());
    }
    if a.print_args {
        println!("{}", serde_json::to_string(&a.rest).unwrap_or_default());
    }
    if let Some(pidfile) = &a.spawn_daemon {
        let exe = std::env::current_exe().unwrap_or_else(|_| "calmrun".into());
        let mut c = std::process::Command::new(exe);
        c.args(["__probe", "--sleep-ms", DAEMON_MS])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        // Same process group as this probe on Unix, like a real build daemon before it
        // detaches, so the test shows a normal exit leaves the group alone.
        if let Ok(child) = c.spawn() {
            let _ = std::fs::write(pidfile, child.id().to_string());
        }
    }
    let mark = |what: &str| {
        use std::io::Write;
        if let Some(p) = &a.log {
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
                // One write per line: concurrent appends must not interleave.
                let _ = f.write_all(format!("{what} {} {}\n", a.name, now_ms()).as_bytes());
            }
        }
    };
    mark("start");
    let burn = std::time::Instant::now();
    while burn.elapsed() < Duration::from_millis(a.burn_ms) {
        std::hint::black_box((0..10_000u64).sum::<u64>());
    }
    // Touch every page so the memory is really resident.
    let hog: Vec<u8> = vec![1u8; a.alloc_mb * 1024 * 1024];
    std::thread::sleep(Duration::from_millis(a.sleep_ms));
    std::hint::black_box(&hog);
    mark("end");
    a.exit
}

/// Hidden test helper: Ctrl+C to a process.
pub fn ctrl_c(pid: u32) -> i32 {
    i32::from(!runner::send_ctrl_c(pid))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Vec<String> {
        s.split(' ').map(String::from).collect()
    }

    #[test]
    fn rerun_hint_keeps_args_and_replaces_ticket() {
        assert_eq!(
            rerun_hint("calmrun", v("--wait-timeout 60 -- npx vitest run")),
            "calmrun --ticket {ticket} --wait-timeout 60 -- npx vitest run"
        );
        assert_eq!(
            rerun_hint("calmrun", v("--ticket 4 --cost 2 -- cargo test")),
            "calmrun --ticket {ticket} --cost 2 -- cargo test"
        );
        let h = rerun_hint("calmrun", vec!["--".into(), "echo".into(), "a b".into()]);
        assert!(
            h.ends_with("-- echo \"a b\"") || h.ends_with("-- echo 'a b'"),
            "{h}"
        );
    }
}

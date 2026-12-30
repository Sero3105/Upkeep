//! Runs an Update Plan. Each step starts as soon as the steps it depends on are done (its
//! package dependencies, its manager's self-update, providers it must run `after`), up to a
//! job limit derived from CPU cores and current load. Steps that share a tool (brew, npm, pip…)
//! never overlap, because those tools lock or corrupt shared state; their downloads (`prefetch`)
//! run ahead in parallel instead, so the serialized part is mostly unpacking. Admin steps in a
//! terminal run alone so the `sudo` prompt is readable; every other step gets no terminal, so
//! Ctrl-C reaches only Upkeep and the step really finishes. Every result is verified by re-reading
//! the installed version: an exit code 0 alone is never reported as "updated".

use crate::config;
use crate::history::{self, History, Record};
use crate::model::Update;
use crate::planner::Step;
use crate::providers::Provider;
use crate::shell::{CancelToken, Ctx, RunOpts, RunResult, STOP_GENTLY};
use crate::version;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Set by the CLI's SIGINT handler.
pub static INTERRUPTED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Debug, PartialEq)]
pub enum Outcome {
    /// Verified: the installed version is now the target.
    Success(String),
    /// Command succeeded but the result could not be confirmed.
    Unverified(String),
    AlreadyCurrent(String),
    Failed(String),
    Skipped(String),
    NotRun,
}

impl Outcome {
    pub fn key(&self) -> &'static str {
        match self {
            Outcome::Success(_) => "success",
            Outcome::Unverified(_) => "unverified",
            Outcome::AlreadyCurrent(_) => "already-current",
            Outcome::Failed(_) => "failed",
            Outcome::Skipped(_) => "skipped",
            Outcome::NotRun => "not-run",
        }
    }
    /// The target version is installed: there is nothing left to offer.
    pub fn done(&self) -> bool {
        matches!(self, Outcome::Success(_) | Outcome::AlreadyCurrent(_))
    }
    pub fn detail(&self) -> String {
        match self {
            Outcome::Success(v) => format!("now {v}"),
            Outcome::AlreadyCurrent(v) => format!("already at {v}"),
            Outcome::Unverified(s) | Outcome::Failed(s) | Outcome::Skipped(s) => s.clone(),
            Outcome::NotRun => "not run (interrupted)".into(),
        }
    }
}

/// Indices of the steps one command works for: several when they share a `brew upgrade`.
pub type Group = Arc<[usize]>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Waiting,
    Downloading,
    Installing,
    Verifying,
}

pub enum Event {
    /// These steps entered a phase. A step may go back to Waiting: downloaded ahead of its turn, or
    /// to be retried alone. Once Finished, a late Phase of a step means nothing.
    Phase(Group, Phase),
    /// Output of a command. It belongs to all its steps: which package it is about is not known.
    Line(Group, String),
    /// Homebrew seems to be on this step of a shared command now. A hint read from its wording, for
    /// display only: never use it to decide what a line belongs to or how a step went.
    Current(usize),
    /// The step gets the real terminal (true), where sudo may ask for the password, or gives it back
    /// (false). Print nothing in between but this step's own output.
    Terminal(usize, bool),
    /// Bytes downloaded so far and in total, when the command knows them.
    Bytes(usize, u64, Option<u64>),
    /// Final result and its history record (id for `history --show`, command, output, duration).
    /// Steps that never ran (`Outcome::NotRun`) have none.
    Finished(usize, Outcome, Box<Record>),
}

/// Lines `__app-install` prints for Upkeep, not for the user: `::phase downloading|installing|verifying`
/// and `::bytes DONE [TOTAL]`. They become events and are not kept as output.
fn marker(line: &str, owner: &Group) -> Option<Event> {
    if let Some(p) = line.strip_prefix("::phase ") {
        let p = match p.trim() {
            "downloading" => Phase::Downloading,
            "installing" => Phase::Installing,
            "verifying" => Phase::Verifying,
            _ => return None,
        };
        return Some(Event::Phase(owner.clone(), p));
    }
    let mut n = line.strip_prefix("::bytes ")?.split_whitespace().map(|n| n.parse().ok());
    Some(Event::Bytes(*owner.first()?, n.next()??, n.next().flatten()))
}

/// Who a line belongs to: the step's name, or "homebrew ×12" for a shared command.
pub fn label(steps: &[Step], g: &[usize]) -> String {
    match g {
        [i] => steps[*i].update.name.clone(),
        _ => format!("{} ×{}", g.first().map_or("", |&i| &steps[i].update.provider), g.len()),
    }
}

/// What `Control::skip` did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Skip {
    /// Not started yet: it never will.
    Skipped,
    /// It was running on its own: it is being stopped.
    Stopping,
    /// It shares a running command with other steps, or already ended: nothing was done.
    TooLate,
}

#[derive(Default)]
pub struct Control {
    abort: AtomicBool,
    skip: Mutex<HashSet<usize>>,
    /// Steps whose command was started; None = `Skip::TooLate`.
    running: Mutex<HashMap<usize, Option<CancelToken>>>,
    fetching: Mutex<HashMap<usize, CancelToken>>,
}

impl Control {
    /// Controlled stop: running steps finish, nothing new starts, downloads ahead are dropped.
    pub fn abort(&self) {
        self.abort.store(true, Ordering::SeqCst);
        self.fetching.lock().unwrap().values().for_each(CancelToken::cancel);
    }
    pub fn aborted(&self) -> bool {
        self.abort.load(Ordering::SeqCst) || INTERRUPTED.load(Ordering::SeqCst)
    }
    pub fn skip(&self, i: usize) -> Skip {
        let running = self.running.lock().unwrap();
        let done = match running.get(&i) {
            Some(None) => return Skip::TooLate,
            Some(Some(t)) => {
                t.cancel();
                Skip::Stopping
            }
            None => Skip::Skipped,
        };
        self.skip.lock().unwrap().insert(i);
        if let Some(t) = self.fetching.lock().unwrap().get(&i) {
            t.cancel();
        }
        done
    }
    fn skipped(&self, i: usize) -> bool {
        self.skip.lock().unwrap().contains(&i)
    }
}

/// One Upkeep at a time changes the system. The system drops the lock if the process dies.
fn lock(file: &str, wait: Duration) -> Result<std::fs::File, String> {
    std::fs::create_dir_all(config::root()).map_err(|e| format!("{}: {e}", config::root().display()))?;
    let f = std::fs::OpenOptions::new().create(true).append(true).open(config::path(file)).map_err(|e| format!("{file}: {e}"))?;
    let t = Instant::now();
    loop {
        match f.try_lock() {
            Ok(()) => return Ok(f),
            Err(std::fs::TryLockError::Error(e)) => return Err(format!("{file}: {e}")),
            Err(_) if t.elapsed() >= wait => return Err("Another Upkeep is installing right now. Wait until it is done, then try again.".into()),
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// Taken by `__app-install` and `__app-restore` while they work.
pub fn app_lock() -> Option<std::fs::File> {
    std::fs::create_dir_all(config::root()).ok()?;
    let f = std::fs::OpenOptions::new().create(true).append(true).open(config::path(config::APPS_LOCK)).ok()?;
    f.lock_shared().ok()?;
    Some(f)
}

/// Long enough for another Upkeep that is only starting up (`recover` holds the lock for a moment).
const LOCK_WAIT: Duration = Duration::from_secs(2);

/// Held for a whole run, from `begin` to the last step.
pub struct Run(#[expect(dead_code)] std::fs::File);

impl Drop for Run {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(config::path(config::JOURNAL));
    }
}

/// Call before `execute` and keep the result until it returns. Err = nothing may start; tell the user why.
pub fn begin(steps: &[Step]) -> Result<Run, String> {
    if let Some(why) = crate::planner::no_room(steps) {
        return Err(why);
    }
    let f = lock(config::LOCK, LOCK_WAIT)?;
    drop(lock(config::APPS_LOCK, LOCK_WAIT)?); // an app install left by a crashed Upkeep is still at work
    write_journal(config::JOURNAL, steps)?;
    Ok(Run(f))
}

fn write_journal(file: &str, steps: &[Step]) -> Result<(), String> {
    let v: Vec<&Update> = steps.iter().map(|s| &s.update).collect();
    config::write_atomic(file, &serde_json::to_string(&v).unwrap())?;
    // On the disk before anything is installed: it has to survive a power cut.
    std::fs::File::open(config::path(file)).and_then(|f| f.sync_all()).map_err(|e| format!("{file}: {e}"))
}

/// At launch: put right what a crash during a run left behind. Returns what to tell the user.
pub fn recover(ctx: &Ctx, providers: &[Box<dyn Provider>]) -> Option<String> {
    // Taken: that run, or an app install it left behind, is still at work. The next launch looks again.
    let _lock = lock(config::LOCK, Duration::ZERO).ok()?;
    let _apps = lock(config::APPS_LOCK, Duration::ZERO).ok()?;
    let mut msgs = crate::appinstall::recover(&ctx.app_dirs, false); // first: it can change what is installed
    msgs.extend(read_journal(ctx, providers, config::JOURNAL));
    (!msgs.is_empty()).then(|| msgs.join("\n"))
}

fn read_journal(ctx: &Ctx, providers: &[Box<dyn Provider>], file: &str) -> Option<String> {
    let text = std::fs::read_to_string(config::path(file)).ok()?;
    let updates: Vec<Update> = serde_json::from_str(&text).unwrap_or_default();
    let mut msg = String::from("The last install was interrupted. Installed now:");
    let mut done = vec![];
    for u in &updates {
        let v = providers.iter().find(|p| p.id() == u.provider).and_then(|p| p.installed_version(ctx, &u.name));
        msg += &match v {
            Some(v) if reached(u, &v) => {
                done.push(u);
                format!("\n  ✓ {} {v}: finished", u.name)
            }
            Some(v) => format!("\n  ✗ {} {v}: not updated to {}", u.name, u.latest),
            None => format!("\n  ? {}: version could not be read", u.name),
        };
    }
    config::log(&msg);
    crate::engine::forget(&updates.iter().map(|u| u.provider.as_str()).collect::<Vec<_>>());
    crate::engine::drop_done_saved(&done);
    let _ = std::fs::remove_file(config::path(file));
    Some(msg)
}

/// Is the target installed? A newer version will do, unless the target has a lower number than what
/// was installed (Homebrew does that when a formula changes its version scheme): then only that one.
fn reached(u: &Update, v: &str) -> bool {
    if version::other_hash(v, &u.latest) {
        false
    } else if version::is_newer(&u.current, &u.latest) {
        version::compare(v, &u.latest) == std::cmp::Ordering::Equal
    } else {
        !version::is_newer(&u.latest, v)
    }
}

/// Upper bound for the automatic job limit: past this, more parallel downloads just split the
/// same bandwidth.
const MAX_AUTO_JOBS: usize = 8;

/// How many steps may run at once. `running` = steps of ours already running, so our own
/// work doesn't count as somebody else's load.
pub fn job_limit(cfg: &config::Config, running: usize) -> usize {
    if !cfg.parallel {
        return 1;
    }
    if cfg.jobs > 0 {
        return cfg.jobs;
    }
    let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
    let busy = load_avg().map_or(0.0, |l| (l - running as f64).max(0.0));
    let free = (cores as f64 - busy).floor().max(0.0) as usize;
    free.clamp(2, cores.clamp(2, MAX_AUTO_JOBS))
}

/// 1-minute load average.
fn load_avg() -> Option<f64> {
    let mut l = [0f64; 3];
    (unsafe { libc::getloadavg(l.as_mut_ptr(), 3) } >= 1).then_some(l[0])
}

/// The program a command runs (`sudo x` → `x`, paths → basename): steps sharing it share its lock.
fn tool(cmd: Option<&Vec<String>>) -> String {
    let c = cmd.map(Vec::as_slice).unwrap_or_default();
    let c = if c.first().is_some_and(|s| s == "sudo") { &c[1..] } else { c };
    c.first().map(|s| s.rsplit('/').next().unwrap_or(s).to_string()).unwrap_or_default()
}

/// For each step, the earlier steps it must wait for. Only earlier indices: the plan is already
/// topologically ordered, and this keeps the graph acyclic whatever the input.
fn dependencies(providers: &[Box<dyn Provider>], steps: &[Step]) -> Vec<Vec<usize>> {
    let after: HashMap<&str, &[&str]> = providers.iter().map(|p| (p.id(), p.after())).collect();
    // Transitive: npm after homebrew after X still waits for X when homebrew has no steps.
    let before = |p: &str| {
        let mut seen: HashSet<&str> = HashSet::new();
        let mut todo: Vec<&str> = after.get(p).copied().unwrap_or_default().to_vec();
        while let Some(x) = todo.pop() {
            if seen.insert(x) {
                todo.extend(after.get(x).copied().unwrap_or_default());
            }
        }
        seen
    };
    steps
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let u = &s.update;
            let pre = before(&u.provider);
            (0..i)
                .filter(|&j| {
                    let t = &steps[j].update;
                    if t.provider == u.provider {
                        t.is_self_update || u.dependencies.contains(&t.name)
                    } else {
                        // npm, pip… need Homebrew's runtimes and libraries, never its apps.
                        pre.contains(t.provider.as_str()) && t.source != "Homebrew cask"
                    }
                })
                .collect()
        })
        .collect()
}

#[derive(Default)]
struct Sched {
    pending: Vec<bool>,
    done: Vec<bool>,
    /// Prefetch finished (or not needed): the install may start.
    fetched: Vec<bool>,
    tools: HashMap<String, usize>,
    running: usize,
    /// An admin step owns the terminal.
    exclusive: bool,
}

pub fn execute(
    ctx: &Ctx,
    providers: &[Box<dyn Provider>],
    steps: &[Step],
    interactive: bool,
    control: &Control,
    hist: &History,
    events: &(dyn Fn(Event) + Sync),
) -> Vec<Outcome> {
    let n = steps.len();
    let outcomes: Mutex<Vec<Outcome>> = Mutex::new(vec![Outcome::NotRun; n]);
    let deps = dependencies(providers, steps);
    let tools: Vec<String> = steps.iter().map(|s| tool(s.update.command.as_ref())).collect();
    let parallel = ctx.config.parallel;
    let prefetch: Vec<usize> = if parallel { (0..n).filter(|&i| steps[i].update.prefetch.is_some()).collect() } else { vec![] };
    let st = Mutex::new(Sched {
        pending: vec![true; n],
        done: vec![false; n],
        fetched: (0..n).map(|i| !prefetch.contains(&i)).collect(),
        ..Default::default()
    });
    let cv = Condvar::new();
    (0..n).for_each(|i| events(Event::Phase([i].into(), Phase::Waiting)));
    let solo = |i: usize| interactive && steps[i].update.requires_admin;

    // Next step allowed to start now, in plan order.
    let ready = |s: &Sched, i: usize| {
        if !s.pending[i] || s.exclusive || !deps[i].iter().all(|&j| s.done[j]) {
            return false;
        }
        if control.skipped(i) {
            return true; // resolves immediately, no slot needed
        }
        let free_tool = steps[i].update.independent || s.tools.get(&tools[i]).copied().unwrap_or(0) == 0;
        s.fetched[i] && free_tool && (!solo(i) || s.running == 0)
    };
    // Every pending step that can share step i's command, dependencies included (brew orders them).
    // One call for all: `brew upgrade lz4` alone would also upgrade its outdated dependents, i.e.
    // other steps of this plan, under lz4's name.
    let batch = |s: &Sched, i: usize| {
        let key = batch_key(&steps[i].update).filter(|_| !control.skipped(i));
        if key.is_none() {
            return vec![i];
        }
        (0..n).fold(vec![], |mut g, j| {
            if s.pending[j] && !control.skipped(j) && batch_key(&steps[j].update) == key && deps[j].iter().all(|d| s.done[*d] || g.contains(d)) {
                g.push(j);
            }
            g
        })
    };

    let worker = || {
        loop {
            let group = {
                let mut s = st.lock().unwrap();
                loop {
                    if control.aborted() {
                        control.abort(); // Ctrl-C only sets a flag: drop the downloads ahead too
                    }
                    if control.aborted() || !s.pending.contains(&true) {
                        cv.notify_all();
                        return;
                    }
                    let room = s.running < job_limit(&ctx.config, s.running);
                    let next = (0..n)
                        .filter(|&i| ready(&s, i) && (room || control.skipped(i)))
                        .map(|i| (i, batch(&s, i)))
                        .find(|(_, g)| g.len() == 1 || g.iter().all(|&j| s.fetched[j]));
                    if let Some((i, group)) = next {
                        group.iter().for_each(|&j| s.pending[j] = false);
                        s.running += 1;
                        *s.tools.entry(tools[i].clone()).or_default() += 1;
                        s.exclusive = solo(i);
                        break group;
                    }
                    // Timeout: load average and abort flags change without a notification.
                    s = cv.wait_timeout(s, Duration::from_millis(500)).unwrap().0;
                }
            };
            let os = run_group(ctx, providers, steps, &group, interactive, control, hist, events);
            let mut out = outcomes.lock().unwrap();
            group.iter().zip(os).for_each(|(&j, o)| out[j] = o);
            drop(out);
            let i = group[0];
            let mut s = st.lock().unwrap();
            group.iter().for_each(|&j| s.done[j] = true);
            s.running -= 1;
            *s.tools.get_mut(&tools[i]).unwrap() -= 1;
            if solo(i) {
                s.exclusive = false;
            }
            cv.notify_all();
        }
    };

    let next_fetch = AtomicUsize::new(0);
    let fetcher = || {
        while let Some(&i) = prefetch.get(next_fetch.fetch_add(1, Ordering::SeqCst)) {
            fetch(ctx, &steps[i], i, control, events);
            st.lock().unwrap().fetched[i] = true;
            cv.notify_all();
        }
    };

    // Enough threads for the highest limit; `job_limit` decides, live, how many actually work.
    let workers = match (parallel, ctx.config.jobs) {
        (false, _) => 1,
        (true, 0) => MAX_AUTO_JOBS,
        (true, j) => j,
    };
    let fetchers = job_limit(&ctx.config, 0).min(prefetch.len());
    std::thread::scope(|s| {
        for _ in 0..fetchers {
            s.spawn(fetcher);
        }
        for _ in 0..workers.min(n.max(1)) {
            s.spawn(worker);
        }
    });
    // A cached scan of a provider we just changed things with would show stale updates.
    crate::engine::forget(&steps.iter().map(|s| s.update.provider.as_str()).collect::<Vec<_>>());
    let outcomes = outcomes.into_inner().unwrap();
    let done: Vec<&Update> = steps.iter().zip(&outcomes).filter(|(_, o)| o.done()).map(|(s, _)| &s.update).collect();
    crate::engine::drop_done_saved(&done);
    outcomes
}

/// Download ahead of the install. Errors are only noted: the install downloads by itself.
fn fetch(ctx: &Ctx, step: &Step, i: usize, control: &Control, events: &(dyn Fn(Event) + Sync)) {
    let Some(cmd) = &step.update.prefetch else { return };
    let token = CancelToken::default();
    {
        // `abort` and `skip` set their flag before they take this lock: neither can miss the token.
        let mut fetching = control.fetching.lock().unwrap();
        if control.aborted() || control.skipped(i) {
            return;
        }
        fetching.insert(i, token.clone());
    }
    let argv: Vec<&str> = cmd.iter().map(String::as_str).collect();
    events(Event::Phase([i].into(), Phase::Downloading));
    let r = ctx.runner.run(
        &argv,
        &RunOpts { timeout: Duration::from_secs(ctx.config.command_timeout), env: tool_env(&step.update.provider, cmd), cancel: Some(token), ..Default::default() },
    );
    control.fetching.lock().unwrap().remove(&i);
    if r.cancelled {
        return;
    }
    events(Event::Phase([i].into(), Phase::Waiting));
    if r.ok() {
        events(Event::Line([i].into(), "downloaded ahead of install".into()));
    } else {
        config::log(&format!("prefetch failed: {}: {}", cmd.join(" "), explain(&r)));
        events(Event::Line([i].into(), "download ahead failed; the install will download it".into()));
    }
}

/// Tool output that is not progress of a package: brew's plan, summary and caveats, headings that
/// repeat what the step's own line says, per-file bookkeeping. Kept in history, left out of the live
/// view. In brew's output a heading rules the lines below it: `quiet` carries that between calls.
fn noise(l: &str, quiet: &mut bool, brew: bool) -> bool {
    const QUIET: [&str; 12] = [
        "Backing up ", "Removing ", "Moving ", "Purging files ", "Cleanup", "Fetching ", "Would upgrade ", "Not upgrading ", "Upgrading ", "Upgraded ", "Installing ", "Caveats",
    ];
    let l = l.trim();
    if let Some(h) = l.strip_prefix("==> ") {
        // A bare package name is a sub-heading of the caveats.
        if QUIET.iter().any(|p| h.starts_with(p)) {
            *quiet = true;
        } else if h.contains(' ') {
            *quiet = false;
        }
    } else if !brew || ["Error", "Warning", "🍺", "Stopping"].iter().any(|p| l.starts_with(p)) {
        *quiet = false;
    }
    *quiet || l.starts_with("Removing: ")
}

/// Keep Homebrew from refreshing its index, printing hints or asking: the user already confirmed here.
fn tool_env(provider: &str, cmd: &[String]) -> Vec<(&'static str, &'static str)> {
    if provider == "homebrew" || cmd.first().is_some_and(|c| c == "brew") {
        vec![("HOMEBREW_NO_AUTO_UPDATE", "1"), ("HOMEBREW_NO_ENV_HINTS", "1"), ("HOMEBREW_NO_ASK", "1")]
    } else {
        vec![]
    }
}

/// Steps whose commands differ only in the trailing package name can share one invocation.
/// Measured: each `brew upgrade` call spends ~1.1s loading Homebrew, the package itself ~0.4s.
fn batch_key(u: &Update) -> Option<String> {
    let c = u.command.as_ref()?;
    let ok = !u.requires_admin && c.len() >= 3 && c[0] == "brew" && c[1] == "upgrade" && c.last() == Some(&u.name);
    ok.then(|| c[..c.len() - 1].join(" "))
}

/// The package a line of shared brew output seems to move on to; None = still the previous one.
/// A guess from brew's wording, good for `Event::Current` only.
/// The last name counts (`Upgrading node dependency: simdjson`), the longest if two start together.
fn subject(line: &str, names: &[&str]) -> Option<usize> {
    let line = line.trim();
    let moves = ["==> Upgrading ", "==> Installing ", "==> Pouring ", "🍺", "Error", "Warning"].iter().any(|p| line.starts_with(p));
    if !moves || line.starts_with("==> Installing dependencies for ") {
        return None;
    }
    let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || "_@".contains(c));
    let last = |n: &str| {
        line.rmatch_indices(n).map(|(at, _)| at).find(|&at| {
            let before = line[..at].chars().next_back();
            !word(before) && before != Some('-') && !word(line[at + n.len()..].chars().next())
        })
    };
    (0..names.len()).filter_map(|k| Some((last(names[k])?, names[k].len(), k))).max().map(|m| m.2)
}

fn record(u: &Update) -> Record {
    Record {
        id: history::new_id(),
        date: config::now(),
        name: u.name.clone(),
        provider: u.provider.clone(),
        category: u.category,
        from: u.current.clone(),
        to: u.latest.clone(),
        operation: "update".into(),
        command: u.command.clone().unwrap_or_default(),
        ..Default::default()
    }
}

fn finish(hist: &History, events: &(dyn Fn(Event) + Sync), i: usize, u: &Update, rec: &mut Record, o: Outcome) -> Outcome {
    rec.outcome = o.key().into();
    rec.detail = Some(o.detail());
    if matches!(o, Outcome::Success(_) | Outcome::Unverified(_)) {
        rec.rollback = u.rollback.clone();
    }
    if let Err(e) = hist.append(rec) {
        config::log(&format!("history write failed: {e}"));
    }
    config::log(&format!("{} {} {} -> {}: {}", rec.provider, rec.name, rec.from, rec.to, o.detail()));
    events(Event::Finished(i, o.clone(), Box::new(rec.clone())));
    o
}

/// Run one step, or several batchable ones with a single command. Every step is still checked,
/// verified and recorded on its own; in a batch, a step that didn't end up updated is retried
/// alone, so a failure carries that package's own error.
#[allow(clippy::too_many_arguments)]
fn run_group(
    ctx: &Ctx,
    providers: &[Box<dyn Provider>],
    steps: &[Step],
    group: &[usize],
    interactive: bool,
    control: &Control,
    hist: &History,
    events: &(dyn Fn(Event) + Sync),
) -> Vec<Outcome> {
    let provider = |i: usize| providers.iter().find(|p| p.id() == steps[i].update.provider);
    let installed = |i: usize| provider(i).and_then(|p| p.installed_version(ctx, &steps[i].update.name));
    let mut recs: Vec<Record> = group.iter().map(|&i| record(&steps[i].update)).collect();
    let mut out: Vec<Option<Outcome>> = vec![None; group.len()];
    for (k, &i) in group.iter().enumerate() {
        let u = &steps[i].update;
        if control.aborted() {
            out[k] = Some(Outcome::NotRun);
            continue;
        }
        let early = if control.skipped(i) {
            Some(Outcome::Skipped("skipped by user".into()))
        } else if u.requires_admin && !interactive {
            Some(Outcome::Skipped("needs administrator password: run `upkeep update` in a terminal".into()))
        } else if u.command.is_none() {
            Some(Outcome::Skipped("no command: manual update".into()))
        } else {
            // Already done (e.g. pulled in by an earlier dependency upgrade, or a previous interrupted run).
            installed(i).filter(|v| reached(u, v)).map(Outcome::AlreadyCurrent)
        };
        if let Some(o) = early {
            out[k] = Some(finish(hist, events, i, u, &mut recs[k], o));
        }
    }
    let token = CancelToken::default();
    // Claimed under the lock `skip` takes: a skip comes before this, or is told what it can still do.
    let todo: Vec<usize> = {
        let mut running = control.running.lock().unwrap();
        let todo: Vec<usize> = (0..group.len()).filter(|&k| out[k].is_none() && !control.skipped(group[k])).collect();
        running.extend(todo.iter().map(|&k| (group[k], (todo.len() == 1).then(|| token.clone()))));
        todo
    };
    for k in 0..group.len() {
        if out[k].is_none() && !todo.contains(&k) {
            out[k] = Some(finish(hist, events, group[k], &steps[group[k]].update, &mut recs[k], Outcome::Skipped("skipped by user".into())));
        }
    }
    if let Some(&first) = todo.first() {
        let batch = todo.len() > 1;
        let mut cmd = steps[group[first]].update.command.clone().unwrap_or_default();
        if batch {
            cmd.pop();
            cmd.extend(todo.iter().map(|&k| steps[group[k]].update.name.clone()));
        }
        let names: Vec<&str> = todo.iter().map(|&k| steps[group[k]].update.name.as_str()).collect();
        let tail = Mutex::new(VecDeque::new());
        let brew = cmd.first().is_some_and(|c| c == "brew");
        let owner: Group = todo.iter().map(|&k| group[k]).collect();
        let live = Mutex::new((None, false));
        let on_line = |l: &str| {
            if let Some(e) = marker(l, &owner) {
                return events(e);
            }
            let (cur, quiet) = &mut *live.lock().unwrap();
            if let Some(k) = subject(l, &names).filter(|k| batch && *cur != Some(*k)) {
                *cur = Some(k);
                events(Event::Current(owner[k]));
            }
            if !noise(l, quiet, brew) {
                events(Event::Line(owner.clone(), l.to_string()));
            }
            let mut t = tail.lock().unwrap();
            t.push_back(l.to_string());
            if t.len() > 200 {
                t.pop_front();
            }
        };
        config::log(&format!("run: {}", cmd.join(" ")));
        events(Event::Phase(owner.clone(), Phase::Installing));
        let started = Instant::now();
        let argv: Vec<&str> = cmd.iter().map(String::as_str).collect();
        // A shared command gets more time, not the sum: 15 formulae would have 7.5 hours to hang.
        // An app install ends by itself when its download stalls; a slow one may take hours.
        let app = cmd.get(1).is_some_and(|c| c == "__app-install");
        // macOS updates are gigabytes too, and root's process can't be stopped anyway.
        let slow = app || cmd.iter().any(|c| c == "softwareupdate");
        let one = if slow { ctx.config.command_timeout.max(6 * 3600) } else { ctx.config.command_timeout };
        let timeout = (one * todo.len() as u64).min(one.max(2 * 3600));
        let run = |detach_tty: bool| {
            let env = tool_env(&steps[group[first]].update.provider, &cmd);
            if !detach_tty {
                events(Event::Terminal(group[first], true));
            }
            let r = ctx.runner.run(&argv, &RunOpts { timeout: Duration::from_secs(timeout), env, on_line: Some(&on_line), cancel: Some(token.clone()), detach_tty, stop: STOP_GENTLY });
            if !detach_tty {
                events(Event::Terminal(group[first], false));
            }
            r
        };
        // The terminal goes only to a step that needs a password. A process group of its own would not
        // do for the others: a background group that asks for one is suspended (SIGTTIN) and hangs.
        let terminal = interactive && steps[group[first]].update.requires_admin;
        let mut r = run(!terminal);
        if interactive && !terminal && !batch && !r.ok() && needs_password(&r) && !r.cancelled && !control.aborted() {
            events(Event::Line(owner.clone(), "needs your password: trying again in the terminal".into()));
            r = run(false);
        }
        control.running.lock().unwrap().extend(todo.iter().map(|&k| (group[k], None)));
        let took = started.elapsed().as_secs_f64();
        let batch_id = history::new_id();
        events(Event::Phase(owner.clone(), Phase::Verifying));
        let tail: Vec<String> = tail.into_inner().unwrap().into();
        // Version read back, yet brew failed: doubt it if no package was left behind to explain that, or
        // if linking failed (the version is read from `opt`, which brew links first).
        let doubt = batch && r.status != 0 && !r.timed_out && (link_failed(&r) || todo.iter().all(|&k| installed(group[k]).is_some_and(|v| reached(&steps[group[k]].update, &v))));
        for &k in &todo {
            let i = group[k];
            let u = &steps[i].update;
            let v = installed(i);
            let updated = v.clone().filter(|v| reached(u, v));
            let o = if batch && updated.is_none() && !control.aborted() {
                // The shared command failed, or left this one behind.
                events(Event::Phase([i].into(), Phase::Waiting));
                events(Event::Line([i].into(), "not updated by the shared command: retrying on its own".into()));
                out[k] = Some(run_group(ctx, providers, steps, &[i], interactive, control, hist, events).remove(0));
                continue;
            } else if (batch || r.cancelled || r.timed_out) && let Some(v) = updated {
                if doubt { Outcome::Unverified(format!("now {v}, but Homebrew reported a problem: {}", explain(&r))) } else { Outcome::Success(v) }
            } else if r.cancelled {
                Outcome::Skipped("stopped by user".into())
            } else if r.timed_out {
                Outcome::Failed(format!("timed out after {timeout}s"))
            } else if r.status != 0 {
                Outcome::Failed(explain(&r))
            } else {
                match v {
                    Some(v) if reached(u, &v) => Outcome::Success(v),
                    Some(v) if version::compare(&v, &u.current).is_ne() => Outcome::Unverified(format!("now {v}, expected {}", u.latest)),
                    Some(v) if u.requires_restart => Outcome::Unverified(format!("installed: restart the Mac to finish (still {v} until then)")),
                    Some(v) => Outcome::Unverified(format!("command succeeded but version is still {v}")),
                    None => Outcome::Unverified("exit code 0; version could not be re-checked".into()),
                }
            };
            if ctx.config.strip_quarantine && matches!(o, Outcome::Success(_) | Outcome::Unverified(_))
                && let Some(app) = &u.app_path {
                    let x = ctx.runner.run(&["xattr", "-dr", "com.apple.quarantine", app], &RunOpts { timeout: Duration::from_secs(60), ..Default::default() });
                    if !x.ok() {
                        config::log(&format!("could not remove quarantine from {app}: {}", x.err.trim()));
                    }
                }
            let rec = &mut recs[k];
            rec.command = cmd.clone();
            rec.duration = took;
            rec.output_tail = tail.clone();
            if batch {
                (rec.shared, rec.batch) = (todo.len(), batch_id.clone());
            }
            out[k] = Some(finish(hist, events, i, u, rec, o));
        }
    }
    out.into_iter().map(|o| o.unwrap_or(Outcome::NotRun)).collect()
}

/// sudo wanted a password and had no terminal to read it from.
fn needs_password(r: &RunResult) -> bool {
    let src = if r.err.trim().is_empty() { &r.out } else { &r.err };
    ["a terminal is required", "password is required", "sudo:"].iter().any(|k| src.contains(k))
}

/// Homebrew 7 wording, then the older one.
fn link_failed(r: &RunResult) -> bool {
    [&r.err, &r.out].iter().any(|s| s.contains("Homebrew could not link ") || s.contains("The `brew link` step did not complete"))
}

fn explain(r: &RunResult) -> String {
    let src = if r.err.trim().is_empty() { &r.out } else { &r.err };
    // Progress lines of `__app-install` are for Upkeep, never for the user.
    let lines: Vec<&str> = src.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with("::phase ") && !l.starts_with("::bytes ")).collect();
    let tail = lines[lines.len().saturating_sub(3)..].join(" | ");
    if needs_password(r) {
        format!("needs administrator password: run `upkeep update` in a terminal ({tail})")
    } else {
        let has = |keys: &[&str]| keys.iter().any(|k| src.contains(k));
        let cause = if has(&["No space left on device", "ENOSPC"]) {
            "the disk is full: "
        } else if has(&["Could not resolve host", "Failed to connect to", "Network is unreachable", "ENOTFOUND", "Temporary failure in name resolution"]) {
            "no network connection: "
        } else {
            ""
        };
        format!("{cause}exit {}: {tail}", r.status)
    }
}

/// Re-run the recorded rollback command and verify the old version is back. Err = nothing was done.
pub fn rollback(ctx: &Ctx, providers: &[Box<dyn Provider>], rec: &Record, interactive: bool, hist: &History, on_line: &(dyn Fn(&str) + Sync)) -> Result<Record, String> {
    let cmd = rec.rollback.clone().ok_or("this operation has no supported rollback")?;
    let _lock = lock(config::LOCK, LOCK_WAIT)?;
    drop(lock(config::APPS_LOCK, LOCK_WAIT)?);
    let argv: Vec<&str> = cmd.iter().map(String::as_str).collect();
    config::log(&format!("rollback: {}", cmd.join(" ")));
    let started = Instant::now();
    let r = ctx.runner.run(
        &argv,
        &RunOpts { timeout: Duration::from_secs(ctx.config.command_timeout), on_line: Some(on_line), detach_tty: !interactive, stop: STOP_GENTLY, ..Default::default() },
    );
    let verified = providers.iter().find(|p| p.id() == rec.provider).and_then(|p| p.installed_version(ctx, &rec.name));
    let o = if !r.ok() && !interactive && needs_password(&r) {
        // The command first: the app shows this on one line.
        Outcome::Failed(format!("run `upkeep history --undo {}` in a terminal, it needs your password", rec.id))
    } else if !r.ok() {
        Outcome::Failed(explain(&r))
    } else {
        match verified {
            Some(v) if version::compare(&v, &rec.from) == std::cmp::Ordering::Equal => Outcome::Success(v),
            Some(v) => Outcome::Unverified(format!("now {v}, expected {}", rec.from)),
            None => Outcome::Unverified("exit code 0; version could not be re-checked".into()),
        }
    };
    let new = Record {
        id: history::new_id(),
        date: config::now(),
        name: rec.name.clone(),
        provider: rec.provider.clone(),
        category: rec.category,
        from: rec.to.clone(),
        to: rec.from.clone(),
        operation: "rollback".into(),
        command: cmd,
        duration: started.elapsed().as_secs_f64(),
        shared: 0,
        batch: String::new(),
        outcome: o.key().into(),
        detail: Some(o.detail()),
        rollback: None,
        output_tail: r.out.lines().rev().take(50).map(String::from).collect::<Vec<_>>().into_iter().rev().collect(),
    };
    hist.append(&new)?;
    Ok(new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::*;
    use crate::planner::{Risk, Step};
    use crate::shell::Runner;
    use crate::shell::mock::{MockRunner, ctx};

    /// Provider whose installed version comes from `fake-ver <name>`.
    struct Fake;
    impl Provider for Fake {
        fn id(&self) -> &'static str {
            "fake"
        }
        fn name(&self) -> &'static str {
            "fake"
        }
        fn category(&self) -> Category {
            Category::Packages
        }
        fn available(&self, _: &Ctx) -> bool {
            true
        }
        fn scan(&self, _: &Ctx) -> Result<ScanResult, String> {
            Ok(ScanResult::default())
        }
        fn installed_version(&self, ctx: &Ctx, name: &str) -> Option<String> {
            ctx.out(&["fake-ver", name], 5).map(|s| s.trim().to_string())
        }
    }

    fn step(name: &str, admin: bool) -> Step {
        Step {
            update: Update {
                name: name.into(),
                provider: "fake".into(),
                current: "1.0".into(),
                latest: "2.0".into(),
                support: Support::Supported,
                command: Some(vec!["fake-up".into(), name.into()]),
                rollback: Some(vec!["fake-down".into(), name.into()]),
                requires_admin: admin,
                ..Default::default()
            },
            risk: Risk::Low,
            reasons: vec![],
            linked_by: None,
            stage: 0,
        }
    }

    fn hist() -> (History, std::path::PathBuf) {
        let p = std::env::temp_dir().join(format!("upkeep-exec-{}-{}.jsonl", std::process::id(), history::new_id()));
        (History::at(p.clone()), p)
    }

    #[test]
    fn verifies_results_and_records_history() {
        let runner = MockRunner::new(&[])
            // ok: 1.0 before, 2.0 after
            .on("fake-ver ok", 0, "1.0").on("fake-ver ok", 0, "2.0").on("fake-up ok", 0, "done")
            // done: already current, must not run the command
            .on("fake-ver done", 0, "2.0")
            // bad: command fails
            .on("fake-ver bad", 0, "1.0").on("fake-up bad", 1, "")
            // same: exit 0 but nothing changed
            .on("fake-ver same", 0, "1.0").on("fake-up same", 0, "");
        let c = ctx(runner);
        let steps = vec![step("ok", false), step("done", false), step("bad", false), step("same", false), step("root", true)];
        let (h, p) = hist();
        let providers: Vec<Box<dyn Provider>> = vec![Box::new(Fake)];
        let out = execute(&c, &providers, &steps, false, &Control::default(), &h, &|_| {});
        assert_eq!(out[0], Outcome::Success("2.0".into()));
        assert_eq!(out[1], Outcome::AlreadyCurrent("2.0".into()));
        assert!(matches!(out[2], Outcome::Failed(_)));
        assert!(matches!(out[3], Outcome::Unverified(_)), "exit 0 without version change is not a success");
        assert!(matches!(&out[4], Outcome::Skipped(s) if s.contains("administrator")), "no sudo in non-interactive mode");
        let (recs, _) = h.load();
        assert_eq!(recs.len(), 5);
        let ok = recs.iter().find(|r| r.name == "ok").unwrap();
        assert_eq!(ok.rollback.as_ref().unwrap()[0], "fake-down");
        assert!(recs.iter().find(|r| r.name == "bad").unwrap().rollback.is_none());
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn a_second_run_is_refused_while_one_holds_the_lock() {
        let first = lock("test.lock", Duration::ZERO).unwrap();
        assert!(lock("test.lock", Duration::from_millis(60)).unwrap_err().contains("Another Upkeep"));
        drop(first);
        // Waits: a process another test is starting holds a copy of every open file until its exec.
        assert!(lock("test.lock", LOCK_WAIT).is_ok());
    }

    #[test]
    fn app_installs_share_a_lock_that_keeps_the_next_run_out() {
        let (a, b) = (app_lock().unwrap(), app_lock().unwrap());
        assert!(lock(config::APPS_LOCK, Duration::ZERO).is_err());
        drop((a, b));
        assert!(lock(config::APPS_LOCK, LOCK_WAIT).is_ok());
    }

    #[test]
    fn a_leftover_journal_tells_what_finished() {
        let c = ctx(MockRunner::new(&[]).on("fake-ver j1", 0, "2.0").on("fake-ver j2", 0, "1.0"));
        let providers: Vec<Box<dyn Provider>> = vec![Box::new(Fake)];
        let file = "test-journal.json";
        assert_eq!(read_journal(&c, &providers, file), None, "a clean finish leaves none");
        write_journal(file, &[step("j1", false), step("j2", false), step("j3", false)]).unwrap();
        let msg = read_journal(&c, &providers, file).unwrap();
        assert!(msg.contains("✓ j1 2.0") && msg.contains("✗ j2 1.0") && msg.contains("? j3"), "{msg}");
        assert_eq!(read_journal(&c, &providers, file), None, "told once");
    }

    #[test]
    fn a_target_with_a_lower_number_must_match_exactly() {
        let mut u = step("openssl@3", false).update;
        (u.current, u.latest) = ("3.6.4".into(), "3.5.10".into());
        assert!(!reached(&u, "3.6.4") && reached(&u, "3.5.10"));
        (u.current, u.latest) = ("1.0".into(), "2.0".into());
        assert!(!reached(&u, "1.0") && reached(&u, "2.0") && reached(&u, "2.1"));
    }

    #[test]
    fn skip_and_abort() {
        let c = ctx(MockRunner::new(&[]).on("fake-ver a", 0, "1.0").on("fake-ver b", 0, "1.0"));
        let steps = vec![step("a", false), step("b", false)];
        let (h, p) = hist();
        let providers: Vec<Box<dyn Provider>> = vec![Box::new(Fake)];
        let ctl = Control::default();
        ctl.skip(0);
        ctl.abort();
        let out = execute(&c, &providers, &steps, false, &ctl, &h, &|_| {});
        assert_eq!(out, vec![Outcome::NotRun, Outcome::NotRun], "abort wins over everything");
        let ctl = Control::default();
        ctl.skip(0);
        let out = execute(&c, &providers, &steps[..1], false, &ctl, &h, &|_| {});
        assert!(matches!(out[0], Outcome::Skipped(_)));
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn rollback_runs_recorded_command_and_verifies() {
        let c = ctx(MockRunner::new(&[]).on("fake-down ok", 0, "").on("fake-ver ok", 0, "1.0"));
        let (h, p) = hist();
        let providers: Vec<Box<dyn Provider>> = vec![Box::new(Fake)];
        let rec = Record { name: "ok".into(), provider: "fake".into(), from: "1.0".into(), to: "2.0".into(), rollback: Some(vec!["fake-down".into(), "ok".into()]), ..Default::default() };
        let r = rollback(&c, &providers, &rec, false, &h, &|_| {}).unwrap();
        assert_eq!((r.outcome.as_str(), r.operation.as_str(), r.to.as_str()), ("success", "rollback", "1.0"));
        assert!(rollback(&c, &providers, &Record::default(), false, &h, &|_| {}).is_err());
        // A password can't be typed in the app: say where it can.
        let c = ctx(MockRunner::new(&[]).on("fake-down ok", 1, "sudo: a terminal is required to read the password"));
        let r = rollback(&c, &providers, &Record { id: "ab12".into(), ..rec }, false, &h, &|_| {}).unwrap();
        assert!(r.failed() && r.detail.unwrap().contains("`upkeep history --undo ab12` in a terminal"));
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn strips_quarantine_only_when_enabled_and_command_succeeded() {
        let m = std::sync::Arc::new(MockRunner::new(&[]).on("fake-ver ok", 0, "1.0").on("fake-ver ok", 0, "2.0").on("fake-up ok", 0, "").on("xattr -dr com.apple.quarantine /Applications/Ok.app", 0, ""));
        let mut c = ctx(MockRunner::new(&[]));
        c.runner = m.clone();
        let mut s = step("ok", false);
        s.update.app_path = Some("/Applications/Ok.app".into());
        let (h, p) = hist();
        let providers: Vec<Box<dyn Provider>> = vec![Box::new(Fake)];
        execute(&c, &providers, std::slice::from_ref(&s), false, &Control::default(), &h, &|_| {});
        assert!(!m.calls.lock().unwrap().iter().any(|k| k.starts_with("xattr")), "off by default");
        c.config.strip_quarantine = true;
        m.responses.lock().unwrap().insert("fake-ver ok".into(), VecDeque::from([RunResult { out: "1.0".into(), ..Default::default() }, RunResult { out: "2.0".into(), ..Default::default() }]));
        execute(&c, &providers, std::slice::from_ref(&s), false, &Control::default(), &h, &|_| {});
        assert!(m.calls.lock().unwrap().iter().any(|k| k == "xattr -dr com.apple.quarantine /Applications/Ok.app"));
        let _ = std::fs::remove_file(p);
    }

    /// Records which commands overlap in time. Every command takes 40ms.
    #[derive(Default)]
    struct Timeline {
        live: Mutex<Vec<String>>,
        overlaps: Mutex<Vec<(String, String)>>,
        order: Mutex<Vec<String>>,
    }
    impl crate::shell::Runner for Timeline {
        fn run(&self, argv: &[&str], _: &RunOpts) -> RunResult {
            let key = argv.join(" ");
            if argv[0] == "fake-ver" {
                return RunResult { out: "1.0".into(), ..Default::default() };
            }
            {
                let mut live = self.live.lock().unwrap();
                self.overlaps.lock().unwrap().extend(live.iter().map(|o| (o.clone(), key.clone())));
                live.push(key.clone());
                self.order.lock().unwrap().push(key.clone());
            }
            std::thread::sleep(Duration::from_millis(40));
            self.live.lock().unwrap().retain(|k| *k != key);
            RunResult::default()
        }
        fn which(&self, _: &str) -> Option<String> {
            None
        }
    }

    fn timed(steps: &[Step], jobs: usize) -> std::sync::Arc<Timeline> {
        let t = std::sync::Arc::new(Timeline::default());
        let mut c = ctx(MockRunner::new(&[]));
        c.runner = t.clone();
        c.config.jobs = jobs;
        let (h, p) = hist();
        let providers: Vec<Box<dyn Provider>> = vec![Box::new(Fake)];
        execute(&c, &providers, steps, false, &Control::default(), &h, &|_| {});
        let _ = std::fs::remove_file(p);
        t
    }

    fn overlap(t: &Timeline, a: &str, b: &str) -> bool {
        t.overlaps.lock().unwrap().iter().any(|(x, y)| (x.contains(a) && y.contains(b)) || (x.contains(b) && y.contains(a)))
    }

    #[test]
    fn same_tool_never_overlaps_but_downloads_and_independent_steps_do() {
        let mut steps: Vec<Step> = ["a", "b", "c"].iter().map(|n| step(n, false)).collect();
        for s in &mut steps {
            s.update.prefetch = Some(vec!["fake-fetch".into(), s.update.name.clone()]);
        }
        let mut x = step("x", false);
        x.update.command = Some(vec!["/bin/app-install".into(), "x".into()]);
        x.update.independent = true;
        let mut y = x.clone();
        y.update.name = "y".into();
        y.update.command = Some(vec!["/bin/app-install".into(), "y".into()]);
        steps.extend([x, y]);
        let t = timed(&steps, 4);
        assert!(!overlap(&t, "fake-up a", "fake-up b") && !overlap(&t, "fake-up b", "fake-up c") && !overlap(&t, "fake-up a", "fake-up c"), "one brew-like tool at a time");
        assert!(overlap(&t, "fake-fetch", "fake-fetch"), "downloads run side by side");
        assert!(overlap(&t, "app-install x", "app-install y"), "independent steps run side by side");
        let order = t.order.lock().unwrap();
        let at = |k: &str| order.iter().position(|o| o == k).unwrap();
        for n in ["a", "b", "c"] {
            assert!(at(&format!("fake-fetch {n}")) < at(&format!("fake-up {n}")), "install waits for its download");
        }
    }

    #[test]
    fn serial_when_parallel_is_off() {
        let mut x = step("x", false);
        x.update.independent = true;
        let mut y = x.clone();
        y.update.name = "y".into();
        y.update.command = Some(vec!["fake-up".into(), "y".into()]);
        let t = std::sync::Arc::new(Timeline::default());
        let mut c = ctx(MockRunner::new(&[]));
        c.runner = t.clone();
        c.config.parallel = false;
        let (h, p) = hist();
        let providers: Vec<Box<dyn Provider>> = vec![Box::new(Fake)];
        execute(&c, &providers, &[x, y], false, &Control::default(), &h, &|_| {});
        assert!(t.overlaps.lock().unwrap().is_empty());
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn dependency_graph() {
        let reg = crate::providers::registry();
        let mk = |p: &str, n: &str| {
            let mut s = step(n, false);
            s.update.provider = p.into();
            s
        };
        let mut glib = mk("homebrew", "glib");
        glib.update.dependencies = vec!["pcre2".into()];
        let mut npm = mk("npm", "npm");
        npm.update.is_self_update = true;
        let steps = vec![mk("homebrew", "pcre2"), glib, mk("homebrew", "gh"), npm, mk("npm", "typescript"), mk("mas", "Xcode")];
        let d = dependencies(&reg, &steps);
        assert_eq!(d[1], vec![0], "glib waits for pcre2");
        assert!(d[2].is_empty(), "gh waits for nobody");
        assert_eq!(d[3], vec![0, 1, 2], "npm runs after homebrew");
        assert_eq!(d[4], vec![0, 1, 2, 3], "packages wait for the manager's self-update");
        assert!(d[5].is_empty());
        let mut chrome = mk("homebrew", "google-chrome");
        chrome.update.source = "Homebrew cask".into();
        assert_eq!(dependencies(&reg, &[chrome, mk("homebrew", "node"), mk("npm", "typescript")])[2], [1], "npm waits for formulae, not for apps");
        assert_eq!(tool(Some(&vec!["sudo".into(), "softwareupdate".into()])), "softwareupdate");
        assert_eq!(tool(Some(&vec!["/Library/x/msupdate".into()])), "msupdate");
    }

    fn brew(name: &str) -> Step {
        let mut s = step(name, false);
        s.update.command = Some(vec!["brew".into(), "upgrade".into(), "--formula".into(), name.into()]);
        s
    }

    #[test]
    fn brew_upgrades_share_one_command_and_failures_retry_alone() {
        let providers: Vec<Box<dyn Provider>> = vec![Box::new(Fake)];
        let steps = vec![brew("a"), brew("b"), brew("c")];
        let (h, p) = hist();
        let m = std::sync::Arc::new(MockRunner::new(&[]).on("brew upgrade --formula a b c", 0, "Running preinstall\n==> Upgrading b\n==> Pouring b--2.0.tar.gz").on("fake-ver a", 0, "1.0").on("fake-ver a", 0, "2.0").on("fake-ver b", 0, "1.0").on("fake-ver b", 0, "2.0").on("fake-ver c", 0, "1.0").on("fake-ver c", 0, "2.0"));
        let mut c = ctx(MockRunner::new(&[]));
        c.runner = m.clone();
        let seen = Mutex::new(vec![]);
        let out = execute(&c, &providers, &steps, false, &Control::default(), &h, &|e| {
            seen.lock().unwrap().push(match e {
                Event::Phase(g, p) => format!("{p:?} {g:?}"),
                Event::Line(g, l) => format!("{g:?} {l}"),
                Event::Current(i) => format!("current {i}"),
                Event::Bytes(..) | Event::Terminal(..) => unreachable!(),
                Event::Finished(i, _, r) => format!("finished {i} {}", r.name),
            });
        });
        assert!(out.iter().all(|o| matches!(o, Outcome::Success(v) if v == "2.0")), "{out:?}");
        assert_eq!(m.calls.lock().unwrap().iter().filter(|k| k.starts_with("brew")).count(), 1, "one brew call for three formulae");
        let seen = seen.into_inner().unwrap();
        assert_eq!(seen[..3], ["Waiting [0]", "Waiting [1]", "Waiting [2]"]);
        assert_eq!(
            seen[3..],
            ["Installing [0, 1, 2]", "[0, 1, 2] Running preinstall", "current 1", "[0, 1, 2] ==> Pouring b--2.0.tar.gz", "Verifying [0, 1, 2]", "finished 0 a", "finished 1 b", "finished 2 c"],
            "a line of a shared command belongs to all its steps; the package is a hint of its own"
        );
        assert_eq!((label(&steps, &[1]), label(&steps, &[0, 1, 2])), ("b".into(), "fake ×3".into()));

        // Shared command fails: a got updated anyway, b and c are retried alone with their own result.
        let m = std::sync::Arc::new(
            MockRunner::new(&[])
                .on("brew upgrade --formula a b c", 1, "")
                .on("brew upgrade --formula b", 1, "")
                .on("brew upgrade --formula c", 0, "")
                .on("fake-ver a", 0, "1.0").on("fake-ver a", 0, "2.0")
                .on("fake-ver b", 0, "1.0")
                .on("fake-ver c", 0, "1.0").on("fake-ver c", 0, "1.0").on("fake-ver c", 0, "1.0").on("fake-ver c", 0, "2.0"),
        );
        c.runner = m.clone();
        let out = execute(&c, &providers, &steps, false, &Control::default(), &h, &|_| {});
        assert_eq!(out[0], Outcome::Success("2.0".into()));
        assert!(matches!(out[1], Outcome::Failed(_)), "{:?}", out[1]);
        assert_eq!(out[2], Outcome::Success("2.0".into()));
        let recs = h.load().0;
        assert_eq!(recs.len(), 6, "one record per step and run, retries included once");
        let shared: Vec<_> = recs.iter().rev().map(|r| (r.name.as_str(), r.shared, r.output_tail.len())).collect();
        assert_eq!(shared, [("a", 3, 3), ("b", 3, 3), ("c", 3, 3), ("a", 3, 0), ("b", 0, 0), ("c", 0, 0)], "retried alone = a record of its own");
        let _ = std::fs::remove_file(p);
    }

    /// Every command makes version 2.0 the installed one, and ends like this.
    struct Ends(RunResult, AtomicBool, Mutex<Vec<Duration>>);
    impl Runner for Ends {
        fn run(&self, argv: &[&str], o: &RunOpts) -> RunResult {
            if argv[0] == "fake-ver" {
                let new = self.1.load(Ordering::SeqCst) && argv[1] != "left";
                return RunResult { out: if new { "2.0" } else { "1.0" }.into(), ..Default::default() };
            }
            self.1.store(true, Ordering::SeqCst);
            self.2.lock().unwrap().push(o.timeout);
            self.0.clone()
        }
        fn which(&self, _: &str) -> Option<String> {
            None
        }
    }

    fn ends(r: RunResult, steps: &[Step]) -> (Vec<Outcome>, Duration) {
        let run = Arc::new(Ends(r, AtomicBool::new(false), Mutex::default()));
        let mut c = ctx(MockRunner::new(&[]));
        c.runner = run.clone();
        let (h, p) = hist();
        let out = execute(&c, &[Box::new(Fake) as Box<dyn Provider>], steps, false, &Control::default(), &h, &|_| {});
        let _ = std::fs::remove_file(p);
        let first = run.2.lock().unwrap()[0];
        (out, first)
    }

    #[test]
    fn a_shared_command_that_failed_without_a_culprit_is_not_a_success() {
        let ok = Outcome::Success("2.0".into());
        let doubtful = |o: &Outcome| matches!(o, Outcome::Unverified(s) if s.contains("now 2.0") && s.contains("Homebrew"));
        let (out, _) = ends(RunResult::fail(1, "Error: something"), &[brew("a"), brew("b")]);
        assert!(out.iter().all(doubtful), "{out:?}");
        // The one left behind explains the error: the others are fine.
        let (out, _) = ends(RunResult::fail(1, "Error: left: download failed"), &[brew("a"), brew("left")]);
        assert!(out[0] == ok && matches!(out[1], Outcome::Failed(_)), "{out:?}");
        for link in ["Error: Homebrew could not link a into /opt/homebrew.", "Error: The `brew link` step did not complete successfully"] {
            let (out, _) = ends(RunResult::fail(1, link), &[brew("a"), brew("left")]);
            assert!(doubtful(&out[0]) && matches!(out[1], Outcome::Failed(_)), "{out:?}");
        }
        assert_eq!(ends(RunResult::default(), &[brew("a"), brew("b")]).0, [ok.clone(), ok]);
    }

    #[test]
    fn out_of_time_but_installed_is_a_success_and_macos_gets_hours() {
        let late = || RunResult { status: 130, timed_out: true, ..Default::default() };
        let mut mac = step("macOS", false);
        mac.update.command = Some(vec!["sudo".into(), "softwareupdate".into(), "--install".into(), "x".into()]);
        let (out, limit) = ends(late(), &[mac]);
        assert_eq!((&out[0], limit), (&Outcome::Success("2.0".into()), Duration::from_secs(6 * 3600)));
        let (out, limit) = ends(late(), &[step("left", false)]);
        assert!(matches!(&out[0], Outcome::Failed(e) if e.contains("timed out")) && limit == Duration::from_secs(1800));
    }

    #[test]
    fn versions_that_differ_only_in_revision_letter_or_hash_are_installed() {
        for (current, latest) in [("8.0_1", "8.0.1"), ("3.6", "3.6a"), ("1.2.3,abc123", "1.2.3,99ff"), ("5.5,2257", "5.5.1,2273")] {
            let u = Update { current: current.into(), latest: latest.into(), ..Default::default() };
            assert!(!reached(&u, current) && reached(&u, latest), "{current} to {latest}");
        }
    }

    #[test]
    fn skip_never_stops_a_shared_command() {
        let providers: Vec<Box<dyn Provider>> = vec![Box::new(Fake)];
        // d waits for c, so it is still pending while the other three share a command.
        let mut steps = vec![brew("a"), brew("b"), brew("c"), step("d", false)];
        steps[3].update.command = Some(vec!["brew".into(), "other".into(), "d".into()]);
        let m = MockRunner::new(&[]).on("brew upgrade --formula a b c", 0, "go");
        let m = ["a", "b", "c", "d"].iter().fold(m, |m, n| m.on(&format!("fake-ver {n}"), 0, "1.0").on(&format!("fake-ver {n}"), 0, "2.0"));
        let m = Arc::new(m);
        let mut c = ctx(MockRunner::new(&[]));
        c.runner = m.clone();
        let (h, p) = hist();
        let (ctl, said) = (Control::default(), Mutex::new(vec![]));
        let out = execute(&c, &providers, &steps, false, &ctl, &h, &|e| {
            if let Event::Line(_, l) = e && l == "go" {
                said.lock().unwrap().extend([ctl.skip(1), ctl.skip(3)]);
            }
        });
        assert_eq!(said.into_inner().unwrap(), [Skip::TooLate, Skip::Skipped]);
        assert!(out[..3].iter().all(|o| matches!(o, Outcome::Success(_))), "{out:?}");
        assert_eq!(out[3], Outcome::Skipped("skipped by user".into()));
        assert_eq!(m.calls.lock().unwrap().iter().filter(|k| k.starts_with("brew")).count(), 1, "nothing stopped, nothing retried");
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn ctrl_c_and_skip_stop_a_real_command_as_promised() {
        // Real `sh` processes; versions come from the mock. A step prints "go" when it is running.
        struct Real(MockRunner, Mutex<Vec<bool>>);
        impl crate::shell::Runner for Real {
            fn run(&self, argv: &[&str], o: &RunOpts) -> RunResult {
                if argv[0] != "sh" {
                    return self.0.run(argv, o);
                }
                self.1.lock().unwrap().push(o.detach_tty);
                crate::shell::SystemRunner::new().run(argv, &RunOpts { detach_tty: true, timeout: o.timeout, on_line: o.on_line, cancel: o.cancel.clone(), stop: o.stop, ..Default::default() })
            }
            fn which(&self, _: &str) -> Option<String> {
                None
            }
        }
        let providers: Vec<Box<dyn Provider>> = vec![Box::new(Fake)];
        let run = |script: &str, ctl: &Control, on_go: &(dyn Fn() + Sync)| {
            let vers = MockRunner::new(&[]).on("fake-ver x", 0, "1.0");
            let real = Arc::new(Real(vers, Mutex::default()));
            let mut c = ctx(MockRunner::new(&[]));
            c.runner = real.clone();
            let mut s = step("x", false);
            s.update.command = Some(vec!["sh".into(), "-c".into(), script.into()]);
            let (h, p) = hist();
            let out = execute(&c, &providers, &[s], true, ctl, &h, &|e| {
                if let Event::Line(_, l) = e && l == "go" {
                    on_go();
                }
            });
            let recs = h.load().0;
            let _ = std::fs::remove_file(p);
            assert_eq!(recs.len(), 1, "always recorded");
            (out[0].clone(), recs[0].output_tail.join("|"), real.1.lock().unwrap().clone())
        };
        let ctl = Control::default();
        let (_, tail, detached) = run("echo go; sleep 0.4; echo end", &ctl, &|| ctl.abort());
        assert_eq!((tail.as_str(), detached), ("go|end", vec![true]), "a stop lets the running step end; it has no terminal Ctrl-C could reach it through");
        let ctl = Control::default();
        let (o, tail, _) = run("trap 'echo cleaned; exit 130' INT; echo go; while :; do sleep 0.05; done", &ctl, &|| assert_eq!(ctl.skip(0), Skip::Stopping));
        assert_eq!(o, Outcome::Skipped("stopped by user".into()));
        assert!(tail.starts_with("go|Stopping") && tail.ends_with("cleaned"), "{tail}");
        let (_, _, detached) = run("echo 'sudo: a terminal is required to read the password' >&2; exit 1", &Control::default(), &|| {});
        assert_eq!(detached, [true, false], "an unexpected password: once more, with the terminal");
    }

    #[test]
    fn brew_batch_waits_for_every_download_and_includes_dependencies() {
        let mut steps = vec![brew("lz4"), brew("fzf"), brew("mysql")];
        steps[2].update.dependencies = vec!["lz4".into()];
        for s in &mut steps {
            s.update.prefetch = Some(vec!["fake-fetch".into(), s.update.name.clone()]);
        }
        // Two fetchers for three downloads: the last one ends well after the first two.
        let t = timed(&steps, 2);
        let order = t.order.lock().unwrap();
        assert_eq!(order[3], "brew upgrade --formula lz4 fzf mysql", "{order:?}");
        assert!(!overlap(&t, "fake-fetch", "brew upgrade"));
    }

    #[test]
    fn hints_which_package_brew_is_working_on() {
        // Shortened from a real Homebrew 7 run.
        let out = "==> Fetching downloads for: lz4, mysql@8.4 and node
==> Would upgrade 3 requested outdated packages
lz4       1.11.1     -> 1.12.0     (364.2KB)
mysql@8.4 8.4.13.1_1 -> 8.4.13.1_2 (83.3MB)
==> Not upgrading pipx: installed runtime dependencies satisfy bottle metadata
✔︎ Bottle Manifest protobuf (37.1)
==> Upgrading lz4
  1.11.1 -> 1.12.0
==> Pouring lz4--1.12.0.arm64_golden_gate.bottle.tar.gz
🍺  /opt/homebrew/Cellar/lz4/1.12.0: 28 files, 945.7KB
==> Upgrading mysql@8.4
==> Upgrading mysql@8.4 dependency: protobuf (37.0 -> 37.1)
==> Pouring protobuf--37.1.arm64_golden_gate.bottle.tar.gz
==> Installing mysql@8.4
==> Pouring mysql@8.4--8.4.13.1_2.arm64_golden_gate.bottle.tar.gz
==> Installing dependencies for node: libnghttp2 and simdjson
Error: node: no bottle available
try again
==> Cleanup
Removing: /opt/homebrew/Cellar/lz4/1.11.1... (28 files, 835.7KB)
==> Caveats
==> mysql@8.4
To connect run:
==> Upgraded 3 requested outdated packages
lz4 1.11.1 -> 1.12.0";
        let names = ["lz4", "mysql@8.4", "node", "protobuf", "simdjson"];
        let (mut cur, mut quiet) = (0, false);
        let mut seen = vec![];
        for l in out.lines() {
            cur = subject(l, &names).unwrap_or(cur);
            if !noise(l, &mut quiet, true) {
                seen.push((names[cur], l.split("--").next().unwrap().split(": ").next().unwrap()));
            }
        }
        assert_eq!(
            seen,
            vec![
                ("lz4", "==> Pouring lz4"),
                ("lz4", "🍺  /opt/homebrew/Cellar/lz4/1.12.0"),
                ("protobuf", "==> Pouring protobuf"),
                ("mysql@8.4", "==> Pouring mysql@8.4"),
                ("node", "Error"),
                ("node", "try again"),
            ]
        );
        assert_eq!(subject("==> Upgrading font-geist-mono", &["font-geist", "font-geist-mono"]), Some(1));
        assert_eq!(subject("==> Upgrading github-stuff", &["gh"]), None);
    }

    #[test]
    fn app_install_output_stays_visible_after_the_brew_heading() {
        let mut quiet = false;
        assert!(noise("==> Fetching stats from homebrew/cask", &mut quiet, false));
        assert!(!noise("Verified: 3.1.6, notarized", &mut quiet, false));
        let g: Group = [3].into();
        assert!(matches!(marker("::phase downloading", &g), Some(Event::Phase(_, Phase::Downloading))));
        assert!(matches!(marker("::bytes 5 10", &g), Some(Event::Bytes(3, 5, Some(10)))));
        assert!(matches!(marker("::bytes 5", &g), Some(Event::Bytes(3, 5, None))));
        assert!(marker("Downloading https://x", &g).is_none() && marker("::bytes x", &g).is_none());
    }

    #[test]
    fn a_shared_command_has_a_time_limit_and_never_asks() {
        struct Spy(Mutex<Vec<(u64, bool)>>);
        impl crate::shell::Runner for Spy {
            fn run(&self, argv: &[&str], o: &RunOpts) -> RunResult {
                if argv[0] == "brew" {
                    self.0.lock().unwrap().push((o.timeout.as_secs(), o.env.contains(&("HOMEBREW_NO_ASK", "1"))));
                    return RunResult { cancelled: true, ..Default::default() };
                }
                RunResult { out: "1.0".into(), ..Default::default() }
            }
            fn which(&self, _: &str) -> Option<String> {
                None
            }
        }
        let limit = |n: usize, one: u64| {
            let spy = Arc::new(Spy(Mutex::default()));
            let mut c = ctx(MockRunner::new(&[]));
            c.runner = spy.clone();
            c.config.command_timeout = one;
            let steps: Vec<Step> = (0..n).map(|i| brew(&format!("p{i}"))).collect();
            let (h, p) = hist();
            execute(&c, &[Box::new(Fake)], &steps, false, &Control::default(), &h, &|_| {});
            let _ = std::fs::remove_file(p);
            let (secs, no_ask) = spy.0.lock().unwrap()[0];
            assert!(no_ask);
            secs
        };
        assert_eq!((limit(2, 1800), limit(15, 1800), limit(15, 9000)), (3600, 7200, 9000));
    }

    #[test]
    fn job_limit_respects_settings() {
        let mut c = config::Config::default();
        let auto = job_limit(&c, 0);
        assert!((2..=MAX_AUTO_JOBS).contains(&auto));
        c.jobs = 3;
        assert_eq!(job_limit(&c, 0), 3);
        c.parallel = false;
        assert_eq!(job_limit(&c, 0), 1);
    }

    #[test]
    fn explains_failures() {
        let r = RunResult { status: 1, err: "sudo: a terminal is required to read the password".into(), ..Default::default() };
        assert!(explain(&r).starts_with("needs administrator password"));
        let r = RunResult { status: 6, err: "curl: (6) Could not resolve host: x.org".into(), ..Default::default() };
        assert_eq!(explain(&r), "no network connection: exit 6: curl: (6) Could not resolve host: x.org");
        let r = RunResult { status: 1, out: "wrong signature\n::phase verifying\n::bytes 5 10\n".into(), ..Default::default() };
        assert_eq!(explain(&r), "exit 1: wrong signature", "progress lines are not for the user");
    }
}

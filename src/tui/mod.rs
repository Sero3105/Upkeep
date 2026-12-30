//! Interactive TUI. State + input handling here, drawing in `view`.
//! Scans, health checks and updates run on background threads and report through a channel,
//! so the interface never blocks.

mod view;

use crate::config::{self, Config};
use crate::engine::{self, Ask};
use crate::executor::{self, Control, Event as ExecEvent, Outcome, Skip};
use crate::health::{self, Report};
use crate::history::{History, Record};
use crate::model::*;
use crate::planner::{self, Plan, Step};
use crate::providers::{self, Provider};
use crate::shell::Ctx;
use crate::ui::{self, Fact, Progress, Section, fact};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::crossterm::{execute, terminal};
use std::collections::HashSet;
use std::io::IsTerminal;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tab {
    Updates,
    History,
    Health,
    Settings,
}

impl Tab {
    pub const ALL: [Tab; 4] = [Tab::Updates, Tab::History, Tab::Health, Tab::Settings];
    pub fn title(self) -> &'static str {
        match self {
            Tab::Updates => "Updates",
            Tab::History => "History",
            Tab::Health => "Health",
            Tab::Settings => "Settings",
        }
    }
}

pub enum Modal {
    Stop,
    Quit,
    Undo(Box<Record>),
    /// High-risk updates that nobody marked: others need them.
    HighRisk(Vec<String>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum InputTarget {
    Updates,
    History,
}

/// Selected item of a list, and the first line on screen (kept by the drawing).
#[derive(Default)]
pub struct Cursor {
    pub at: usize,
    pub top: usize,
}

impl Cursor {
    /// A movement key among `n` items; false: not one.
    fn nav(&mut self, k: KeyCode, n: usize) -> bool {
        let last = n.saturating_sub(1);
        self.at = match k {
            KeyCode::Up | KeyCode::Char('k') => self.at.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') => (self.at + 1).min(last),
            KeyCode::PageUp => self.at.saturating_sub(10),
            KeyCode::PageDown => (self.at + 10).min(last),
            KeyCode::Home | KeyCode::Char('g') => 0,
            KeyCode::End | KeyCode::Char('G') => last,
            _ => return false,
        };
        true
    }
}

/// A run on screen: live, then its result.
pub struct Exec {
    pub run: Progress,
    pub control: Arc<Control>,
    pub cur: Cursor,
    /// The cursor stays on a running step until the user moves it.
    follow: bool,
    /// Output lines hidden below the window; 0 = follow the end.
    pub scroll: usize,
}

impl Exec {
    fn new(run: Progress) -> Exec {
        Exec { run, control: Arc::default(), cur: Cursor::default(), follow: true, scroll: 0 }
    }

    /// Steps in the order shown: as planned while running, then what went wrong first.
    pub fn order(&self) -> Vec<usize> {
        let mut v: Vec<usize> = (0..self.run.steps.len()).collect();
        if self.run.is_done() {
            v.sort_by_key(|&i| self.run.tasks[i].outcome.as_ref().and_then(|o| ui::ENDINGS.iter().position(|k| *k == o.key())));
        }
        v
    }

    pub fn selected(&self) -> usize {
        self.order().get(self.cur.at).copied().unwrap_or(0)
    }

    fn follow(&mut self) {
        if self.follow && !self.run.active(self.selected())
            && let Some(i) = (0..self.run.steps.len()).find(|&i| self.run.active(i)) {
                (self.cur.at, self.scroll) = (i, 0);
            }
    }

    /// What is running now, for the question "wait for what?".
    pub fn running(&self) -> String {
        let v: Vec<String> = self.run.commands().iter().map(|g| self.run.command(g).0).collect();
        if v.is_empty() { "nothing".into() } else { ui::names(&v, 3) }
    }
}

/// A page of text over the current screen.
#[derive(Default)]
pub struct Reader {
    pub title: String,
    pub body: Vec<Fact>,
    /// Program output, below the body.
    pub output: Vec<String>,
    /// What `u` undoes.
    pub record: Option<Record>,
    pub top: usize,
}

/// One row of Settings.
pub struct Setting {
    pub section: &'static str,
    pub label: String,
    /// None: an ignored update, space offers it again.
    pub on: Option<bool>,
    pub about: Vec<Fact>,
}

enum Msg {
    /// A source answered: the list so far.
    Source(String, Box<Snapshot>),
    ScanDone(Box<Snapshot>),
    Health(Box<Report>),
    Exec(ExecEvent),
    ExecDone(Vec<Outcome>),
    Rollback(Result<Box<Record>, String>),
}

pub struct App {
    pub ctx: Ctx,
    pub reg: Arc<Vec<Box<dyn Provider>>>,
    pub tab: Tab,
    pub snap: Snapshot,
    /// During a scan: the list from before it, for the sources still to answer.
    before: Option<Snapshot>,
    /// Sources still to answer: (id, name).
    pub waiting: Vec<(String, String)>,
    pub health: Option<Report>,
    pub health_busy: bool,
    // Updates
    pub sel: HashSet<String>,
    /// Updates already shown: a new one is marked for the user if it is routine, only once.
    known: HashSet<String>,
    /// Marked by Upkeep and not touched by the user since.
    auto: HashSet<String>,
    pub ucur: Cursor,
    pub usearch: String,
    ignored: Option<Update>,
    pub plan: Option<Plan>,
    pub pcur: Cursor,
    pub exec: Option<Exec>,
    // History
    pub hist: Vec<Record>,
    pub rcur: Cursor,
    pub rsearch: String,
    pub rfailed: bool,
    pub undoing: Option<String>,
    // Health, Settings
    pub hcur: Cursor,
    pub scur: Cursor,
    // Overlays
    pub reader: Option<Reader>,
    pub input: Option<InputTarget>,
    pub modal: Option<Modal>,
    pub status: Option<(String, Instant)>,
    pub tick: usize,
    /// Terminal content was lost (TUI suspended): repaint everything.
    redraw: bool,
    tx: mpsc::Sender<Msg>,
    rx: mpsc::Receiver<Msg>,
    pub quit: bool,
}

pub fn run(cfg: Config) -> i32 {
    if !std::io::stdout().is_terminal() {
        eprintln!("upkeep: the app needs a terminal. Use `upkeep check` / `upkeep --help` for scripts.");
        return 2;
    }
    let mut app = App::new(cfg);
    app.start_scan(Ask::default());
    let mut term = ratatui::init();
    let mut result = 0;
    let mut progress = false;
    while !app.may_exit() {
        if std::mem::take(&mut app.redraw) {
            let _ = term.clear();
        }
        let _ = execute!(std::io::stdout(), terminal::BeginSynchronizedUpdate);
        let drawn = term.draw(|f| view::draw(f, &mut app)).map(|_| ());
        let _ = execute!(std::io::stdout(), terminal::EndSynchronizedUpdate);
        if let Err(e) = drawn {
            result = 1;
            config::log(&format!("draw error: {e}"));
            break;
        }
        app.drain();
        match app.exec.as_ref().map(|x| &x.run) {
            Some(r) if !r.is_done() => {
                if !progress || app.tick.is_multiple_of(8) {
                    ui::show_progress(r);
                }
                progress = true;
            }
            r if progress => {
                ui::clear_progress();
                r.into_iter().for_each(ui::notify_end);
                progress = false;
            }
            _ => {}
        }
        if event::poll(Duration::from_millis(100)).unwrap_or(false) {
            match event::read() {
                Ok(Event::Key(k)) if k.kind == KeyEventKind::Press => app.key(k),
                Ok(_) => {}
                Err(_) => break,
            }
        }
        app.tick = app.tick.wrapping_add(1);
    }
    ratatui::restore();
    if progress {
        ui::clear_progress();
    }
    // The screen failed during an install: the running steps still have to end and be recorded.
    app.request_quit();
    if !app.may_exit() {
        eprintln!("Waiting for the running steps to finish…");
    }
    while !app.may_exit() {
        app.drain();
        std::thread::sleep(Duration::from_millis(100));
    }
    result
}

impl App {
    fn new(cfg: Config) -> Self {
        let (tx, rx) = mpsc::channel();
        let hist = History::open().load().0;
        let snap = engine::load_cached().unwrap_or_default();
        let mut app = App {
            ctx: Ctx::system(cfg),
            reg: Arc::new(providers::registry()),
            tab: Tab::Updates,
            snap,
            before: None,
            waiting: vec![],
            health: None,
            health_busy: false,
            sel: HashSet::new(),
            known: HashSet::new(),
            auto: HashSet::new(),
            ucur: Cursor::default(),
            usearch: String::new(),
            ignored: None,
            plan: None,
            pcur: Cursor::default(),
            exec: None,
            hist,
            rcur: Cursor::default(),
            rsearch: String::new(),
            rfailed: false,
            undoing: None,
            hcur: Cursor::default(),
            scur: Cursor::default(),
            reader: None,
            input: None,
            modal: None,
            status: None,
            tick: 0,
            redraw: false,
            tx,
            rx,
            quit: false,
        };
        app.mark_new();
        app
    }

    pub fn flash(&mut self, s: impl Into<String>) {
        self.status = Some((s.into(), Instant::now()));
    }

    pub fn installing(&self) -> bool {
        self.exec.as_ref().is_some_and(|x| !x.run.is_done())
    }

    pub fn scanning(&self) -> bool {
        self.before.is_some()
    }

    fn busy(&self) -> bool {
        self.installing() || self.undoing.is_some()
    }

    /// Quit was asked and nothing is being installed or undone any more.
    fn may_exit(&self) -> bool {
        self.quit && !self.busy()
    }

    /// Running steps finish, are verified and recorded, then the app closes.
    fn request_quit(&mut self) {
        self.quit = true;
        if let Some(x) = self.exec.as_ref().filter(|x| !x.run.is_done()) {
            x.control.abort();
            self.tab = Tab::Updates;
        }
    }

    fn start_scan(&mut self, ask: Ask) {
        if self.scanning() || self.busy() {
            return;
        }
        self.before = Some(self.snap.clone());
        self.waiting = self.reg.iter().filter(|p| self.ctx.config.enabled(p.id())).map(|p| (p.id().to_string(), p.name().to_string())).collect();
        let (ctx, reg, tx) = (self.ctx.clone(), self.reg.clone(), self.tx.clone());
        std::thread::spawn(move || {
            let snap = engine::scan_live(&ctx, &reg, ask, &|st, so_far| {
                let _ = tx.send(Msg::Source(st.id.clone(), Box::new(so_far)));
            });
            engine::save(&snap);
            let _ = tx.send(Msg::ScanDone(Box::new(snap)));
        });
    }

    fn start_health(&mut self) {
        self.health_busy = true;
        let (ctx, snap, tx) = (self.ctx.clone(), self.snap.clone(), self.tx.clone());
        std::thread::spawn(move || {
            let _ = tx.send(Msg::Health(Box::new(health::check(&ctx, &snap))));
        });
    }

    fn drain(&mut self) {
        while let Ok(m) = self.rx.try_recv() {
            self.receive(m);
        }
    }

    fn receive(&mut self, m: Msg) {
        match m {
            Msg::Source(id, s) => {
                self.waiting.retain(|(w, _)| *w != id);
                let s = match &self.before {
                    Some(old) => overlay(*s, old, &self.ctx.config),
                    None => *s,
                };
                self.keep_place(|a| a.snap = s);
                self.mark_new();
            }
            Msg::ScanDone(s) => {
                self.keep_place(|a| {
                    a.snap = *s;
                    // Ignored while the check was running.
                    engine::hide_ignored(&mut a.snap, &a.ctx.config);
                });
                self.before = None;
                self.waiting.clear();
                let ids: HashSet<String> = self.snap.updates.iter().map(Update::id).collect();
                self.sel.retain(|id| ids.contains(id));
                self.known.retain(|id| ids.contains(id));
                self.auto.retain(|id| ids.contains(id));
                self.mark_new();
                self.start_health();
            }
            Msg::Health(r) => {
                self.health = Some(*r);
                self.health_busy = false;
                self.hcur.at = self.hcur.at.min(self.visible_issues().len().saturating_sub(1));
            }
            Msg::Exec(e) => {
                if let Some(x) = self.exec.as_mut() {
                    x.run.apply(e);
                    x.follow();
                }
            }
            Msg::ExecDone(out) => {
                if let Some(x) = self.exec.as_mut() {
                    x.run.finish(out);
                }
                self.after_run();
            }
            Msg::Rollback(r) => {
                self.undoing = None;
                self.hist = History::open().load().0;
                if r.as_ref().is_ok_and(|rec| rec.outcome != "failed") {
                    self.start_scan(Ask::default()); // The undone update belongs in the list again.
                }
                match r {
                    Ok(rec) if rec.outcome == "success" => self.flash(format!("{} is back to {}.", rec.name, rec.to)),
                    Ok(rec) => self.flash(format!("Undo of {} {}: {}", rec.name, ui::word(&rec.outcome), rec.detail.unwrap_or_default())),
                    Err(e) => self.flash(format!("Undo failed: {e}")),
                }
            }
        }
    }

    /// The result opens on the first thing that went wrong; the list stops offering what is installed.
    fn after_run(&mut self) {
        let Some(x) = self.exec.as_mut() else { return };
        (x.cur, x.scroll) = (Cursor::default(), 0);
        let done = x.run.updates(Outcome::done);
        self.keep_place(|a| engine::drop_done(&mut a.snap, &done.iter().collect::<Vec<_>>()));
        self.sel.retain(|id| !done.iter().any(|u| u.id() == *id));
        self.hist = History::open().load().0;
        self.rcur = Cursor::default();
        // The question was about steps that are over now.
        self.modal = None;
    }

    // ---------- derived views ----------

    /// In the order shown: by section, then as scanned.
    pub fn visible_updates(&self) -> Vec<&Update> {
        let q = self.usearch.to_lowercase();
        ui::by_section(self.snap.updates.iter().filter(|u| u.name.to_lowercase().contains(&q) || ui::source(u).to_lowercase().contains(&q)))
    }

    /// Findings to act on, or to know.
    pub fn visible_issues(&self) -> Vec<&HealthIssue> {
        self.health.iter().flat_map(|h| &h.issues).filter(|i| i.severity != Severity::Healthy).collect()
    }

    pub fn visible_history(&self) -> Vec<&Record> {
        let f = crate::history::Filter { category: None, search: self.rsearch.clone(), failed_only: self.rfailed };
        crate::history::filter(&self.hist, &f)
    }

    pub fn settings(&self) -> Vec<Setting> {
        let c = &self.ctx.config;
        let how = |label: &str, on: bool, yes: &str, no: &str| Setting { section: "How Upkeep works", label: label.into(), on: Some(on), about: vec![fact("On", yes), fact("Off", no)] };
        let limit = if c.jobs > 0 { format!("{} (`jobs` in config.json)", c.jobs) } else { "2 to 8, depending on how busy this Mac is".into() };
        let mut v = vec![
            how("Install several updates at once", c.parallel, &format!("updates that don't depend on each other run together, up to {limit}."), "one update at a time."),
            how(
                "Refresh Homebrew's list before checking",
                c.refresh_indexes,
                "runs `brew update` first, unless it ran a moment ago, so new versions are found.",
                "compares with the list Homebrew already has, which can be old.",
            ),
            how("Ask app makers for new versions", c.check_appcasts, "reads the update feeds of your apps and the Homebrew catalog.", "apps that update themselves are not checked."),
            how("Keep Upkeep itself up to date", c.auto_self_update, "when Upkeep starts, it rebuilds itself if its source code changed.", "you update it with `upkeep self-update`."),
            how(
                "Open updated apps without the macOS warning",
                c.strip_quarantine,
                "Upkeep removes the quarantine mark from apps Homebrew updated, so macOS skips its Gatekeeper check when you open them.",
                "recommended. macOS checks an updated app, and may ask, the first time you open it.",
            ),
        ];
        for p in self.reg.iter() {
            let missing = self.snap.providers.iter().any(|s| s.id == p.id() && s.enabled && !s.available);
            let on = match p.id() {
                _ if missing => "its tool is not installed on this Mac, so there is nothing to check.",
                "msupdate" => "asked only when you press m in Updates. If automatic updates are on in that app, asking can make it download and install them.",
                _ => "looks for updates here.",
            };
            v.push(Setting { section: "Where Upkeep looks", label: p.name().into(), on: Some(c.enabled(p.id())), about: vec![fact("On", on), fact("Off", "this source is left alone.")] });
        }
        for e in &c.excluded {
            let label = e.split_once(':').map_or(e.clone(), |(p, n)| format!("{n} ({p})"));
            v.push(Setting { section: "Ignored updates", label, on: None, about: vec![fact("", "Upkeep doesn't offer this update. Press space to be offered it again.")] });
        }
        v
    }

    fn current_update(&self) -> Option<Update> {
        self.visible_updates().get(self.ucur.at).map(|u| (*u).clone())
    }

    /// Change the list and leave the cursor on the same update, wherever it moved.
    fn keep_place(&mut self, change: impl FnOnce(&mut App)) {
        let id = self.current_update().map(|u| u.id());
        change(self);
        let v = self.visible_updates();
        let at = v.iter().position(|u| Some(u.id()) == id);
        self.ucur.at = at.unwrap_or(self.ucur.at.min(v.len().saturating_sub(1)));
    }

    /// Routine updates start marked, the first time they show up. A newer version may no longer be
    /// routine: then only the user may mark it.
    fn mark_new(&mut self) {
        for u in &self.snap.updates {
            let (id, routine) = (u.id(), Section::of(u) == Section::Routine);
            if self.known.insert(id.clone()) && routine {
                self.sel.insert(id.clone());
                self.auto.insert(id);
            } else if !routine && self.auto.remove(&id) {
                self.sel.remove(&id);
            }
        }
    }

    pub fn marked(&self) -> usize {
        self.snap.updates.iter().filter(|u| self.sel.contains(&u.id())).count()
    }

    // ---------- input ----------

    fn key(&mut self, k: KeyEvent) {
        let ctrl_c = k.modifiers.contains(KeyModifiers::CONTROL) && k.code == KeyCode::Char('c');
        if self.modal.is_some() {
            return self.modal_key(k, ctrl_c);
        }
        if ctrl_c {
            return self.ask_quit();
        }
        if let Some(t) = self.input {
            return self.keep_place(|a| {
                let buf = if t == InputTarget::Updates { &mut a.usearch } else { &mut a.rsearch };
                match k.code {
                    KeyCode::Enter | KeyCode::Down => a.input = None,
                    KeyCode::Esc => {
                        buf.clear();
                        a.input = None;
                    }
                    KeyCode::Backspace => {
                        buf.pop();
                    }
                    KeyCode::Char(c) => buf.push(c),
                    _ => {}
                }
                a.rcur = Cursor::default();
            });
        }
        if let Some(r) = &mut self.reader {
            match k.code {
                KeyCode::Char('u' | 'R') if r.record.is_some() => self.ask_undo(),
                _ => {
                    // The drawing keeps `top` inside the text.
                    let mut c = Cursor { at: r.top, top: 0 };
                    if c.nav(k.code, usize::MAX) { r.top = c.at } else { self.reader = None }
                }
            }
            return;
        }
        let at = Tab::ALL.iter().position(|t| *t == self.tab).unwrap_or(0);
        match k.code {
            KeyCode::Char('q') => self.ask_quit(),
            KeyCode::Char('?') => self.reader = Some(view::help(self)),
            KeyCode::Char(c @ '1'..='4') => self.tab = Tab::ALL[c as usize - '1' as usize],
            KeyCode::Tab => self.tab = Tab::ALL[(at + 1) % 4],
            KeyCode::BackTab => self.tab = Tab::ALL[(at + 3) % 4],
            KeyCode::Char('r') if self.tab != Tab::Updates || (self.plan.is_none() && self.exec.is_none()) => {
                self.check_again(Ask { fresh: true, on_request: false });
            }
            _ => match self.tab {
                Tab::Updates if self.exec.is_some() => self.exec_key(k),
                Tab::Updates if self.plan.is_some() => self.review_key(k),
                Tab::Updates => self.updates_key(k),
                Tab::Health => self.health_key(k),
                Tab::History => self.history_key(k),
                Tab::Settings => self.settings_key(k),
            },
        }
    }

    fn check_again(&mut self, ask: Ask) {
        if self.busy() {
            self.flash("Something is being installed. Try again when it is finished.");
        } else if self.scanning() {
            self.flash("Already checking.");
        } else {
            self.start_scan(ask);
        }
    }

    /// A letter that does nothing here must still answer, or it looks like the app is stuck.
    fn unknown_key(&mut self, k: KeyEvent) {
        if let KeyCode::Char(c) = k.code {
            self.flash(format!("\"{c}\" does nothing here. Press ? for help."));
        }
    }

    fn ask_quit(&mut self) {
        if self.busy() && !self.quit {
            self.modal = Some(Modal::Quit);
        } else {
            self.quit = true;
        }
    }

    fn modal_key(&mut self, k: KeyEvent, ctrl_c: bool) {
        let yes = matches!(k.code, KeyCode::Char('y' | 'Y'));
        let no = ctrl_c || matches!(k.code, KeyCode::Esc | KeyCode::Char('n' | 'N' | 'q'));
        if !yes && !no {
            return self.flash("Press y or n.");
        }
        let m = self.modal.take().unwrap();
        if no {
            return;
        }
        match m {
            Modal::Stop => {
                if let Some(x) = &self.exec {
                    x.control.abort();
                }
            }
            Modal::Undo(rec) => self.start_rollback(*rec),
            Modal::Quit => self.request_quit(),
            Modal::HighRisk(_) => self.start_exec(),
        }
    }

    fn save_config(&mut self) -> bool {
        let r = self.ctx.config.save();
        if let Err(e) = &r {
            self.flash(format!("Could not save settings: {e}"));
        }
        r.is_ok()
    }

    fn updates_key(&mut self, k: KeyEvent) {
        let n = self.visible_updates().len();
        if self.ucur.nav(k.code, n) {
            return;
        }
        match k.code {
            KeyCode::Char(' ') => {
                let Some(u) = self.current_update() else { return };
                if u.support != Support::Supported {
                    self.flash(format!("Upkeep can't install {}. Press enter to read how to do it.", u.name));
                } else if self.auto.remove(&u.id()) {
                    self.sel.remove(&u.id());
                } else if !self.sel.remove(&u.id()) {
                    self.sel.insert(u.id());
                }
                self.ucur.nav(KeyCode::Down, n);
            }
            KeyCode::Char('a') => {
                let ids: Vec<String> = self.visible_updates().iter().filter(|u| Section::of(u) < Section::MayBreak).map(|u| u.id()).collect();
                if ids.iter().all(|i| self.sel.contains(i)) {
                    let all: Vec<String> = self.visible_updates().iter().map(|u| u.id()).collect();
                    self.sel.retain(|i| !all.contains(i));
                    self.flash("Nothing is marked now.");
                } else {
                    self.flash(format!("Marked {}. What may break your projects is only marked by hand.", ids.len()));
                    self.sel.extend(ids);
                }
            }
            KeyCode::Char('/') => self.input = Some(InputTarget::Updates),
            KeyCode::Char('x') => {
                let Some(u) = self.current_update() else { return };
                self.ctx.config.excluded.push(u.id());
                self.keep_place(|a| {
                    a.snap.updates.retain(|o| o.id() != u.id());
                    a.snap.excluded += 1;
                });
                self.sel.remove(&u.id());
                if self.save_config() {
                    self.flash(format!("{} is ignored from now on. Press u to bring it back.", u.name));
                }
                self.ignored = Some(u);
            }
            KeyCode::Char('u') if self.ignored.is_some() => {
                let u = self.ignored.take().unwrap();
                self.ctx.config.excluded.retain(|e| *e != u.id());
                if self.save_config() {
                    self.flash(format!("{} is offered again.", u.name));
                }
                self.keep_place(|a| {
                    a.snap.excluded = a.snap.excluded.saturating_sub(1);
                    // A check that ended in the meantime may have listed it already.
                    if !a.snap.updates.iter().any(|o| o.id() == u.id()) {
                        a.snap.updates.push(u);
                        engine::sort(&mut a.snap);
                    }
                });
            }
            KeyCode::Char('m') => {
                if self.reg.iter().any(|p| p.on_request() && self.ctx.config.enabled(p.id()) && p.available(&self.ctx)) {
                    self.check_again(Ask { fresh: false, on_request: true });
                } else {
                    self.flash("Microsoft AutoUpdate is not installed, or it is turned off in Settings.");
                }
            }
            KeyCode::Enter => self.review(),
            KeyCode::Esc => self.keep_place(|a| a.usearch.clear()),
            _ => self.unknown_key(k),
        }
    }

    /// From the list to the review: what is marked, or the current row if nothing is.
    fn review(&mut self) {
        let mut chosen: Vec<Update> = self.snap.updates.iter().filter(|u| self.sel.contains(&u.id())).cloned().collect();
        if chosen.is_empty() {
            let Some(u) = self.current_update() else { return self.flash("There is nothing to review.") };
            if u.support != Support::Supported {
                self.reader = Some(Reader { title: format!("{} {} → {}", u.name, u.current, u.latest), body: ui::about(&u), ..Default::default() });
                return;
            }
            self.flash(format!("Nothing was marked, so this is only {}.", u.name));
            chosen.push(u);
        }
        self.make_plan(&chosen);
    }

    fn make_plan(&mut self, chosen: &[Update]) {
        self.plan = Some(planner::build(chosen, &self.snap.updates, &self.reg));
        self.exec = None;
        self.pcur = Cursor::default();
    }

    fn review_key(&mut self, k: KeyEvent) {
        let Some(plan) = &self.plan else { return };
        if self.pcur.nav(k.code, plan.steps.len()) {
            return;
        }
        match k.code {
            KeyCode::Char('i') => {
                let unasked = ui::unasked(plan);
                if unasked.is_empty() { self.start_exec() } else { self.modal = Some(Modal::HighRisk(unasked)) }
            }
            KeyCode::Enter => self.flash("Press i to install, or esc to go back."),
            KeyCode::Esc => self.plan = None,
            _ => self.unknown_key(k),
        }
    }

    fn exec_key(&mut self, k: KeyEvent) {
        let Some(x) = self.exec.as_mut() else { return };
        match k.code {
            // The drawing keeps `scroll` inside the output.
            KeyCode::PageUp => return x.scroll = x.scroll.saturating_add(5),
            KeyCode::PageDown => return x.scroll = x.scroll.saturating_sub(5),
            _ => {}
        }
        if x.cur.nav(k.code, x.run.steps.len()) {
            (x.follow, x.scroll) = (false, 0);
            return;
        }
        let done = x.run.is_done();
        match k.code {
            KeyCode::Char('s') if !done => {
                let i = x.selected();
                let name = x.run.steps[i].update.name.clone();
                if x.run.tasks[i].outcome.is_some() {
                    return self.flash(format!("{name} has already finished."));
                }
                let did = match x.control.skip(i) {
                    Skip::Skipped => "will be skipped.",
                    Skip::Stopping => "is being stopped. It gets up to a minute to end cleanly.",
                    Skip::TooLate => "can't be skipped any more: it shares a command with other updates.",
                };
                self.flash(format!("{name} {did}"));
            }
            KeyCode::Esc | KeyCode::Char('x') if !done => {
                if x.control.aborted() {
                    self.flash("Already stopping.");
                } else {
                    self.modal = Some(Modal::Stop);
                }
            }
            KeyCode::Char('t') if done && !x.run.failed().is_empty() => {
                let again = x.run.failed();
                self.make_plan(&again);
            }
            KeyCode::Enter | KeyCode::Esc if done => {
                self.exec = None;
                self.plan = None;
                self.start_scan(Ask::default());
            }
            _ => self.unknown_key(k),
        }
    }

    fn start_exec(&mut self) {
        // The scan would end with a picture from before the install (and both use Homebrew).
        if self.scanning() {
            return self.flash("Still checking for updates. Press i again when the check is done.");
        }
        if self.busy() {
            return self.flash("Wait for the undo to finish.");
        }
        let Some(plan) = &self.plan else { return };
        // The review shows every step, high risk included: marked by hand, or asked about.
        let steps = plan.steps.clone();
        if steps.is_empty() {
            return self.flash("There is nothing Upkeep can install here. Press esc to go back.");
        }
        let run = match executor::begin(&steps) {
            Ok(r) => r,
            Err(e) => return self.flash(e),
        };
        if steps.iter().any(|s| s.update.requires_admin) {
            return self.run_suspended(steps, run);
        }
        let x = Exec::new(Progress::new(&steps));
        let control = x.control.clone();
        self.exec = Some(x);
        let (ctx, reg, tx) = (self.ctx.clone(), self.reg.clone(), self.tx.clone());
        std::thread::spawn(move || {
            let ev = |e: ExecEvent| {
                let _ = tx.send(Msg::Exec(e));
            };
            let out = executor::execute(&ctx, &reg, &steps, false, &control, &History::open(), &ev);
            drop(run); // before ExecDone: the app may close right after it
            let _ = tx.send(Msg::ExecDone(out));
        });
    }

    /// sudo needs the real terminal: leave the TUI, run the plan with normal password prompts, come back.
    fn run_suspended(&mut self, steps: Vec<Step>, run: executor::Run) {
        ratatui::restore();
        println!();
        let out = crate::cli::run_in_terminal(&self.ctx, &self.reg, &steps, false);
        drop(run);
        crate::cli::report(&out);
        print!("\nPress Enter to return to Upkeep… ");
        let _ = std::io::Write::flush(&mut std::io::stdout());
        let _ = std::io::stdin().read_line(&mut String::new());
        let _ = terminal::enable_raw_mode();
        let _ = execute!(std::io::stdout(), terminal::EnterAlternateScreen);
        self.redraw = true;
        self.exec = Some(Exec::new(out));
        self.after_run();
    }

    fn health_key(&mut self, k: KeyEvent) {
        let v = self.visible_issues();
        let n = v.len();
        if k.code == KeyCode::Enter {
            let r = v.get(self.hcur.at).map(|i| Reader { title: i.title.clone(), body: ui::issue(i), ..Default::default() });
            self.reader = r;
        } else if k.code == KeyCode::Esc {
            self.tab = Tab::Updates;
        } else if !self.hcur.nav(k.code, n) {
            self.unknown_key(k);
        }
    }

    fn history_key(&mut self, k: KeyEvent) {
        let n = self.visible_history().len();
        if self.rcur.nav(k.code, n) {
            return;
        }
        match k.code {
            KeyCode::Char('/') => self.input = Some(InputTarget::History),
            KeyCode::Char('f') => {
                self.rfailed = !self.rfailed;
                self.rcur = Cursor::default();
            }
            KeyCode::Enter => {
                if let Some(r) = self.visible_history().get(self.rcur.at).map(|r| (*r).clone()) {
                    self.reader = Some(Reader { title: format!("{} {} → {}", r.name, r.from, r.to), body: ui::record(&r), output: r.output_tail.clone(), record: Some(r), top: 0 });
                }
            }
            KeyCode::Char('u' | 'R') => self.ask_undo(),
            KeyCode::Esc if !self.rsearch.is_empty() || self.rfailed => {
                self.rsearch.clear();
                self.rfailed = false;
            }
            KeyCode::Esc => self.tab = Tab::Updates,
            _ => self.unknown_key(k),
        }
    }

    fn ask_undo(&mut self) {
        let open = self.reader.as_ref().and_then(|r| r.record.clone());
        let Some(rec) = open.or_else(|| self.visible_history().get(self.rcur.at).map(|r| (*r).clone())) else { return };
        if self.busy() {
            self.flash("Wait for the running operation to finish.");
        } else if rec.rollback.is_none() {
            self.flash(format!("This change to {} can't be undone.", rec.name));
        } else {
            self.reader = None;
            self.modal = Some(Modal::Undo(Box::new(rec)));
        }
    }

    fn start_rollback(&mut self, rec: Record) {
        self.undoing = Some(rec.name.clone());
        let (ctx, reg, tx) = (self.ctx.clone(), self.reg.clone(), self.tx.clone());
        std::thread::spawn(move || {
            let r = executor::rollback(&ctx, &reg, &rec, false, &History::open(), &|_| {});
            let _ = tx.send(Msg::Rollback(r.map(Box::new)));
        });
    }

    fn settings_key(&mut self, k: KeyEvent) {
        let n = self.settings().len();
        if self.scur.nav(k.code, n) {
            return;
        }
        match k.code {
            KeyCode::Char(' ') | KeyCode::Enter => {}
            KeyCode::Esc => return self.tab = Tab::Updates,
            _ => return self.unknown_key(k),
        }
        let c = &mut self.ctx.config;
        match self.scur.at {
            0 => c.parallel = !c.parallel,
            1 => c.refresh_indexes = !c.refresh_indexes,
            2 => c.check_appcasts = !c.check_appcasts,
            3 => c.auto_self_update = !c.auto_self_update,
            4 => c.strip_quarantine = !c.strip_quarantine,
            i => match self.reg.get(i - 5).map(|p| p.id().to_string()) {
                Some(id) if c.enabled(&id) => c.disabled_providers.push(id),
                Some(id) => c.disabled_providers.retain(|p| *p != id),
                None => {
                    c.excluded.remove(i - 5 - self.reg.len());
                    self.scur.at = i.min(n - 2);
                }
            },
        }
        if self.save_config() {
            self.flash("Saved. Press r to check again with the new settings.");
        }
    }
}

/// A scan under way over the previous one: sources still to answer keep their old rows.
fn overlay(mut new: Snapshot, old: &Snapshot, cfg: &Config) -> Snapshot {
    let answered: HashSet<String> = new.providers.iter().map(|p| p.id.clone()).collect();
    new.updates.extend(old.updates.iter().filter(|u| !answered.contains(&u.provider)).cloned());
    new.installed.extend(old.installed.iter().filter(|i| !answered.contains(&i.provider)).cloned());
    engine::merge(&mut new, cfg);
    new.date = old.date;
    new
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    fn up(name: &str, provider: &str, cur: &str, new: &str, support: Support) -> Update {
        Update {
            name: name.into(),
            provider: provider.into(),
            current: cur.into(),
            latest: new.into(),
            source: provider.into(),
            support,
            command: (support == Support::Supported).then(|| vec!["true".into()]),
            ..Default::default()
        }
    }

    fn answered(id: &str) -> ProviderStatus {
        ProviderStatus { id: id.into(), name: id.into(), enabled: true, available: true, ..Default::default() }
    }

    /// gh is routine, ffmpeg to read first, openjdk may break projects, macOS is by hand.
    fn sample() -> App {
        let mut app = App::new(Config::default());
        app.ctx = crate::shell::mock::ctx(crate::shell::mock::MockRunner::new(&[]));
        app.snap = Snapshot {
            date: config::now(),
            updates: vec![
                up("gh", "homebrew", "2.103.1", "2.103.3", Support::Supported),
                up("ffmpeg", "homebrew", "7.1.1", "8.0", Support::Supported),
                up("openjdk", "homebrew", "26.0.2", "27.0.1", Support::Supported),
                up("macOS 27.2", "softwareupdate", "27.0.1", "27.2", Support::Manual),
            ],
            providers: vec![answered("homebrew"), answered("softwareupdate")],
            ..Default::default()
        };
        app.snap.updates[2].is_runtime = true;
        app.health = Some(Report { score: 72, issues: vec![HealthIssue::new(Severity::Warning, "Literal ~ in PATH", "PATH", "~/.dotnet/tools").fix("Use an absolute path")] });
        (app.sel, app.known) = Default::default();
        app.mark_new();
        app
    }

    fn render(app: &mut App, w: u16, h: u16) -> String {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| view::draw(f, app)).unwrap();
        let buf = t.backend().buffer().clone();
        (0..h).map(|y| (0..w).map(|x| buf[(x, y)].symbol().to_string()).collect::<String>() + "\n").collect()
    }

    /// For tests that write the saved scan: they share one file.
    static SAVED_SCAN: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn press(app: &mut App, c: KeyCode) {
        app.key(KeyEvent::from(c));
    }
    fn letter(app: &mut App, c: char) {
        press(app, KeyCode::Char(c));
    }
    fn said(app: &App, s: &str) -> bool {
        app.status.as_ref().is_some_and(|(m, _)| m.contains(s))
    }

    #[test]
    fn every_screen_renders_at_every_size_and_help_is_always_offered() {
        let mut app = sample();
        for (w, h) in [(40, 10), (60, 16), (80, 24), (120, 36), (200, 60)] {
            for tab in Tab::ALL {
                app.tab = tab;
                let s = render(&mut app, w, h);
                assert!(s.contains("? help"), "{w}x{h}\n{s}");
            }
            app.tab = Tab::Updates;
            letter(&mut app, '?');
            assert!(render(&mut app, w, h).contains("Keys here"));
            press(&mut app, KeyCode::Esc);
            press(&mut app, KeyCode::Enter);
            assert!(render(&mut app, w, h).contains("Install 1 update?"));
            for m in [Modal::Stop, Modal::Quit, Modal::HighRisk(vec!["node".into()])] {
                app.modal = Some(m);
                render(&mut app, w, h);
            }
            app.modal = None;
            app.exec = Some(Exec::new(Progress::new(&app.plan.as_ref().unwrap().steps)));
            render(&mut app, w, h);
            app.exec.as_mut().unwrap().run.finish(vec![Outcome::Failed("no network ".repeat(40))]);
            assert!(render(&mut app, w, h).contains("1 failed"));
            (app.exec, app.plan) = (None, None);
        }
        render(&mut app, 10, 3);
    }

    #[test]
    fn new_versions_are_whole_at_80_columns() {
        let mut app = sample();
        let s = render(&mut app, 80, 24);
        for v in ["2.103.3", "8.0", "27.0.1", "27.2", "Routine", "Read first", "May break", "By hand", "1 marked"] {
            assert!(s.contains(v), "{v}\n{s}");
        }
    }

    #[test]
    fn never_up_to_date_when_a_source_failed_or_was_not_asked() {
        let mut app = sample();
        app.snap.updates.clear();
        assert!(render(&mut app, 100, 30).contains("Everything Upkeep can check is up to date"));
        app.snap.providers.push(ProviderStatus { unasked: true, ..answered("Microsoft AutoUpdate") });
        let s = render(&mut app, 100, 30);
        assert!(s.contains("Everything Upkeep checked is") && s.contains("Press m") && s.contains("m check Microsoft"), "{s}");
        app.snap.providers[0].error = Some("no network".into());
        let s = render(&mut app, 100, 30);
        assert!(!s.contains("Everything") && s.contains("1 of 2 sources could not be checked") && s.contains("no network"), "{s}");
    }

    #[test]
    fn enter_never_installs_and_every_key_gets_an_answer() {
        let mut app = sample();
        letter(&mut app, 'z');
        assert!(said(&app, "does nothing"));
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.plan.as_ref().unwrap().steps.len(), 1, "the routine one was marked");
        press(&mut app, KeyCode::Enter);
        assert!(app.exec.is_none() && said(&app, "Press i"));
        press(&mut app, KeyCode::Esc);
        assert!(app.plan.is_none());
        app.modal = Some(Modal::Stop);
        press(&mut app, KeyCode::Enter);
        assert!(app.modal.is_some() && said(&app, "y or n"));
        app.modal = None;
        // Nothing marked: the current row, and it says so. By hand: how to do it.
        letter(&mut app, ' ');
        assert!(app.sel.is_empty());
        press(&mut app, KeyCode::Enter);
        assert!(said(&app, "Nothing was marked"));
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::End);
        press(&mut app, KeyCode::Enter);
        assert!(app.plan.is_none() && app.reader.is_some());
    }

    #[test]
    fn a_search_without_results_leaves_a_row_selected_when_it_ends() {
        let mut app = sample();
        letter(&mut app, '/');
        "zzz".chars().for_each(|c| letter(&mut app, c));
        assert!(render(&mut app, 80, 24).contains("Search: zzz"));
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Esc);
        assert!(app.usearch.is_empty() && app.current_update().is_some());
    }

    #[test]
    fn mark_all_leaves_out_what_may_break_projects_and_what_is_by_hand() {
        let mut app = sample();
        assert_eq!(app.sel.len(), 1, "routine ones start marked");
        letter(&mut app, 'a');
        assert_eq!(app.sel, HashSet::from(["homebrew:gh".to_string(), "homebrew:ffmpeg".to_string()]));
        letter(&mut app, 'a');
        assert!(app.sel.is_empty());
        app.mark_new();
        assert!(app.sel.is_empty(), "unmarked by hand stays unmarked");
    }

    #[test]
    fn a_mark_upkeep_set_goes_away_when_the_update_is_no_longer_routine() {
        let mut app = sample();
        let list = |latest: [&str; 2]| {
            let mut v = vec![up("go", "homebrew", "1.25.1", latest[0], Support::Supported), up("node", "homebrew", "25.1.0", latest[1], Support::Supported)];
            v.iter_mut().for_each(|u| u.is_runtime = true);
            Snapshot { updates: v, ..Default::default() }
        };
        app.snap = list(["1.25.2", "25.1.1"]);
        app.mark_new();
        assert_eq!(app.marked(), 2);
        // The user takes the mark off node and sets it again: now it is the user's.
        app.ucur.at = 1;
        letter(&mut app, ' ');
        assert_eq!(app.marked(), 1);
        app.ucur.at = 1;
        letter(&mut app, ' ');
        app.receive(Msg::ScanDone(Box::new(list(["1.26.0", "26.0.0"]))));
        assert!(app.marked() == 1 && app.sel.contains("homebrew:node"), "{:?}", app.sel);
    }

    #[test]
    fn an_undo_checks_again_unless_it_failed() {
        let _guard = SAVED_SCAN.lock().unwrap_or_else(|e| e.into_inner());
        let undone = |outcome: &str| {
            let mut app = sample();
            app.reg = Arc::new(vec![]);
            app.undoing = Some("gh".into());
            app.receive(Msg::Rollback(Ok(Box::new(Record { name: "gh".into(), outcome: outcome.into(), ..Default::default() }))));
            let started = app.scanning();
            while app.scanning() {
                let m = app.rx.recv_timeout(Duration::from_secs(10)).unwrap();
                app.receive(m);
            }
            started
        };
        assert!(undone("success") && !undone("failed"));
    }

    #[test]
    fn what_is_ignored_during_a_check_stays_away_and_comes_back_with_u() {
        let mut app = sample();
        let scanned = app.snap.clone();
        app.before = Some(app.snap.clone());
        letter(&mut app, 'x');
        app.receive(Msg::ScanDone(Box::new(scanned)));
        assert!(!app.snap.updates.iter().any(|u| u.name == "gh") && app.snap.excluded == 1);
        letter(&mut app, 'u');
        assert!(app.snap.updates.iter().any(|u| u.name == "gh") && app.snap.excluded == 0);
    }

    #[test]
    fn quit_waits_for_the_running_step_and_a_scan_blocks_installing() {
        /// The command takes a while; the version is the new one after it.
        struct Slow(std::sync::atomic::AtomicBool);
        impl crate::shell::Runner for Slow {
            fn run(&self, argv: &[&str], _: &crate::shell::RunOpts) -> crate::shell::RunResult {
                use std::sync::atomic::Ordering::SeqCst;
                if argv[0] == "true" {
                    std::thread::sleep(Duration::from_millis(300));
                    self.0.store(true, SeqCst);
                }
                let v = if self.0.load(SeqCst) { "2.103.3" } else { "2.103.1" };
                crate::shell::RunResult { out: format!("gh {v}"), ..Default::default() }
            }
            fn which(&self, _: &str) -> Option<String> {
                None
            }
        }
        let _guard = SAVED_SCAN.lock().unwrap_or_else(|e| e.into_inner());
        let mut app = sample();
        app.ctx.runner = Arc::new(Slow(false.into()));
        press(&mut app, KeyCode::Enter);
        app.before = Some(app.snap.clone());
        letter(&mut app, 'i');
        assert!(app.exec.is_none(), "not while a scan is running");
        app.before = None;
        engine::save(&app.snap);
        letter(&mut app, 'i');
        let drain_until = |app: &mut App, ok: &dyn Fn(&App) -> bool| {
            let t = Instant::now();
            while !ok(app) {
                assert!(t.elapsed() < Duration::from_secs(10), "timed out");
                app.drain();
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        drain_until(&mut app, &|a| a.exec.as_ref().unwrap().run.active(0));
        letter(&mut app, 'q');
        letter(&mut app, 'y');
        assert!(app.quit && !app.may_exit(), "the step is still running");
        drain_until(&mut app, &App::may_exit);
        assert_eq!(app.exec.as_ref().unwrap().run.tasks[0].outcome, Some(Outcome::Success("2.103.3".into())), "verified");
        assert!(app.hist.iter().any(|r| r.name == "gh" && r.outcome == "success"), "recorded");
        for s in [app.snap.clone(), engine::load_cached().unwrap()] {
            assert_eq!(s.updates.iter().map(|u| u.name.as_str()).collect::<Vec<_>>(), ["ffmpeg", "openjdk", "macOS 27.2"], "only what was installed leaves the list");
        }
    }
}

#[cfg(test)]
mod shots;

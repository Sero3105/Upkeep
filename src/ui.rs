//! What the app and the command line share: styles, words, columns, and the state of a run.
//! Both draw `Line`s; the command line turns them into text with `ansi`.

use crate::config;
use crate::executor::{self, Event, Group, Outcome, Phase};
use crate::history::Record;
use crate::model::*;
use crate::planner::{self, Plan, Risk, Step};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

// ---------- theme: the terminal's own colours, and only where they mean something ----------

pub const TEXT: Style = Style::new();
pub const BOLD: Style = Style::new().add_modifier(Modifier::BOLD);
pub const MUTED: Style = Style::new().add_modifier(Modifier::DIM);
/// You are here, or do this.
pub const ACCENT: Style = Style::new().fg(Color::Blue);
/// A version read back after installing.
pub const GOOD: Style = Style::new().fg(Color::Green);
/// Read before continuing.
pub const WARN: Style = Style::new().fg(Color::Yellow);
pub const BAD: Style = Style::new().fg(Color::Red);

const SPIN: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub fn spinner(tick: usize) -> Span<'static> {
    Span::styled(SPIN[tick % SPIN.len()], ACCENT)
}

pub fn text(s: impl Into<String>) -> Span<'static> {
    Span::styled(s.into(), TEXT)
}
pub fn bold(s: impl Into<String>) -> Span<'static> {
    Span::styled(s.into(), BOLD)
}
pub fn muted(s: impl Into<String>) -> Span<'static> {
    Span::styled(s.into(), MUTED)
}

// ---------- text measured in terminal cells ----------

pub fn width(s: &str) -> usize {
    Span::raw(s).width()
}

/// Exactly `w` cells: padded, or cut with "…".
pub fn fit(s: &str, w: usize) -> String {
    let n = width(s);
    if n <= w {
        return format!("{s}{}", " ".repeat(w - n));
    }
    if w == 0 {
        return String::new();
    }
    let mut out = String::new();
    for c in s.chars() {
        out.push(c);
        if width(&out) + 1 > w {
            out.pop();
            break;
        }
    }
    let gap = w - width(&out) - 1;
    format!("{out}…{}", " ".repeat(gap))
}

/// Word wrap; a word longer than the line is split.
pub fn wrap(s: &str, w: usize) -> Vec<String> {
    let w = w.max(2);
    let mut out = vec![String::new()];
    for word in s.split_whitespace() {
        let line = out.last_mut().unwrap();
        if !line.is_empty() && width(line) + 1 + width(word) <= w {
            line.push(' ');
            line.push_str(word);
            continue;
        }
        if !line.is_empty() {
            out.push(String::new());
        }
        for c in word.chars() {
            if width(out.last().unwrap()) + width(&c.to_string()) > w {
                out.push(String::new());
            }
            out.last_mut().unwrap().push(c);
        }
    }
    out
}

/// Program output: cut at the edge, spaces kept.
pub fn chop(s: &str, w: usize) -> Vec<String> {
    let mut out = vec![String::new()];
    let mut n = 0;
    for c in s.replace('\t', "    ").chars().filter(|c| !c.is_control()) {
        let cw = width(&c.to_string());
        if n + cw > w.max(2) {
            out.push(String::new());
            n = 0;
        }
        out.last_mut().unwrap().push(c);
        n += cw;
    }
    out
}

/// `left` … `right`, `right` flush with the edge; without room for both, `right` goes.
pub fn spread(left: Vec<Span<'static>>, right: Vec<Span<'static>>, w: usize) -> Line<'static> {
    let (l, r) = (Line::from(left), Line::from(right));
    let gap = w.saturating_sub(l.width() + r.width());
    if gap < 2 || r.width() == 0 {
        return clip(l, w);
    }
    let mut spans = l.spans;
    spans.push(Span::raw(" ".repeat(gap)));
    spans.extend(r.spans);
    Line::from(spans)
}

/// The same line, no wider than `w` cells.
pub fn clip(l: Line<'static>, w: usize) -> Line<'static> {
    if l.width() <= w {
        return l;
    }
    let mut left = w;
    let mut out = vec![];
    for s in l.spans {
        let n = s.width();
        if n >= left {
            // The cut must be visible even when this span fits exactly.
            let c = if n == left { format!("{}…", s.content) } else { s.content.into_owned() };
            out.push(Span::styled(fit(&c, left), s.style));
            break;
        }
        left -= n;
        out.push(s);
    }
    Line::from(out)
}

/// Label and text, the text wrapped beside its label. No label: a paragraph. No text: a heading.
pub type Fact = (String, String);

pub fn fact(label: impl Into<String>, text: impl Into<String>) -> Fact {
    (label.into(), text.into())
}

pub fn facts(items: &[Fact], w: usize) -> Vec<Line<'static>> {
    let lw = items.iter().filter(|(_, t)| !t.is_empty()).map(|(l, _)| width(l)).max().unwrap_or(0).min(w / 3);
    let mut out = vec![];
    for (label, body) in items {
        if body.is_empty() {
            out.push(Line::from(bold(label.clone())));
            continue;
        }
        let indent = if label.is_empty() { 0 } else { lw + 2 };
        for (i, l) in wrap(body, w.saturating_sub(indent)).into_iter().enumerate() {
            let head = if i == 0 { label.as_str() } else { "" };
            out.push(if indent == 0 { Line::from(text(l)) } else { Line::from(vec![muted(format!("{}  ", fit(head, lw))), text(l)]) });
        }
    }
    out
}

/// The same in a few lines: paragraphs, then the labelled facts one after the other.
pub fn facts_short(items: &[Fact], w: usize) -> Vec<Line<'static>> {
    let (plain, labelled): (Vec<&Fact>, Vec<&Fact>) = items.iter().partition(|(l, _)| l.is_empty());
    let line = labelled.iter().map(|(l, t)| format!("{l}: {t}")).collect::<Vec<_>>().join(" · ");
    plain.iter().map(|(_, t)| t.clone()).chain((!line.is_empty()).then_some(line)).flat_map(|t| wrap(&t, w)).map(|l| Line::from(text(l))).collect()
}

pub fn count(n: usize, what: &str) -> String {
    format!("{n} {what}{}", if n == 1 { "" } else { "s" })
}

/// "a, b and 3 more"
pub fn names(v: &[String], max: usize) -> String {
    match v.len() {
        n if n > max => format!("{} and {} more", v[..max].join(", "), n - max),
        _ => v.join(", "),
    }
}

pub fn secs(d: Duration) -> String {
    match d.as_secs() {
        s @ 0..60 => format!("{s}s"),
        s @ 60..3600 => format!("{}m {:02}s", s / 60, s % 60),
        s => format!("{}h {:02}m", s / 3600, s / 60 % 60),
    }
}

fn bytes(n: u64) -> String {
    match n {
        0..1_000_000 => format!("{} KB", n / 1000),
        1_000_000..1_000_000_000 => format!("{} MB", n / 1_000_000),
        _ => format!("{:.1} GB", n as f64 / 1e9),
    }
}

// ---------- the version pair ----------

/// "2.0 (2.0)" says nothing more than "2.0". For display only.
pub fn ver(v: &str) -> &str {
    v.strip_suffix(')').and_then(|s| s.split_once(" (")).filter(|(a, b)| a == b).map_or(v, |(a, _)| a)
}

/// Where the part of `new` that differs from `old` starts: at the first changed component.
fn changed_at(old: &str, new: &str) -> usize {
    if old == new {
        return new.len();
    }
    let same = old.chars().zip(new.chars()).take_while(|(a, b)| a == b).map(|(a, _)| a.len_utf8()).sum::<usize>();
    new[..same].char_indices().rfind(|(_, c)| !c.is_alphanumeric()).map_or(0, |(i, c)| i + c.len_utf8())
}

/// Column widths of a list of version pairs. The new version is never cut: the note goes first,
/// then names shorten, then the installed version goes.
#[derive(Clone, Copy, Debug)]
pub struct Cols {
    pub name: usize,
    old: usize,
    new: usize,
    pub note: usize,
}

impl Cols {
    /// `w`: cells from the first of the name to the edge. `want`: cells the note must have; the
    /// installed version makes room for it.
    pub fn new<'a>(items: impl Iterator<Item = (&'a str, &'a str, &'a str)>, w: usize, want: usize) -> Cols {
        let (mut name, mut old, mut new) = (0, 0, 0);
        for (n, a, b) in items.map(|(n, a, b)| (n, ver(a), ver(b))) {
            (name, old, new) = (name.max(width(n)), old.max(width(a)), new.max(width(b)));
        }
        let mut pair = 2 + old + 3 + new;
        if pair + name.min(12) + want > w {
            old = 0;
            pair = 2 + 2 + new;
        }
        let room = w.saturating_sub(pair);
        // A note worth reading needs 17 cells; it may shorten names, but not below 20.
        let name = name.min(room.saturating_sub(want.max(17) + 2).max(if want > 0 { 12 } else { 20 })).min(room.max(4));
        let note = w.saturating_sub(name + pair + 2);
        Cols { name, old, new, note: if note < 8 { 0 } else { note } }
    }

    pub fn of(ups: &[&Update], w: usize) -> Cols {
        Cols::new(ups.iter().map(|u| (u.name.as_str(), u.current.as_str(), u.latest.as_str())), w, 0)
    }

    /// Name, then the pair: arrows line up, and only what changes is bold.
    pub fn row(&self, name: Span<'static>, old: &str, new: &str) -> Vec<Span<'static>> {
        let (old, new) = (ver(old), ver(new));
        let at = changed_at(old, new);
        let left = if self.old == 0 { String::new() } else { format!("{}{old} ", " ".repeat(self.old.saturating_sub(width(old)))) };
        vec![
            Span::styled(fit(&name.content, self.name), name.style),
            muted(format!("  {left}→ ")),
            text(&new[..at]),
            bold(&new[at..]),
            Span::raw(" ".repeat(self.new.saturating_sub(width(new)))),
        ]
    }

    pub fn noted(&self, mut row: Vec<Span<'static>>, note: Span<'static>) -> Vec<Span<'static>> {
        if self.note > 0 && !note.content.is_empty() {
            row.push(Span::raw("  "));
            row.push(Span::styled(fit(&note.content, self.note).trim_end().to_string(), note.style));
        }
        row
    }
}

/// "2.51.0 → 2.51.1" alone, for titles.
pub fn pair(old: &str, new: &str) -> Vec<Span<'static>> {
    let (old, new) = (ver(old), ver(new));
    let at = changed_at(old, new);
    vec![muted(format!("{old} → ")), text(&new[..at]), bold(&new[at..])]
}

// ---------- groups ----------

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Section {
    Routine,
    ReadFirst,
    MayBreak,
    ByHand,
}

impl Section {
    pub const ALL: [Section; 4] = [Section::Routine, Section::ReadFirst, Section::MayBreak, Section::ByHand];
    pub fn title(self) -> &'static str {
        match self {
            Section::Routine => "Routine",
            Section::ReadFirst => "Read first",
            Section::MayBreak => "May break your projects",
            Section::ByHand => "By hand",
        }
    }
    pub fn of(u: &Update) -> Section {
        if u.support != Support::Supported {
            Section::ByHand
        } else if planner::assess(u).0 == Risk::High {
            Section::MayBreak
        } else if planner::default_selected(u) {
            Section::Routine
        } else {
            Section::ReadFirst
        }
    }
}

/// Stable: inside a section the order of the scan stays.
pub fn by_section<'a>(ups: impl Iterator<Item = &'a Update>) -> Vec<&'a Update> {
    let mut v: Vec<&Update> = ups.collect();
    v.sort_by_key(|u| Section::of(u));
    v
}

/// Why a row deserves reading: what it costs, then what it could break.
pub fn reasons(u: &Update) -> Vec<String> {
    let mut v = vec![];
    if u.requires_admin {
        v.push("asks for your password".to_string());
    }
    if u.requires_restart {
        v.push("needs a restart".to_string());
    }
    let (risk, why) = planner::assess(u);
    if risk > Risk::Low {
        v.extend(why);
    }
    v
}

/// The last column of a list: the reason if there is one, otherwise where the update comes from.
pub fn note(u: &Update) -> Span<'static> {
    let why = if u.support == Support::Supported { reasons(u) } else { vec![] };
    if why.is_empty() { muted(source(u)) } else { text(why.join(", ")) }
}

pub fn source(u: &Update) -> String {
    u.source.replace("Sparkle appcast (vendor feed)", "the app's own feed")
}

/// Everything worth knowing about one update, most useful first.
pub fn about(u: &Update) -> Vec<Fact> {
    let mut v = vec![];
    if u.support != Support::Supported {
        v.push(fact("", u.hint.clone().unwrap_or_else(|| "Upkeep can't install this one.".into())));
    } else {
        let why = reasons(u);
        if !why.is_empty() {
            v.push(fact("", format!("Read first: {}.", why.join(", "))));
        }
    }
    v.push(fact("From", source(u)));
    if u.support == Support::Supported {
        v.push(fact("Undo", if u.rollback.is_some() { "possible, from History" } else { "not possible" }));
    }
    if let Some(s) = &u.download_size {
        v.push(fact("Download", s.clone()));
    }
    if !u.dependencies.is_empty() {
        v.push(fact("Needs", names(&u.dependencies, 6)));
    }
    if !u.dependents.is_empty() {
        v.push(fact("Used by", names(&u.dependents, 6)));
    }
    // These are already among the reasons.
    let notes: Vec<&str> = u.notes.iter().map(String::as_str).filter(|n| !["deprecated", "externally managed", "password"].iter().any(|k| n.contains(k))).collect();
    if !notes.is_empty() {
        v.push(fact("Note", notes.join("; ")));
    }
    v
}

/// What a plan costs, one sentence each.
pub fn costs(plan: &Plan) -> Vec<String> {
    let who = |f: fn(&Update) -> bool| plan.steps.iter().filter(|s| f(&s.update)).map(|s| s.update.name.clone()).collect::<Vec<_>>();
    let undo = plan.with_rollback();
    let mut v = vec![match (undo, plan.steps.len() - undo) {
        (_, 0) => "Can be undone later.".to_string(),
        (0, _) => "Can't be undone.".to_string(),
        (a, b) => format!("{a} can be undone later, {b} can't."),
    }];
    let (password, restart) = (who(|u| u.requires_admin), who(|u| u.requires_restart));
    v.push(if password.is_empty() { "No password needed.".into() } else { format!("Asks for your password: {}.", names(&password, 3)) });
    if !restart.is_empty() {
        v.push(format!("Needs a restart: {}.", names(&restart, 3)));
    }
    v
}

/// High-risk steps nobody chose: another update pulled them in.
pub fn unasked(plan: &Plan) -> Vec<String> {
    plan.steps.iter().filter(|s| s.risk == Risk::High && s.linked_by.is_some()).map(|s| s.update.name.clone()).collect()
}

/// Sources that failed or answered only in part, with what they said.
pub fn unanswered(snap: &Snapshot) -> Vec<Fact> {
    let mut v: Vec<Fact> = snap.providers.iter().filter_map(|p| p.error.as_ref().map(|e| fact(p.name.clone(), e.clone()))).collect();
    // Scans saved by an older version kept partial failures only in `warnings`.
    for w in &snap.warnings {
        let (who, what) = w.split_once(": ").unwrap_or(("Scan", w));
        if !v.iter().any(|(n, _)| n == who) {
            v.push(fact(who, what));
        }
    }
    v
}

/// Sources that are asked only on request, when nobody did lately.
pub fn not_asked(snap: &Snapshot) -> Vec<String> {
    snap.providers.iter().filter(|p| p.unasked).map(|p| p.name.clone()).collect()
}

pub const WHY_ON_REQUEST: &str = "just looking for updates can make it install them, so Upkeep waits for you to ask.";

/// How many sources were asked: enabled, and with their tool installed.
pub fn asked(snap: &Snapshot) -> usize {
    snap.providers.iter().filter(|p| p.enabled && p.available && !p.unasked).count()
}

/// The one sentence about a scan. Never "up to date" unless every source answered in full.
pub fn verdict(snap: &Snapshot, ups: &[&Update]) -> String {
    let ready = ups.iter().filter(|u| u.support == Support::Supported).count();
    let hand = ups.len() - ready;
    let failed = unanswered(snap).len();
    match (ready, hand) {
        (0, 0) if failed > 0 => format!("No updates found, but {failed} of {} sources could not be checked", asked(snap).max(failed)),
        (0, 0) if !not_asked(snap).is_empty() => "Everything Upkeep checked is up to date".into(),
        (0, 0) => "Everything Upkeep can check is up to date".into(),
        (0, n) => format!("Nothing for Upkeep to install, {} by hand", count(n, "update")),
        (n, 0) => format!("{} ready", count(n, "update")),
        (n, m) => format!("{} ready, {m} by hand", count(n, "update")),
    }
}

// ---------- one change, one finding ----------

pub fn record(r: &Record) -> Vec<Fact> {
    let mut v = vec![];
    if let Some(d) = r.detail.as_ref().filter(|_| r.outcome != "success") {
        v.push(fact("", capital(d)));
    }
    let what = if r.operation == "rollback" { "undo, " } else { "" };
    v.push(fact("Result", format!("{what}{}", word(&r.outcome))));
    v.push(fact("Undo", if r.rollback.is_some() { "possible" } else { "not possible" }));
    v.push(fact("Took", r.took()));
    v.push(fact("When", config::fmt_time(r.date)));
    if !r.command.is_empty() {
        v.push(fact("Command", r.command.join(" ")));
    }
    v
}

/// Why, then what to do: the fix must be on screen even when there is little room.
pub fn issue(i: &HealthIssue) -> Vec<Fact> {
    let mut v = vec![fact("Found", i.reason.clone()), fact("To fix", i.fix.clone()), fact("If not", i.consequence.clone()), fact("Where", i.component.clone())];
    v.retain(|(_, t)| !t.is_empty());
    v
}

pub fn capital(s: &str) -> String {
    let mut c = s.chars();
    c.next().map_or(String::new(), |f| f.to_uppercase().chain(c).collect())
}

// ---------- a run ----------

pub struct Task {
    pub phase: Phase,
    /// The steps sharing its command, itself included.
    pub group: Group,
    since: Option<Instant>,
    took: Duration,
    bytes: Option<(u64, Option<u64>)>,
    pub outcome: Option<Outcome>,
    pub record: Option<Record>,
}

/// State of a run, built from the executor's events.
pub struct Progress {
    pub steps: Vec<Step>,
    pub tasks: Vec<Task>,
    /// Output lines and the steps they belong to.
    pub log: VecDeque<(Group, String)>,
    /// The package Homebrew seems to be on in a shared command.
    current: Option<usize>,
    pub started: Instant,
    pub elapsed: Option<Duration>,
}

impl Progress {
    pub fn new(steps: &[Step]) -> Progress {
        let task = |i| Task { phase: Phase::Waiting, group: [i].into(), since: None, took: Duration::ZERO, bytes: None, outcome: None, record: None };
        Progress { steps: steps.to_vec(), tasks: (0..steps.len()).map(task).collect(), log: VecDeque::new(), current: None, started: Instant::now(), elapsed: None }
    }

    pub fn apply(&mut self, e: Event) {
        match e {
            Event::Phase(g, p) => {
                for &i in g.iter() {
                    let t = &mut self.tasks[i];
                    if t.outcome.is_some() {
                        continue;
                    }
                    if p == Phase::Waiting {
                        t.took += t.since.take().map_or(Duration::ZERO, |s| s.elapsed());
                    } else {
                        t.since.get_or_insert_with(Instant::now);
                    }
                    (t.phase, t.group, t.bytes) = (p, g.clone(), None);
                }
            }
            Event::Current(i) => self.current = Some(i),
            Event::Bytes(i, n, total) => self.tasks[i].bytes = Some((n, total)),
            Event::Terminal(..) => {}
            Event::Line(g, l) => {
                self.log.push_back((g, l.trim_end().to_string()));
                if self.log.len() > 5000 {
                    self.log.pop_front();
                }
            }
            Event::Finished(i, o, r) => {
                let t = &mut self.tasks[i];
                t.took += t.since.take().map_or(Duration::ZERO, |s| s.elapsed());
                t.group = [i].into();
                t.outcome = Some(o);
                t.record = Some(*r);
            }
        }
    }

    /// The executor returned: steps without a result were never started.
    pub fn finish(&mut self, out: Vec<Outcome>) {
        for (t, o) in self.tasks.iter_mut().zip(out) {
            t.outcome.get_or_insert(o);
        }
        self.elapsed = Some(self.started.elapsed());
    }

    pub fn is_done(&self) -> bool {
        self.elapsed.is_some()
    }
    pub fn time(&self) -> Duration {
        self.elapsed.unwrap_or_else(|| self.started.elapsed())
    }
    pub fn finished(&self) -> usize {
        self.tasks.iter().filter(|t| t.outcome.is_some()).count()
    }
    pub fn count(&self, key: &str) -> usize {
        self.tasks.iter().filter(|t| t.outcome.as_ref().is_some_and(|o| o.key() == key)).count()
    }
    pub fn active(&self, i: usize) -> bool {
        self.tasks[i].outcome.is_none() && self.tasks[i].phase != Phase::Waiting
    }

    /// Only the counts that are not zero.
    pub fn summary(&self) -> String {
        let v: Vec<String> = ENDINGS.iter().map(|k| (self.count(k), k)).filter(|(n, _)| *n > 0).map(|(n, k)| format!("{n} {}", word(k))).collect();
        v.join(", ")
    }

    pub fn updates(&self, ok: impl Fn(&Outcome) -> bool) -> Vec<Update> {
        self.steps.iter().zip(&self.tasks).filter(|(_, t)| t.outcome.as_ref().is_some_and(&ok)).map(|(s, _)| s.update.clone()).collect()
    }

    /// Worth another try.
    pub fn failed(&self) -> Vec<Update> {
        self.updates(|o| matches!(o, Outcome::Failed(_)))
    }

    /// What a step is doing, or how it ended.
    pub fn state(&self, i: usize) -> String {
        let t = &self.tasks[i];
        if let Some(o) = &t.outcome {
            return match o {
                Outcome::Success(v) if *v != self.steps[i].update.latest => format!("updated to {}", ver(v)),
                o => word(o.key()).into(),
            };
        }
        match t.phase {
            Phase::Waiting if !t.took.is_zero() => "downloaded, waiting".into(),
            Phase::Waiting => "waiting".into(),
            Phase::Downloading => match t.bytes {
                Some((n, Some(total))) => format!("downloading {} of {}", bytes(n), bytes(total)),
                Some((n, None)) => format!("downloading {}", bytes(n)),
                None => "downloading".into(),
            },
            Phase::Installing if t.group.len() > 1 && self.current != Some(i) => format!("in a run of {}", t.group.len()),
            Phase::Installing => "installing".into(),
            Phase::Verifying => "verifying".into(),
        }
    }

    pub fn spent(&self, i: usize) -> Duration {
        self.tasks[i].took + self.tasks[i].since.map_or(Duration::ZERO, |s| s.elapsed())
    }

    /// Commands running now: one entry for all the steps that share one.
    pub fn commands(&self) -> Vec<Group> {
        let mut v: Vec<Group> = vec![];
        for i in (0..self.tasks.len()).filter(|&i| self.active(i)) {
            if !v.iter().any(|g| g.contains(&i)) {
                v.push(self.tasks[i].group.clone());
            }
        }
        v
    }

    /// Name and state of a running command.
    pub fn command(&self, g: &Group) -> (String, String) {
        let state = match self.current.filter(|c| g.len() > 1 && g.contains(c) && self.active(*c)) {
            Some(c) if self.tasks[c].phase == Phase::Installing => format!("installing {}", self.steps[c].update.name),
            _ if g.len() > 1 && self.tasks[g[0]].phase == Phase::Installing => "installing".into(),
            _ => g.iter().find(|&&i| self.active(i)).map_or(String::new(), |&i| self.state(i)),
        };
        (executor::label(&self.steps, g), state)
    }

    pub fn needs_restart(&self) -> Vec<String> {
        self.updates(|o| matches!(o, Outcome::Success(_) | Outcome::Unverified(_))).into_iter().filter(|u| u.requires_restart).map(|u| u.name).collect()
    }
}

/// Columns for `step_line`: the state must fit whole, and the time stands at the right edge.
pub fn run_cols(steps: &[Step], w: usize) -> Cols {
    Cols::new(steps.iter().map(|s| (s.update.name.as_str(), s.update.current.as_str(), s.update.latest.as_str())), w - 2 - 8, 25)
}

/// One update of a run: how it ended or what it is doing, its versions, its time.
pub fn step_line(run: &Progress, i: usize, c: &Cols, w: usize, tick: usize) -> Line<'static> {
    let (t, u) = (&run.tasks[i], &run.steps[i].update);
    let mark = match &t.outcome {
        Some(o) => glyph(o.key()),
        None if run.active(i) => spinner(tick),
        None => muted("·"),
    };
    let state = run.state(i);
    let state = if t.outcome.is_none() && !run.active(i) { muted(state) } else { text(state) };
    let mut line = vec![mark, Span::raw(" ")];
    line.extend(c.noted(c.row(text(u.name.clone()), &u.current, &u.latest), state));
    let spent = run.spent(i);
    spread(line, if spent.as_secs() > 0 { vec![muted(secs(spent))] } else { vec![] }, w)
}

/// A line of history in a few words.
pub fn ending(r: &Record) -> String {
    let mut v = vec![];
    if r.operation == "rollback" {
        v.push("undo");
    }
    if r.outcome != "success" {
        v.push(word(&r.outcome));
    } else if r.rollback.is_some() {
        v.push("can be undone");
    }
    v.join(" ")
}

/// Outcomes as stored in history, the ones to read first come first.
pub const ENDINGS: [&str; 6] = ["failed", "unverified", "not-run", "skipped", "success", "already-current"];

/// The same words everywhere: app, command line, history.
pub fn word(outcome: &str) -> &'static str {
    match outcome {
        "success" => "updated",
        "failed" => "failed",
        "unverified" => "not confirmed",
        "already-current" => "already up to date",
        "skipped" => "skipped",
        _ => "not started",
    }
}

/// `✓` only for a version read back.
pub fn glyph(outcome: &str) -> Span<'static> {
    match outcome {
        "success" | "already-current" => Span::styled("✓", GOOD),
        "failed" => Span::styled("✗", BAD),
        "unverified" => Span::styled("!", WARN),
        _ => muted("-"),
    }
}

/// Heavy over light, so it reads without colour too.
pub fn bar(done: usize, total: usize, w: usize) -> Line<'static> {
    let n = (done * w).checked_div(total).unwrap_or(0).min(w);
    Line::from(vec![Span::styled("━".repeat(n), ACCENT), muted("─".repeat(w - n))])
}

/// "Today", "Yesterday" or the date, and the time.
pub fn day(secs: u64) -> (String, String) {
    let at = config::fmt_time(secs);
    let (d, t) = at.split_once(' ').unwrap_or((&at, ""));
    let now = config::now();
    let is = |s: u64| config::fmt_time(s).starts_with(d);
    let d = if is(now) { "Today" } else if is(now.saturating_sub(86400)) { "Yesterday" } else { d };
    (d.to_string(), t.to_string())
}

// ---------- the terminal around us ----------

/// Send an operating-system command, only to a real terminal.
fn osc(s: &str) {
    use std::io::{IsTerminal, Write};
    let mut out = std::io::stdout();
    if out.is_terminal() && std::env::var("TERM").is_ok_and(|t| t != "dumb") {
        let _ = write!(out, "\x1b]{s}\x1b\\").and_then(|()| out.flush());
    }
}

/// Progress in the tab or title bar (OSC 9;4). Terminals drop it after a while without news: repeat it.
pub fn show_progress(run: &Progress) {
    static HOOK: std::sync::Once = std::sync::Once::new();
    HOOK.call_once(|| {
        let next = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |p| {
            clear_progress();
            next(p);
        }));
    });
    let state = if run.count("failed") > 0 { 2 } else { 1 };
    osc(&format!("9;4;{state};{}", run.finished() * 100 / run.tasks.len().max(1)));
}

pub fn clear_progress() {
    osc("9;4;0;0");
}

/// Call somebody back who went to do something else.
pub fn notify_end(run: &Progress) {
    if run.time() > Duration::from_secs(30) {
        osc(&format!("9;Upkeep: {}", run.summary()));
    }
}

/// Terminal text of a line.
pub fn ansi(l: &Line, color: bool) -> String {
    let mut out = String::new();
    for s in &l.spans {
        let mut codes: Vec<&str> = vec![];
        if s.style.add_modifier.contains(Modifier::BOLD) {
            codes.push("1");
        }
        if s.style.add_modifier.contains(Modifier::DIM) {
            codes.push("2");
        }
        match s.style.fg {
            Some(Color::Red) => codes.push("31"),
            Some(Color::Green) => codes.push("32"),
            Some(Color::Yellow) => codes.push("33"),
            Some(Color::Blue) => codes.push("34"),
            _ => {}
        }
        if !color || codes.is_empty() || s.content.trim().is_empty() {
            out.push_str(&s.content);
        } else {
            out.push_str(&format!("\x1b[{}m{}\x1b[0m", codes.join(";"), s.content));
        }
    }
    out.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_changed_part_of_a_version_is_bold() {
        let new = |old: &str, new: &str| new[changed_at(old, new)..].to_string();
        assert_eq!(new("2.51.0", "2.51.1"), "1");
        assert_eq!(new("2.81.0", "2.82.1"), "82.1", "a whole component, never half a number");
        assert_eq!(new("24.9.0", "25.0.0"), "25.0.0");
        assert_eq!(new("3.13.7", "3.13.7_1"), "7_1");
        assert_eq!(new("1.0", "1.0"), "");
        assert_eq!((ver("2.0 (2.0)"), ver("2.0 (200)"), ver("2.0")), ("2.0", "2.0 (200)", "2.0"));
        assert_eq!(new("4.83.0,1é", "4.83.0,1ö"), "1ö");
    }

    #[test]
    fn versions_survive_every_width_and_arrows_line_up() {
        let items = [("google-chrome", "141.0.7390.66", "142.0.7444.60"), ("gh", "2.81.0", "2.82.1"), ("stable-aarch64-apple-darwin", "1.89.0", "1.90.0")];
        for w in [30, 40, 60, 80, 120] {
            let c = Cols::new(items.iter().copied(), w, 0);
            let rows: Vec<Line> = items.iter().map(|(n, a, b)| Line::from(c.noted(c.row(text(*n), a, b), muted("used by 23 others")))).collect();
            let at: Vec<usize> = rows.iter().map(|r| r.to_string().chars().position(|c| c == '→').unwrap()).collect();
            assert!(at.iter().all(|a| *a == at[0]), "{rows:?}");
            for (r, (_, _, new)) in rows.iter().zip(&items) {
                assert!(r.width() <= w && r.to_string().contains(new), "{w}: {r}");
            }
        }
    }

    #[test]
    fn text_is_measured_in_cells() {
        assert_eq!(width("日本"), 4);
        assert_eq!(fit("日本語", 5), "日本…");
        assert_eq!(fit("日本語", 4), "日… ", "never half a wide character");
        assert_eq!(fit("abc", 5), "abc  ");
        assert_eq!(wrap("one two three", 7), ["one two", "three"]);
        assert_eq!(wrap("abcdefgh ij", 5), ["abcde", "fgh", "ij"]);
        assert_eq!(clip(Line::from(vec![text("abc"), bold("def")]), 3).to_string(), "ab…");
    }

    #[test]
    fn up_to_date_only_when_every_source_answered() {
        let ok = |id: &str| ProviderStatus { id: id.into(), name: id.into(), enabled: true, available: true, ..Default::default() };
        let mut s = Snapshot { providers: vec![ok("brew"), ok("npm")], ..Default::default() };
        assert!(verdict(&s, &[]).contains("up to date"));
        s.providers[1].error = Some("no network".into());
        s.warnings = vec!["npm: no network".into()];
        assert_eq!(verdict(&s, &[]), "No updates found, but 1 of 2 sources could not be checked");
        assert_eq!(unanswered(&s), [fact("npm", "no network")]);
        (s.providers[1].error, s.providers[1].unasked) = (None, true);
        s.warnings.clear();
        assert_eq!((verdict(&s, &[]).as_str(), asked(&s)), ("Everything Upkeep checked is up to date", 1), "one was not asked");
        s.warnings = vec!["npm: no network".into()];
        s.providers.clear();
        assert!(!verdict(&s, &[]).contains("up to date"), "a scan saved by an older version");
    }

    #[test]
    fn a_run_follows_its_events() {
        let step = |n: &str| Step {
            update: Update { name: n.into(), provider: "homebrew".into(), latest: "2".into(), ..Default::default() },
            risk: Risk::Low,
            reasons: vec![],
            linked_by: None,
            stage: 0,
        };
        let mut r = Progress::new(&[step("a"), step("b"), step("c")]);
        let both: Group = [0, 1].into();
        r.apply(Event::Phase(both.clone(), Phase::Installing));
        r.apply(Event::Current(1));
        assert_eq!((r.state(0).as_str(), r.state(1).as_str(), r.state(2).as_str()), ("in a run of 2", "installing", "waiting"));
        assert_eq!(r.commands().len(), 1, "one line for a shared command");
        assert_eq!(r.command(&both), ("homebrew ×2".into(), "installing b".into()));
        r.apply(Event::Finished(0, Outcome::Success("2".into()), Default::default()));
        r.apply(Event::Phase(both, Phase::Verifying));
        assert_eq!((r.state(0).as_str(), r.state(1).as_str()), ("updated", "verifying"), "a late phase changes nothing");
        r.apply(Event::Phase([2].into(), Phase::Downloading));
        r.apply(Event::Bytes(2, 312_000_000, Some(1_200_000_000)));
        assert_eq!(r.state(2), "downloading 312 MB of 1.2 GB");
        r.apply(Event::Finished(1, Outcome::Failed("no".into()), Default::default()));
        r.finish(vec![Outcome::NotRun; 3]);
        assert_eq!(r.summary(), "1 failed, 1 not started, 1 updated");
        assert_eq!(r.failed().len(), 1);
    }
}

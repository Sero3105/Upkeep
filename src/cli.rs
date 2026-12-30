//! Commands for the plain terminal, and `upkeep update`: one list, one question, one line per update.
//! Words, columns and colours come from `ui`, the same as in the app.

use crate::Args;
use crate::config::{self, Config};
use crate::engine::{self, Ask, ScanEvent};
use crate::executor::{self, Control, Event, Outcome, Phase};
use crate::health;
use crate::history::{self, History};
use crate::model::*;
use crate::planner::{self, Plan, Step};
use crate::providers::{self, Provider};
use crate::shell::Ctx;
use crate::ui::{self, ACCENT, BAD, BOLD, Cols, GOOD, MUTED, Progress, Section, WARN, bold, count, muted, text};
use ratatui::crossterm::terminal;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use std::io::{BufRead, IsTerminal, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

// ---------- output ----------

/// https://no-color.org: an empty NO_COLOR doesn't count.
fn color(tty: bool) -> bool {
    tty && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty())
}

/// Cells per line. Beyond 110 the columns drift too far apart to read across.
fn cells() -> usize {
    let w = if std::io::stdout().is_terminal() { terminal::size().map_or(80, |(w, _)| w as usize) } else { 110 };
    w.clamp(40, 110)
}

fn say(l: impl Into<Line<'static>>) {
    println!("{}", ui::ansi(&l.into(), color(std::io::stdout().is_terminal())));
}

/// Remarks go to stderr: `--json` output stays clean.
fn remark(mark: Style, s: &str) {
    for (i, l) in ui::wrap(s, cells() - 2).into_iter().enumerate() {
        let l = Line::from(vec![Span::styled(if i == 0 { "! " } else { "  " }, mark), text(l)]);
        eprintln!("{}", ui::ansi(&l, color(std::io::stderr().is_terminal())));
    }
}

fn oops(s: &str) {
    remark(BAD, s);
}

fn paragraph(s: &str) {
    ui::wrap(s, cells()).into_iter().for_each(|l| say(text(l)));
}

/// A styled piece inside a formatted line.
fn show(style: Style, s: impl Into<String>) -> String {
    ui::ansi(&Line::from(Span::styled(s.into(), style)), color(std::io::stdout().is_terminal()))
}
fn strong(s: impl Into<String>) -> String {
    show(BOLD, s)
}
fn dim(s: impl Into<String>) -> String {
    show(MUTED, s)
}

fn indent(n: usize, l: Line<'static>) -> Line<'static> {
    let mut spans = vec![Span::raw(" ".repeat(n))];
    spans.extend(l.spans);
    Line::from(spans)
}

// ---------- checking ----------

/// Check with one progress line on stderr that names who is still to answer.
fn scan(ctx: &Ctx, providers: &[Box<dyn Provider>], args: &Args) -> Snapshot {
    let tty = std::io::stderr().is_terminal() && !args.json;
    let waiting: Mutex<Vec<(&str, &str)>> = Mutex::new(providers.iter().filter(|p| ctx.config.enabled(p.id())).map(|p| (p.id(), p.name())).collect());
    let progress = |e: ScanEvent| {
        let ScanEvent::Finished(st) = e;
        let mut w = waiting.lock().unwrap();
        w.retain(|(id, _)| *id != st.id);
        if tty && !w.is_empty() {
            let who: Vec<String> = w.iter().map(|(_, n)| n.to_string()).collect();
            let l = ui::clip(Line::from(vec![Span::styled("Checking ", ACCENT), text(ui::names(&who, 3))]), cells() - 1);
            eprint!("\r\x1b[2K{}", ui::ansi(&l, color(true)));
        }
    };
    let snap = engine::scan(ctx, providers, Ask { fresh: args.fresh, on_request: args.microsoft }, &progress);
    if tty {
        eprint!("\r\x1b[2K");
    }
    engine::save(&snap);
    snap
}

/// What the list can't say: who did not answer, and who was not asked.
fn remarks(snap: &Snapshot, args: &Args) {
    for (who, why) in ui::unanswered(snap) {
        remark(WARN, &format!("Could not check {who}, so updates may be missing: {why}"));
    }
    let unasked = ui::not_asked(snap);
    if !unasked.is_empty() {
        remark(MUTED, &format!("{} was not asked: {} To ask: upkeep {} --microsoft", ui::names(&unasked, 3), ui::WHY_ON_REQUEST, args.cmd));
    }
    if args.microsoft && !snap.providers.iter().any(|p| p.id == "msupdate" && p.enabled && p.available) {
        remark(WARN, "Microsoft AutoUpdate is not installed, or it is turned off in Settings.");
    }
}

fn in_scope(args: &Args, cat: Category, name: &str) -> bool {
    (args.categories.is_empty() || args.categories.contains(&cat)) && (args.only.is_empty() || args.only.iter().any(|o| o == name))
}

pub fn check(cfg: Config, args: &Args) -> i32 {
    let ctx = Ctx::system(cfg);
    let snap = scan(&ctx, &providers::registry(), args);
    if args.json {
        let ups: Vec<&Update> = snap.updates.iter().filter(|u| in_scope(args, u.category, &u.name)).collect();
        println!("{}", serde_json::to_string_pretty(&ups).unwrap());
        remarks(&snap, args);
        return 0;
    }
    if !offer(&snap, args).is_empty() {
        println!("\nNext: {}", strong("upkeep update"));
    }
    0
}

/// Print the list. Returns what Upkeep can install, in the order of the numbers shown.
fn offer<'a>(snap: &'a Snapshot, args: &Args) -> Vec<&'a Update> {
    let ups = ui::by_section(snap.updates.iter().filter(|u| in_scope(args, u.category, &u.name)));
    let all = args.categories.is_empty() && args.only.is_empty();
    say(bold(if ups.is_empty() && !all { "No updates found for what you asked".into() } else { ui::verdict(snap, &ups) }));
    updates_table(&ups).into_iter().for_each(say);
    if snap.excluded > 0 {
        println!("\n{}", dim(format!("{} not shown because you ignored them: see Settings in the app.", count(snap.excluded, "update"))));
    }
    let _ = std::io::stdout().flush();
    if !ui::unanswered(snap).is_empty() || !ui::not_asked(snap).is_empty() || args.microsoft {
        eprintln!();
        remarks(snap, args);
    }
    ups.into_iter().filter(|u| u.support == Support::Supported).collect()
}

/// Only what can be chosen has a number.
fn updates_table(ups: &[&Update]) -> Vec<Line<'static>> {
    let w = cells();
    let c = Cols::of(ups, w - 6);
    let mut v = vec![];
    let mut last = None;
    for (i, u) in ups.iter().enumerate() {
        let s = Section::of(u);
        if last != Some(s) {
            v.extend([Line::default(), Line::from(bold(s.title()))]);
            last = Some(s);
        }
        let by_hand = s == Section::ByHand;
        let number = if by_hand { " ".repeat(6) } else { format!("{:>4}  ", i + 1) };
        let mut row = vec![muted(number)];
        row.extend(c.noted(c.row(text(u.name.clone()), &u.current, &u.latest), ui::note(u)));
        v.push(Line::from(row));
        // The same advice for a run of packages is printed once, below them.
        if by_hand && let Some(h) = u.hint.as_ref().filter(|h| ups.get(i + 1).and_then(|n| n.hint.as_ref()) != Some(h)) {
            v.extend(ui::wrap(h, w - 8).into_iter().map(|l| indent(8, Line::from(muted(l)))));
        }
    }
    v
}

pub fn list(cfg: Config, args: &Args) -> i32 {
    let ctx = Ctx::system(cfg);
    let snap = scan(&ctx, &providers::registry(), args);
    let items: Vec<&Installed> = snap.installed.iter().filter(|i| in_scope(args, i.category, &i.name)).collect();
    if args.json {
        println!("{}", serde_json::to_string_pretty(&items).unwrap());
        remarks(&snap, args);
        return 0;
    }
    for cat in Category::ALL {
        let mut v: Vec<&&Installed> = items.iter().filter(|i| i.category == cat).collect();
        if v.is_empty() {
            continue;
        }
        v.sort_by_key(|i| i.name.to_lowercase());
        println!("\n{} {}", strong(cat.title()), dim(v.len().to_string()));
        for i in v {
            println!("  {} {} {}{}", ui::fit(&i.name, 30), ui::fit(ui::ver(&i.version), 16), dim(&i.source), i.note.as_ref().map(|n| dim(format!(", {n}"))).unwrap_or_default());
        }
    }
    remarks(&snap, args);
    0
}

pub fn health(cfg: Config, args: &Args) -> i32 {
    let ctx = Ctx::system(cfg);
    let snap = scan(&ctx, &providers::registry(), args);
    let rep = health::check(&ctx, &snap);
    if args.json {
        println!("{}", serde_json::to_string_pretty(&rep).unwrap());
        return 0;
    }
    let (look, know): (Vec<&HealthIssue>, Vec<&HealthIssue>) = rep.issues.iter().filter(|i| i.severity != Severity::Healthy).partition(|i| i.severity <= Severity::Warning);
    say(bold(match look.len() {
        0 => "Nothing needs your attention".into(),
        n => format!("{} to look at", count(n, "thing")),
    }));
    for (title, v) in [("Look at these", look), ("Good to know", know)] {
        if v.is_empty() {
            continue;
        }
        println!("\n{}", strong(title));
        for i in v {
            let mark = match i.severity {
                Severity::Critical => Span::styled("✗ ", BAD),
                Severity::Warning => Span::styled("! ", WARN),
                _ => muted("· "),
            };
            say(Line::from(vec![mark, text(i.title.clone())]));
            ui::facts(&ui::issue(i), cells() - 4).into_iter().for_each(|l| say(indent(4, l)));
        }
    }
    println!("\n{} passed. Upkeep never changes these things for you.", count(rep.count(Severity::Healthy), "other check"));
    0
}

// ---------- history ----------

pub fn history(cfg: Config, args: &Args) -> i32 {
    let h = History::open();
    let (recs, bad) = h.load();
    if bad > 0 {
        remark(WARN, &format!("{} of the history could not be read and were skipped.", count(bad, "line")));
    }
    if let Some(id) = args.show.as_ref().or(args.undo.as_ref()) {
        let Some(r) = recs.iter().find(|r| r.id == *id) else {
            oops(&format!("There is no change with id {id}. `upkeep history` lists them."));
            return 1;
        };
        return if args.undo.is_some() { undo(cfg, r, &h) } else { show_record(r, &recs, args.json) };
    }
    let f = history::Filter { category: args.categories.first().copied(), search: args.search.clone(), failed_only: args.failed };
    let mut rows = history::filter(&recs, &f);
    if !args.all {
        rows.truncate(args.limit);
    }
    if args.json {
        println!("{}", serde_json::to_string_pretty(&rows).unwrap());
        return 0;
    }
    if rows.is_empty() {
        println!("{}", if recs.is_empty() { "Nothing here yet." } else { "No change matches." });
        return 0;
    }
    let ids = rows.iter().map(|r| ui::width(&r.id)).max().unwrap_or(0);
    let c = Cols::new(rows.iter().map(|r| (r.name.as_str(), r.from.as_str(), r.to.as_str())), cells() - ids - 11, 13);
    let mut last = String::new();
    for r in rows {
        let (day, time) = ui::day(r.date);
        if day != last {
            println!("{}{}", if last.is_empty() { "" } else { "\n" }, strong(&day));
            last = day;
        }
        let mut line = vec![ui::glyph(&r.outcome), muted(format!(" {} ", ui::fit(&r.id, ids))), text(format!("{time}  "))];
        line.extend(c.noted(c.row(text(r.name.clone()), &r.from, &r.to), text(ui::ending(r))));
        say(line);
    }
    println!("\n{}", dim("Details: upkeep history --show ID. Undo: upkeep history --undo ID."));
    0
}

fn show_record(r: &history::Record, recs: &[history::Record], json: bool) -> i32 {
    if json {
        println!("{}", serde_json::to_string_pretty(r).unwrap());
        return 0;
    }
    let mut title = vec![bold(format!("{} ", r.name))];
    title.extend(ui::pair(&r.from, &r.to));
    say(title);
    let mut facts = ui::record(r);
    let prev = history::previous_versions(recs, &r.provider, &r.name);
    if !prev.is_empty() {
        facts.push(ui::fact("Before", prev.join(", ")));
    }
    ui::facts(&facts, cells()).into_iter().for_each(say);
    if !r.output_tail.is_empty() {
        println!("\n{}", strong("Last output"));
        r.output_tail.iter().for_each(|l| println!("  {l}"));
    }
    0
}

fn undo(cfg: Config, r: &history::Record, h: &History) -> i32 {
    let Some(cmd) = &r.rollback else {
        oops(&format!("This change to {} can't be undone.", r.name));
        return 1;
    };
    paragraph(&format!("{} goes back from {} to {}. Upkeep runs: {}", r.name, ui::ver(&r.to), ui::ver(&r.from), cmd.join(" ")));
    if !is_yes(&prompt("Undo? [y/N] ")) {
        println!("Nothing was changed.");
        return 0;
    }
    match executor::rollback(&Ctx::system(cfg), &providers::registry(), r, true, h, &|l| println!("  {}", dim(l))) {
        Ok(n) => {
            let what = if n.outcome == "success" { format!("{} is back to {}.", n.name, n.to) } else { format!("Undo of {} {}: {}", n.name, ui::word(&n.outcome), n.detail.unwrap_or_default()) };
            say(vec![ui::glyph(&n.outcome), text(format!(" {what}"))]);
            i32::from(n.outcome == "failed")
        }
        Err(e) => {
            oops(&e);
            1
        }
    }
}

// ---------- plan ----------

/// The step's reason to be read again after choosing: nobody marked it, or it costs something.
fn second_thought(s: &Step) -> Option<String> {
    let mut why: Vec<String> = s.added().into_iter().collect();
    if s.update.requires_admin || s.update.requires_restart || Section::of(&s.update) == Section::MayBreak {
        why.extend(ui::reasons(&s.update));
    }
    (!why.is_empty()).then(|| why.join(", "))
}

pub fn plan(cfg: Config, args: &Args) -> i32 {
    let ctx = Ctx::system(cfg);
    let reg = providers::registry();
    let snap = scan(&ctx, &reg, args);
    let sel: Vec<Update> = snap.updates.iter().filter(|u| in_scope(args, u.category, &u.name)).cloned().collect();
    let plan = planner::build(&sel, &snap.updates, &reg);
    if args.json {
        println!("{}", serde_json::to_string_pretty(&plan).unwrap());
        remarks(&snap, args);
        return 0;
    }
    if plan.steps.is_empty() {
        offer(&snap, args);
        return 0;
    }
    say(bold(format!("Installing all of this would change {}, in this order", count(plan.steps.len(), "package"))));
    print_costs(&plan);
    println!();
    let c = Cols::of(&plan.steps.iter().map(|s| &s.update).collect::<Vec<_>>(), cells() - 6);
    for (i, s) in plan.steps.iter().enumerate() {
        let u = &s.update;
        let mut row = vec![muted(format!("{:>4}  ", i + 1))];
        row.extend(c.noted(c.row(text(u.name.clone()), &u.current, &u.latest), second_thought(s).map_or(ui::note(u), text)));
        say(row);
    }
    updates_table(&plan.manual.iter().collect::<Vec<_>>()).into_iter().for_each(say);
    println!("\nNothing was changed. Next: {}", strong("upkeep update"));
    remarks(&snap, args);
    0
}

fn print_costs(plan: &Plan) {
    paragraph(&ui::costs(plan).join(" "));
    plan.warnings.iter().for_each(|w| remark(WARN, w));
}

// ---------- update ----------

fn prompt(q: &str) -> String {
    print!("{q}");
    let _ = std::io::stdout().flush();
    let mut s = String::new();
    let _ = std::io::stdin().lock().read_line(&mut s);
    s.trim().to_string()
}

fn is_yes(a: &str) -> bool {
    matches!(a.to_lowercase().as_str(), "y" | "yes" | "s" | "si" | "sì")
}

/// "routine", "all", "1,3-5", names, and "-" before any of them to leave it out: "all -3 -node".
/// `ups` as numbered on screen. Anything not understood is an error, never ignored.
fn parse_selection(s: &str, ups: &[&Update]) -> Result<Vec<usize>, String> {
    let n = ups.len();
    let up_to = |last: Section| (0..n).filter(|&i| Section::of(ups[i]) <= last).collect::<Vec<_>>();
    let find = |tok: &str| -> Result<Vec<usize>, String> {
        match tok.to_lowercase().as_str() {
            "routine" => return Ok(up_to(Section::Routine)),
            "all" => return Ok(up_to(Section::ReadFirst)),
            _ => {}
        }
        let named: Vec<usize> = (0..n).filter(|&i| ups[i].name.eq_ignore_ascii_case(tok)).collect();
        match named.len() {
            0 => {}
            1 => return Ok(named),
            _ => return Err(format!("`{tok}` is in the list more than once: use its number.")),
        }
        let (a, b) = tok.split_once('-').unwrap_or((tok, tok));
        let (Ok(a), Ok(b)) = (a.parse::<usize>(), b.parse::<usize>()) else {
            return Err(format!("I didn't understand `{tok}`: use `routine`, `all`, names, or numbers like 1,3-5."));
        };
        if a == 0 || b > n || a > b {
            return Err(format!("`{tok}` is not in the list: use numbers from 1 to {n}."));
        }
        Ok((a - 1..b).collect())
    };
    let toks: Vec<&str> = s.split([',', ' ']).filter(|t| !t.is_empty()).collect();
    let (out, add): (Vec<&str>, Vec<&str>) = toks.into_iter().partition(|t| t.starts_with('-'));
    if add.is_empty() && !out.is_empty() {
        return Err(format!("Say what to start from, for example `all {}`.", out[0]));
    }
    let mut v = vec![];
    for t in add {
        v.extend(find(t)?);
    }
    for t in out {
        let gone = find(&t[1..])?;
        v.retain(|i| !gone.contains(i));
    }
    v.sort();
    v.dedup();
    Ok(v)
}

pub fn update(cfg: Config, args: &Args) -> i32 {
    if !std::io::stdin().is_terminal() {
        oops("`upkeep update` needs a terminal: nothing is installed without your answer.");
        return 2;
    }
    let ctx = Ctx::system(cfg);
    let reg = providers::registry();
    let snap = scan(&ctx, &reg, args);
    let ups = offer(&snap, args);
    if ups.is_empty() {
        return 0;
    }
    println!("\n{}", strong("Install which ones?"));
    paragraph("Type `routine`, `all` (without what may break your projects), names, or numbers like 1,3-5. Leave some out with a minus: `all -3`. Enter alone cancels.");
    let chosen: Vec<Update> = loop {
        let s = prompt("> ");
        if s.is_empty() {
            println!("Nothing was changed.");
            return 0;
        }
        match parse_selection(&s, &ups) {
            Ok(v) if v.is_empty() => oops("That leaves nothing to install."),
            Ok(v) => break v.into_iter().map(|i| ups[i].clone()).collect(),
            Err(e) => oops(&e),
        }
    };
    let plan = planner::build(&chosen, &snap.updates, &reg);
    println!();
    print_costs(&plan);
    // The choice above is the consent. Ask again only about what it did not show.
    let again: Vec<(&Step, String)> = plan.steps.iter().filter_map(|s| Some((s, second_thought(s)?))).collect();
    if !again.is_empty() || !plan.ignored.is_empty() {
        if !again.is_empty() {
            println!("\n{}", strong("Before you say yes"));
        }
        let c = Cols::of(&again.iter().map(|(s, _)| &s.update).collect::<Vec<_>>(), cells() - 2);
        for (s, why) in &again {
            let u = &s.update;
            // The reason is why this is asked: whole, on its own line when the column is too short.
            let fits = ui::width(why) <= c.note;
            say(indent(2, Line::from(c.noted(c.row(text(u.name.clone()), &u.current, &u.latest), text(if fits { why.clone() } else { String::new() })))));
            if !fits {
                ui::wrap(why, cells() - 6).into_iter().for_each(|l| say(indent(6, Line::from(text(l)))));
            }
        }
        if !is_yes(&prompt(&format!("\nInstall {}? [y/N] ", count(plan.steps.len(), "update")))) {
            println!("Nothing was changed.");
            return 0;
        }
    }
    let steps = plan.steps;
    let run = match executor::begin(&steps) {
        Ok(r) => r,
        Err(e) => {
            oops(&e);
            return 1;
        }
    };
    let out = run_in_terminal(&ctx, &reg, &steps, args.plain);
    drop(run);
    report(&out)
}

extern "C" fn on_sigint(_: libc::c_int) {
    executor::INTERRUPTED.store(true, Ordering::SeqCst);
}

/// The run as the terminal shows it: a line stays for every update that ended, and below them a few
/// lines that are drawn again and again say what is running.
struct Screen {
    run: Progress,
    cols: Cols,
    live: bool,
    /// Lines of the moving part on screen now.
    drawn: usize,
    /// The step that has the terminal and may be asking for the password: only its output is printed.
    lent: Option<usize>,
    /// What the other steps did meanwhile.
    held: Vec<Event>,
    told_stop: bool,
}

impl Screen {
    fn new(steps: &[Step], live: bool) -> Screen {
        Screen { run: Progress::new(steps), cols: ui::run_cols(steps, cells()), live, drawn: 0, lent: None, held: vec![], told_stop: false }
    }

    /// shortcut: a window made narrower wraps the old lines and leaves some behind, count wrapped lines if it bothers.
    fn erase(&mut self) -> String {
        match std::mem::take(&mut self.drawn) {
            0 => String::new(),
            n => format!("\r\x1b[{n}A\x1b[J"),
        }
    }

    /// In one write, or the terminal shows it half done.
    fn draw(&mut self, tick: usize) {
        let mut out = self.erase();
        if self.live && self.lent.is_none() {
            let rows = terminal::size().map_or(24, |(_, h)| h as usize);
            let lines = running(&self.run, cells() - 1, rows.saturating_sub(2), tick, executor::INTERRUPTED.load(Ordering::SeqCst));
            self.drawn = lines.len();
            lines.iter().for_each(|l| out += &format!("{}\n", ui::ansi(l, color(true))));
        }
        print!("{out}");
        let _ = std::io::stdout().flush();
    }

    fn event(&mut self, e: Event) {
        let of = |i: usize| match &e {
            Event::Phase(g, _) | Event::Line(g, _) => g.contains(&i),
            Event::Current(k) | Event::Terminal(k, _) | Event::Bytes(k, ..) | Event::Finished(k, ..) => *k == i,
        };
        if self.lent.is_some_and(|i| !of(i)) {
            return self.held.push(e);
        }
        let back = matches!(e, Event::Terminal(_, false));
        print!("{}", self.erase());
        match &e {
            Event::Terminal(i, lent) => {
                self.lent = lent.then_some(*i);
                if *lent {
                    let name = &self.run.steps[*i].update.name;
                    println!("{}", strong(format!("{name}: type your Mac password if asked. Ctrl-C stops it at once.")));
                }
            }
            Event::Line(_, l) if self.lent.is_some() => println!("  {}", dim(l.trim_end())),
            Event::Phase(g, p @ (Phase::Downloading | Phase::Installing)) if !self.live && self.run.tasks[g[0]].phase != *p => {
                let who: Vec<&str> = g.iter().map(|&i| self.run.steps[i].update.name.as_str()).collect();
                println!("{}: {}", if *p == Phase::Downloading { "downloading" } else { "installing" }, who.join(", "));
            }
            _ => {}
        }
        let ended = if let Event::Finished(i, ..) = &e { Some(*i) } else { None };
        self.run.apply(e);
        if let Some(i) = ended {
            say(ui::step_line(&self.run, i, &self.cols, cells() - 1, 0));
        }
        self.draw(0);
        if back {
            // Another step may take the terminal in there: what follows is held again.
            std::mem::take(&mut self.held).into_iter().for_each(|e| self.event(e));
        }
    }

    fn tick(&mut self, tick: usize) {
        if self.lent.is_some() {
            return;
        }
        if self.live {
            if tick.is_multiple_of(10) {
                ui::show_progress(&self.run);
            }
            self.draw(tick);
        } else if executor::INTERRUPTED.load(Ordering::SeqCst) && !std::mem::replace(&mut self.told_stop, true) {
            println!("stopping: what is running finishes, nothing new starts");
        }
    }
}

/// One line per running command, at most `h` lines, then the totals.
fn running(run: &Progress, w: usize, h: usize, tick: usize, stopping: bool) -> Vec<Line<'static>> {
    let commands = run.commands();
    let line = |g: &executor::Group| {
        let (name, state) = run.command(g);
        ui::spread(vec![ui::spinner(tick), bold(format!(" {name}  ")), text(state)], vec![muted(ui::secs(run.spent(g[0])))], w)
    };
    let mut v: Vec<Line> = commands.iter().take(h.saturating_sub(1)).map(line).collect();
    let bad = run.count("failed");
    let totals = format!("{} of {} done{}  {}", run.finished(), run.steps.len(), if bad > 0 { format!(", {bad} failed") } else { String::new() }, ui::secs(run.time()));
    let hint = if stopping { "Stopping: nothing new starts" } else { "Ctrl-C stops after what is running" };
    v.push(ui::spread(vec![text(totals)], vec![muted(hint)], w));
    v
}

/// Run steps in the plain terminal: `sudo` asks for your password the normal way, Ctrl-C stops after
/// the running steps.
pub fn run_in_terminal(ctx: &Ctx, reg: &[Box<dyn Provider>], steps: &[Step], plain: bool) -> Progress {
    executor::INTERRUPTED.store(false, Ordering::SeqCst);
    unsafe { libc::signal(libc::SIGINT, on_sigint as *const () as libc::sighandler_t) };
    let live = !plain && std::io::stdout().is_terminal() && std::env::var("TERM").is_ok_and(|t| t != "dumb");
    let screen = Mutex::new(Screen::new(steps, live));
    let over = AtomicBool::new(false);
    println!();
    let out = std::thread::scope(|s| {
        s.spawn(|| {
            let mut tick = 0;
            while !over.load(Ordering::SeqCst) {
                screen.lock().unwrap().tick(tick);
                tick += 1;
                std::thread::sleep(Duration::from_millis(100));
            }
        });
        let out = executor::execute(ctx, reg, steps, true, &Control::default(), &History::open(), &|e| screen.lock().unwrap().event(e));
        over.store(true, Ordering::SeqCst);
        out
    });
    unsafe { libc::signal(libc::SIGINT, libc::SIG_DFL) };
    // The app can start another run after this one.
    executor::INTERRUPTED.store(false, Ordering::SeqCst);
    let mut s = screen.into_inner().unwrap();
    print!("{}", s.erase());
    s.run.finish(out);
    if live {
        ui::clear_progress();
        ui::notify_end(&s.run);
    }
    s.run
}

/// How it went, what failed last and in full. Returns the exit code.
pub fn report(run: &Progress) -> i32 {
    let w = cells();
    println!();
    say(vec![bold(ui::capital(&run.summary())), muted(format!("  in {}", ui::secs(run.time())))]);
    let restart = run.needs_restart();
    if !restart.is_empty() {
        remark(WARN, &format!("Restart your Mac to finish: {}. Upkeep never restarts it for you.", ui::names(&restart, 3)));
    }
    // Worst last: that is what is still on screen at the end.
    for key in ui::ENDINGS.iter().rev().filter(|k| !matches!(**k, "success" | "already-current")) {
        let ended: Vec<usize> = (0..run.steps.len()).filter(|&i| run.tasks[i].outcome.as_ref().is_some_and(|o| o.key() == *key)).collect();
        if ended.is_empty() {
            continue;
        }
        println!("\n{}", strong(ui::capital(ui::word(key))));
        for i in ended {
            let (u, t) = (&run.steps[i].update, &run.tasks[i]);
            let o = t.outcome.as_ref().unwrap();
            say(vec![ui::glyph(key), text(format!(" {}", u.name))]);
            if !matches!(o, Outcome::NotRun) {
                ui::wrap(&o.detail(), w - 4).into_iter().for_each(|l| say(indent(4, Line::from(text(l)))));
            }
            let Some(r) = t.record.as_ref().filter(|_| matches!(o, Outcome::Failed(_))) else { continue };
            println!("    {}", dim(format!("$ {}", r.command.join(" "))));
            r.output_tail[r.output_tail.len().saturating_sub(10)..].iter().for_each(|l| println!("    {}", dim(l.trim_end())));
            println!("    All of it: upkeep history --show {}", r.id);
        }
    }
    i32::from(run.count("failed") > 0)
}

pub fn doctor(cfg: Config) -> i32 {
    let ok = |b: bool| if b { show(GOOD, "✓") } else { show(BAD, "✗") };
    let exe = std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    let ctx = Ctx::system(cfg.clone());
    let on_path = ctx.runner.which("upkeep");
    let same = on_path.as_ref().and_then(|p| std::fs::canonicalize(p).ok()) == std::fs::canonicalize(&exe).ok();
    let root = config::root();
    let writable = std::fs::create_dir_all(&root).is_ok() && providers::writable(&root.to_string_lossy());
    let (recs, bad) = History::open().load();
    let mut fails = 0;
    let mut line = |good: bool, what: &str, detail: String| {
        fails += i32::from(!good);
        println!("  {} {} {}", ok(good), ui::fit(what, 22), dim(detail));
    };
    println!("{} {}\n", strong("upkeep doctor"), dim(format!("v{}", crate::model::VERSION)));
    line(true, "binary", exe.clone());
    line(std::env::consts::ARCH == "aarch64", "architecture", format!("{} (native Apple Silicon build: {})", std::env::consts::ARCH, std::env::consts::ARCH == "aarch64"));
    line(same, "`upkeep` on PATH", on_path.unwrap_or_else(|| "not found — add the install dir to PATH".into()));
    line(writable, "data directory", root.display().to_string());
    line(Config::load().is_ok(), "config", format!("{} (valid JSON)", config::path(config::CONFIG).display()));
    line(bad == 0, "history", format!("{} records, {bad} unreadable lines", recs.len()));
    line(std::io::stdout().is_terminal(), "terminal", format!("TERM={}", std::env::var("TERM").unwrap_or_default()));
    let src = std::fs::read_to_string(config::path(config::SOURCE)).unwrap_or_default();
    line(!src.trim().is_empty(), "self-update source", if src.trim().is_empty() { "not recorded (install with install.sh)".into() } else { format!("{} (auto-update {})", src.trim(), if cfg.auto_self_update { "on" } else { "off" }) });
    println!("\n{}", strong("Providers"));
    for p in providers::registry() {
        let en = cfg.enabled(p.id());
        let av = p.available(&ctx);
        let state = if !en { dim("disabled") } else if av { "available".into() } else { dim("not installed") };
        println!("  {} {} {} {state}", if av && en { show(GOOD, "●") } else { dim("○") }, ui::fit(p.name(), 24), dim(ui::fit(p.category().title(), 14)));
    }
    if fails == 0 { 0 } else { 1 }
}

pub fn self_update() -> i32 {
    let src = std::fs::read_to_string(config::path(config::SOURCE)).unwrap_or_default();
    let src = src.trim();
    if src.is_empty() || !std::path::Path::new(src).join("Cargo.toml").exists() {
        eprintln!("Source directory unknown. Re-run ./install.sh from the Upkeep repository.");
        return 1;
    }
    let git = std::path::Path::new(src).join(".git").exists();
    println!("Self-update from {src}:\n  {}  cargo build --release\n  install over {}", if git { "git pull --ff-only" } else { "(no git: rebuild local sources)" }, std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default());
    if !is_yes(&prompt("Proceed? [y/N] ")) {
        return 0;
    }
    let run = |args: &[&str]| std::process::Command::new(args[0]).args(&args[1..]).current_dir(src).status().is_ok_and(|s| s.success());
    if git && !run(&["git", "pull", "--ff-only"]) {
        eprintln!("{} git pull failed; nothing installed.", show(BAD, "✗"));
        return 1;
    }
    if !run(&["./install.sh"]) {
        eprintln!("{} build/install failed; previous version kept.", show(BAD, "✗"));
        return 1;
    }
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::planner::Risk;

    fn up(name: &str, provider: &str, cur: &str, new: &str) -> Update {
        Update { name: name.into(), provider: provider.into(), current: cur.into(), latest: new.into(), support: Support::Supported, command: Some(vec!["true".into()]), ..Default::default() }
    }

    #[test]
    fn selection_by_word_number_and_name() {
        let mut v = [up("gh", "homebrew", "1.0", "1.1"), up("visual-studio-code", "homebrew", "1.0", "1.1"), up("ffmpeg", "homebrew", "7.0", "8.0"), up("node", "homebrew", "24.0", "25.0"), up("node", "npm", "24.0", "25.0")];
        (v[3].is_runtime, v[4].is_runtime) = (true, true);
        let ups: Vec<&Update> = v.iter().collect();
        let sel = |s: &str| parse_selection(s, &ups);
        assert_eq!(sel("routine").unwrap(), [0, 1]);
        assert_eq!(sel("all").unwrap(), [0, 1, 2], "never what may break projects");
        assert_eq!(sel("all 4").unwrap(), [0, 1, 2, 3], "that is chosen by hand");
        assert_eq!(sel("1,3-4 3").unwrap(), [0, 2, 3]);
        assert_eq!(sel("GH, visual-studio-code").unwrap(), [0, 1], "a dash in a name is not a range");
        assert_eq!(sel("-1 all -visual-studio-code").unwrap(), [2]);
        assert_eq!(sel("1-4 -2-3").unwrap(), [0, 3]);
        assert_eq!(sel("1 -1").unwrap(), [0; 0]);
        for bad in ["0", "6", "3-1", "x", "-1", "node", "all -x", "1-", "--"] {
            assert!(sel(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn asked_again_only_about_what_the_list_did_not_settle() {
        let step = |u: Update, by: Option<&str>| Step { update: u, risk: Risk::Low, reasons: vec![], linked_by: by.map(String::from), stage: 0 };
        assert_eq!(second_thought(&step(up("gh", "homebrew", "1.0", "1.1"), None)), None);
        assert_eq!(second_thought(&step(up("ffmpeg", "homebrew", "7.0", "8.0"), None)), None);
        assert_eq!(second_thought(&step(up("x264", "homebrew", "1.0", "1.1"), Some("ffmpeg"))).unwrap(), "added, it is updated together with ffmpeg");
        let mut u = up("macOS", "softwareupdate", "27.1", "27.2");
        u.requires_admin = true;
        assert!(second_thought(&step(u, None)).unwrap().contains("password"));
        let mut u = up("node", "homebrew", "24.0", "25.0");
        u.is_runtime = true;
        assert!(second_thought(&step(u, None)).is_some());
    }

    #[test]
    fn others_wait_while_a_step_has_the_terminal() {
        let steps: Vec<Step> = (0..3).map(|i| Step { update: up(&format!("p{i}"), "npm", "1.0", "1.1"), risk: Risk::Low, reasons: vec![], linked_by: None, stage: 0 }).collect();
        let mut s = Screen::new(&steps, false);
        let done = |i| Event::Finished(i, Outcome::Success("1.1".into()), Box::default());
        s.event(Event::Terminal(0, true));
        s.event(Event::Line([0].into(), "Password:".into()));
        s.event(done(1));
        s.event(Event::Terminal(2, true));
        s.event(Event::Line([2].into(), "mine".into()));
        assert_eq!((s.held.len(), s.run.finished(), s.run.log.len()), (3, 0, 1));
        s.event(Event::Terminal(0, false));
        assert!(s.lent == Some(2) && s.held.is_empty() && s.run.finished() == 1 && s.run.log.len() == 2, "shown in order, and the next one gets the terminal");
        s.event(done(0));
        s.event(Event::Terminal(2, false));
        assert!(s.lent.is_none() && s.run.finished() == 2);
    }

    #[test]
    fn the_moving_part_fits_the_window() {
        let steps: Vec<Step> = (0..12).map(|i| Step { update: up(&format!("a-package-with-a-long-name-{i}"), "npm", "1.0", "1.1"), risk: Risk::Low, reasons: vec![], linked_by: None, stage: 0 }).collect();
        let mut run = Progress::new(&steps);
        (0..12).for_each(|i| run.apply(Event::Phase([i].into(), Phase::Installing)));
        for w in [39, 79, 109] {
            let v = running(&run, w, 5, 0, false);
            assert_eq!(v.len(), 5);
            assert!(v.iter().all(|l| l.width() <= w), "{v:?}");
            assert!(v[4].to_string().starts_with("0 of 12 done"));
        }
        assert!(running(&run, 80, 20, 0, true)[12].to_string().contains("Stopping"));
    }
}

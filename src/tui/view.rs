//! Drawing. No boxes except questions: hairlines and one left edge hold the page together,
//! so nothing depends on colour alone.

use super::*;
use crate::ui::{ACCENT, BAD, BOLD, Cols, MUTED, WARN, bold, count, muted, spread, text};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};

/// Where text starts on every screen: the cursor lives in the margin.
const EDGE: u16 = 3;
/// From here the details go beside the list.
const WIDE: u16 = 110;

pub fn draw(f: &mut Frame, app: &mut App) {
    let a = f.area();
    if a.width < 40 || a.height < 10 {
        return f.render_widget(Paragraph::new("Upkeep needs a window of at least 40 x 10."), a);
    }
    let gap = u16::from(a.height >= 20);
    let [head, _, body, message, foot] =
        Layout::vertical([Constraint::Length(2), Constraint::Length(gap), Constraint::Min(1), Constraint::Length(1), Constraint::Length(1)]).areas(a);
    header(f, head, app);
    if app.reader.is_some() {
        reader(f, body, app);
    } else {
        match app.tab {
            Tab::Updates if app.exec.is_some() => run_screen(f, body, app),
            Tab::Updates if app.plan.is_some() => review(f, body, app),
            Tab::Updates => updates(f, body, app),
            Tab::History => history(f, body, app),
            Tab::Health => health(f, body, app),
            Tab::Settings => settings(f, body, app),
        }
    }
    let say = if let Some((s, _)) = app.status.as_ref().filter(|(_, t)| t.elapsed() < Duration::from_secs(8)) {
        Line::from(vec![Span::styled("› ", ACCENT), text(s.clone())])
    } else if let Some(n) = &app.undoing {
        Line::from(vec![ui::spinner(app.tick), text(format!(" Undoing the change to {n}…"))])
    } else {
        Line::default()
    };
    f.render_widget(ui::clip(say, a.width as usize - 4), inset(message));
    footer(f, foot, app);
    if app.modal.is_some() {
        dialog(f, a, app);
    }
}

fn inset(r: Rect) -> Rect {
    Rect { x: r.x + EDGE, width: r.width.saturating_sub(EDGE + 1), ..r }
}

fn hairline(w: usize) -> Span<'static> {
    muted("─".repeat(w))
}

// ---------- frame around every screen ----------

fn header(f: &mut Frame, r: Rect, app: &App) {
    let w = r.width as usize;
    let mut left = vec![Span::raw(" ".repeat(EDGE as usize)), bold("upkeep"), Span::raw("   ")];
    let (mut from, mut len) = (0, 0);
    let at = Tab::ALL.iter().position(|t| *t == app.tab).unwrap_or(0);
    if w < 60 {
        from = 12;
        len = app.tab.title().len();
        left.push(bold(app.tab.title()));
        left.push(muted(format!("  {} of 4", at + 1)));
    } else {
        let mut x = 12;
        for (i, t) in Tab::ALL.iter().enumerate() {
            let label = format!("{} {}", i + 1, t.title());
            if i == at {
                (from, len) = (x, label.len());
            }
            x += label.len() + 3;
            left.push(if i == at { bold(label) } else { text(label) });
            left.push(Span::raw("   "));
        }
    }
    let busy = |s: String| vec![ui::spinner(app.tick), text(format!(" {s}"))];
    let mut right = match &app.exec {
        Some(x) if !x.run.is_done() => busy(format!("installing {} of {}", x.run.finished(), x.run.steps.len())),
        _ if app.scanning() => busy(format!("checking, {} to go", app.waiting.len())),
        _ if app.snap.date > 0 => vec![muted(format!("checked {}", config::ago(app.snap.date)))],
        _ => vec![],
    };
    right.push(Span::raw(" "));
    let rule = Line::from(vec![hairline(from), Span::styled("━".repeat(len), ACCENT), hairline(w.saturating_sub(from + len))]);
    f.render_widget(Paragraph::new(vec![spread(left, right, w), rule]), r);
}

fn footer(f: &mut Frame, r: Rect, app: &App) {
    let keys: &[(&str, &str)] = if app.modal.is_some() {
        &[]
    } else if app.input.is_some() {
        &[("enter", "keep"), ("esc", "clear")]
    } else if let Some(r) = &app.reader {
        if r.record.as_ref().is_some_and(|r| r.rollback.is_some()) { &[("esc", "back"), ("↑↓", "scroll"), ("u", "undo")] } else { &[("esc", "back"), ("↑↓", "scroll")] }
    } else {
        match (app.tab, &app.exec, &app.plan) {
            (Tab::Updates, Some(x), _) if !x.run.is_done() => &[("esc", "stop"), ("s", "skip this one"), ("↑↓", "choose"), ("pgup/pgdn", "output")],
            (Tab::Updates, Some(x), _) if !x.run.failed().is_empty() => &[("t", "try the failed ones again"), ("enter", "done"), ("pgup/pgdn", "output")],
            (Tab::Updates, Some(_), _) => &[("enter", "done"), ("↑↓", "choose"), ("pgup/pgdn", "output")],
            (Tab::Updates, _, Some(_)) => &[("i", "install"), ("esc", "back"), ("↑↓", "choose")],
            (Tab::Updates, ..) if app.snap.updates.is_empty() => &[("r", "check again"), ("q", "quit")],
            (Tab::Updates, ..) if !app.usearch.is_empty() => &[("enter", "review"), ("space", "mark"), ("esc", "show all")],
            (Tab::Updates, ..) => &[("enter", "review"), ("space", "mark"), ("a", "all"), ("/", "search"), ("r", "check again")],
            (Tab::History, ..) => &[("enter", "read"), ("u", "undo"), ("f", "only failed"), ("/", "search")],
            (Tab::Health, ..) => &[("enter", "read"), ("r", "check again")],
            (Tab::Settings, ..) => &[("space", "change"), ("↑↓", "choose")],
        }
    };
    let area = inset(r);
    let w = area.width as usize;
    let mut left: Vec<Span> = vec![];
    for (k, what) in keys {
        let more = [Span::styled(k.to_string(), ACCENT.patch(BOLD)), text(format!(" {what}   "))];
        // `? help` is always there: hints that don't fit go, from the last.
        if left.iter().chain(&more).map(Span::width).sum::<usize>() + 6 > w {
            break;
        }
        left.extend(more);
    }
    let help = if app.modal.is_some() { vec![] } else { vec![Span::styled("?", ACCENT.patch(BOLD)), text(" help")] };
    f.render_widget(spread(left, help, w), area);
}

/// The question on screen. The only box.
fn dialog(f: &mut Frame, a: Rect, app: &App) {
    let running = app.exec.as_ref().map_or(String::new(), Exec::running);
    let (title, body, yes, no) = match app.modal.as_ref().unwrap() {
        Modal::Stop => ("Stop installing?", format!("Nothing new starts. What is running finishes first: {running}. That can take a while."), "stop after these", "keep installing"),
        Modal::Quit if app.installing() => ("Quit Upkeep?", format!("What is running finishes first: {running}. Then Upkeep closes. The rest is not installed."), "finish these, then quit", "keep installing"),
        Modal::Quit => ("Quit Upkeep?", "An undo is running. Upkeep closes when it is finished.".into(), "finish it, then quit", "stay"),
        Modal::Undo(r) => ("Undo this change?", format!("{} goes back from {} to {}. Upkeep runs: {}", r.name, ui::ver(&r.to), ui::ver(&r.from), r.rollback.iter().flatten().cloned().collect::<Vec<_>>().join(" ")), "undo", "cancel"),
        Modal::HighRisk(v) => (
            "Install these too?",
            format!("{} may break your projects. You did not choose {}, but another update needs {}.", ui::names(v, 4), if v.len() == 1 { "it" } else { "them" }, if v.len() == 1 { "it" } else { "them" }),
            "install everything",
            "go back",
        ),
    };
    let w = 60.min(a.width - 2);
    let inner = w as usize - 6;
    let mut lines: Vec<Line> = ui::wrap(&body, inner).into_iter().map(|l| Line::from(text(l))).collect();
    lines.push(Line::default());
    let key = |k: &str, what: &str| [Span::styled(k.to_string(), ACCENT.patch(BOLD)), text(format!(" {what}    "))];
    let answers: Vec<Span> = [key("y", yes), key("n", no)].concat();
    if Line::from(answers.clone()).width() <= inner + 4 {
        lines.push(Line::from(answers));
    } else {
        lines.extend([Line::from(key("y", yes).to_vec()), Line::from(key("n", no).to_vec())]);
    }
    let h = (lines.len() as u16 + 4).min(a.height);
    let r = Rect { x: a.x + (a.width - w) / 2, y: a.y + (a.height - h) / 2, width: w, height: h };
    f.render_widget(Clear, r);
    let block = Block::new().borders(Borders::ALL).title(Line::from(bold(format!(" {title} "))));
    f.render_widget(block, r);
    f.render_widget(Paragraph::new(lines), Rect { x: r.x + 3, y: r.y + 2, width: inner as u16, height: h - 3 });
}

// ---------- lists ----------

/// One line of a list; lines of the same item move together.
struct Row {
    line: Line<'static>,
    item: Option<usize>,
}

fn row(item: usize, spans: Vec<Span<'static>>) -> Row {
    Row { line: Line::from(spans), item: Some(item) }
}

fn plain(line: impl Into<Line<'static>>) -> Row {
    Row { line: line.into(), item: None }
}

/// "Routine ─────────"
fn group(title: &str, style: Style, w: usize) -> Row {
    let t = format!("{title} ");
    let n = w.saturating_sub(ui::width(&t));
    plain(Line::from(vec![Span::styled(t, style), hairline(n)]))
}

fn list(f: &mut Frame, r: Rect, rows: Vec<Row>, cur: &mut Cursor) {
    let (n, mut h) = (rows.len(), r.height as usize);
    if h == 0 {
        return;
    }
    let over = n > h;
    if over && h > 1 {
        h -= 1; // The last line says how much is hidden.
    }
    let mut first = rows.iter().position(|x| x.item == Some(cur.at)).unwrap_or(0);
    let mut last = rows.iter().rposition(|x| x.item == Some(cur.at)).unwrap_or(0);
    // What belongs to nobody comes along: the title above, or the end of the list.
    while first > 0 && rows[first - 1].item.is_none() {
        first -= 1;
    }
    if rows[last.min(n.saturating_sub(1))..].iter().skip(1).all(|x| x.item.is_none()) {
        last = n.saturating_sub(1);
    }
    cur.top = cur.top.max((last + 1).saturating_sub(h)).min(first).min(n.saturating_sub(h));
    let top = cur.top;
    let w = r.width as usize;
    let below = rows.iter().skip(top + h).filter_map(|x| x.item).collect::<HashSet<_>>().len();
    let above = rows.iter().take(top).filter_map(|x| x.item).collect::<HashSet<_>>().len();
    for (y, x) in rows.into_iter().skip(top).take(h).enumerate() {
        let on = x.item == Some(cur.at);
        let line = ui::clip(x.line, w.saturating_sub(EDGE as usize + 1));
        let area = Rect { x: r.x + EDGE, y: r.y + y as u16, width: r.width - EDGE - 1, height: 1 };
        f.render_widget(line, area);
        if on {
            f.render_widget(Span::styled("▌", ACCENT), Rect { x: r.x + 1, y: area.y, width: 1, height: 1 });
            // Inverse survives without colour; dim text would not be readable on it.
            f.buffer_mut().set_style(Rect { x: r.x + 2, width: r.width - 2, ..area }, Style::new().add_modifier(Modifier::REVERSED).remove_modifier(Modifier::DIM));
        }
    }
    if over {
        let more = [(above, "↑"), (below, "↓")].iter().filter(|(n, _)| *n > 0).map(|(n, a)| format!("{a} {n} more")).collect::<Vec<_>>().join("   ");
        f.render_widget(muted(more), Rect { x: r.x + EDGE, y: r.y + h as u16, width: r.width - EDGE, height: 1 });
    }
}

/// Lines above a list, then the list and the details of its row: beside it when there is room,
/// otherwise below, where `tall` lines are kept for them so the list never jumps.
fn page(f: &mut Frame, r: Rect, top: Vec<Line<'static>>, rows: impl FnOnce(usize) -> Vec<Row>, cur: &mut Cursor, tall: u16, detail: impl FnOnce(usize, bool) -> Vec<Line<'static>>) {
    let n = (top.len() as u16).min(r.height);
    f.render_widget(Paragraph::new(top), Rect { height: n, ..inset(r) });
    let r = Rect { y: r.y + n, height: r.height - n, ..r };
    let content = |w: u16| w.saturating_sub(EDGE + 1) as usize;
    if r.width >= WIDE {
        let dw = r.width * 2 / 5;
        let [l, line, d] = Layout::horizontal([Constraint::Min(1), Constraint::Length(1), Constraint::Length(dw)]).areas(r);
        list(f, l, rows(content(l.width)), cur);
        f.render_widget(Paragraph::new(vec![Line::from(muted("│")); r.height as usize]), line);
        f.render_widget(Paragraph::new(detail(dw as usize - 4, true)), Rect { x: d.x + 2, width: d.width - 3, ..d });
        return;
    }
    let tall = if r.height >= 9 { tall.min(r.height / 2 - 1) } else { 0 };
    let [l, line, d] = Layout::vertical([Constraint::Min(1), Constraint::Length(u16::from(tall > 0)), Constraint::Length(tall)]).areas(r);
    list(f, l, rows(content(l.width)), cur);
    if tall > 0 {
        f.render_widget(hairline(content(r.width)), inset(line));
        let mut v = detail(content(r.width), false);
        if v.len() > tall as usize {
            v.truncate(tall as usize);
            v.last_mut().unwrap().push_span(muted(" …"));
            let l = v.pop().unwrap();
            v.push(ui::clip(l, content(r.width)));
        }
        f.render_widget(Paragraph::new(v), inset(d));
    }
}

/// The sentence at the top of a screen, and what goes at the right edge.
fn headline(left: String, right: impl Into<String>, r: Rect) -> Line<'static> {
    spread(vec![bold(left)], vec![text(right)], inset(r).width as usize)
}

/// Warnings are read before the list: `!` and the text beside it.
fn warning(s: &str, w: usize) -> Vec<Line<'static>> {
    ui::wrap(s, w.saturating_sub(2)).into_iter().enumerate().map(|(i, l)| Line::from(vec![if i == 0 { Span::styled("! ", WARN.patch(BOLD)) } else { Span::raw("  ") }, text(l)])).collect()
}

/// A search takes the place of the headline while it is on.
fn search(typing: bool, q: &str, found: usize, all: usize, r: Rect) -> Option<Line<'static>> {
    let caret = if typing { "▏" } else { "" };
    (typing || !q.is_empty()).then(|| headline(format!("Search: {q}{caret}"), format!("{found} of {all}"), r))
}

/// Details of an update, with its name and versions as a title when they stand beside the list.
fn update_detail(u: &Update, extra: Vec<Fact>, w: usize, wide: bool) -> Vec<Line<'static>> {
    let about: Vec<Fact> = extra.into_iter().chain(ui::about(u)).collect();
    if !wide {
        return ui::facts_short(&about, w);
    }
    let mut v = vec![Line::from(bold(ui::fit(&u.name, ui::width(&u.name).min(w)))), Line::from(ui::pair(&u.current, &u.latest)), Line::default()];
    v.extend(ui::facts(&about, w));
    v
}

// ---------- Updates ----------

fn updates(f: &mut Frame, r: Rect, app: &mut App) {
    let w = inset(r).width as usize;
    let ups: Vec<Update> = app.visible_updates().into_iter().cloned().collect();
    let refs: Vec<&Update> = ups.iter().collect();
    let (scanning, all) = (app.scanning(), app.snap.updates.len());
    let failed = ui::unanswered(&app.snap);
    let title = match search(app.input == Some(InputTarget::Updates), &app.usearch, ups.len(), all, r) {
        Some(l) => l,
        None if scanning && all == 0 => headline("Checking for updates…".into(), "", r),
        None => {
            let marked = app.marked();
            headline(ui::verdict(&app.snap, &refs), if all > 0 { format!("{marked} marked") } else { String::new() }, r)
        }
    };
    let mut top = vec![title];
    if scanning && !app.waiting.is_empty() {
        let who: Vec<String> = app.waiting.iter().map(|(_, n)| n.clone()).collect();
        top.push(ui::clip(Line::from(vec![ui::spinner(app.tick), text(format!(" Still checking {}", ui::names(&who, 3)))]), w));
        if app.snap.date == 0 {
            top.push(Line::from(text("Upkeep installs nothing until you have seen the list and pressed i.")));
        }
    }
    if !failed.is_empty() {
        let who: Vec<String> = failed.iter().map(|(n, _)| n.clone()).collect();
        top.extend(warning(&format!("Could not check {}, so updates may be missing.{}", ui::names(&who, 3), if all > 0 { " The reasons are at the end." } else { "" }), w));
    }
    top.push(Line::default());

    let sel = app.sel.clone();
    let quiet = !scanning && all == 0;
    let (asked, ignored) = (ui::asked(&app.snap), app.snap.excluded);
    let rows = |w: usize| {
        let c = Cols::of(&refs, w - 4);
        let mut v = vec![];
        for s in Section::ALL {
            let mut titled = false;
            for (i, u) in refs.iter().enumerate().filter(|(_, u)| Section::of(u) == s) {
                if !std::mem::replace(&mut titled, true) {
                    v.push(group(s.title(), if s == Section::MayBreak { WARN } else { BOLD }, w));
                }
                let on = sel.contains(&u.id());
                let mark = if u.support != Support::Supported { text("    ") } else if on { Span::styled("[x] ", BOLD) } else { muted("[ ] ") };
                let mut line = vec![mark];
                line.extend(c.noted(c.row(text(u.name.clone()), &u.current, &u.latest), ui::note(u)));
                v.push(row(i, line));
            }
        }
        if refs.is_empty() && all > 0 {
            v.push(plain(text("No update has that in its name or source. Press esc to see them all.")));
        }
        if quiet {
            let mut say = vec![];
            if failed.is_empty() {
                say.push(format!("{} answered. The ones that are off or not installed are listed in Settings.", count(asked, "source")));
            } else {
                say.push("This does not mean your Mac is up to date. Check your connection, then press r.".into());
            }
            if ignored > 0 {
                say.push(format!("{} not shown because you ignored {}: see Settings.", count(ignored, "update"), if ignored == 1 { "it" } else { "them" }));
            }
            v.extend(say.iter().flat_map(|s| ui::wrap(s, w)).map(|l| plain(text(l))));
        }
        if !failed.is_empty() {
            v.push(group("Could not be checked", WARN, w));
            v.extend(ui::facts(&failed, w).into_iter().map(plain));
        }
        v
    };
    let current = refs.get(app.ucur.at).copied();
    let mut cur = std::mem::take(&mut app.ucur);
    page(f, r, top, rows, &mut cur, if refs.is_empty() { 0 } else { 4 }, |w, wide| current.map_or(vec![], |u| update_detail(u, vec![], w, wide)));
    app.ucur = cur;
}

fn review(f: &mut Frame, r: Rect, app: &mut App) {
    let w = inset(r).width as usize;
    let mut cur = std::mem::take(&mut app.pcur);
    let plan = app.plan.as_ref().unwrap();
    // What deserves reading comes first here.
    let mut steps: Vec<&Step> = plan.steps.iter().collect();
    steps.sort_by_key(|s| std::cmp::Reverse(Section::of(&s.update)));
    let mut top = vec![];
    if steps.is_empty() {
        top.push(headline("Nothing here that Upkeep can install".into(), "", r));
    } else {
        top.push(headline(format!("Install {}?", count(steps.len(), "update")), "nothing has been changed yet", r));
        top.extend(ui::wrap(&ui::costs(plan).join(" "), w).into_iter().map(|l| Line::from(text(l))));
    }
    for p in &plan.warnings {
        top.extend(warning(p, w));
    }
    top.push(Line::default());
    let added = |s: &Step| s.linked_by.as_ref().map(|by| format!("added, {by} needs it"));
    let rows = |w: usize| {
        let all: Vec<&Update> = steps.iter().map(|s| &s.update).chain(&plan.manual).collect();
        let c = Cols::of(&all, w);
        let mut v = vec![];
        for s in Section::ALL.into_iter().rev() {
            let mut titled = false;
            for (i, st) in steps.iter().enumerate().filter(|(_, st)| Section::of(&st.update) == s) {
                if !std::mem::replace(&mut titled, true) {
                    v.push(group(s.title(), if s == Section::MayBreak { WARN } else { BOLD }, w));
                }
                let u = &st.update;
                v.push(row(i, c.noted(c.row(text(u.name.clone()), &u.current, &u.latest), added(st).map_or(ui::note(u), text))));
            }
        }
        if !plan.manual.is_empty() {
            v.push(group("Not included, by hand", BOLD, w));
            for u in &plan.manual {
                v.push(plain(Line::from(c.row(text(u.name.clone()), &u.current, &u.latest))));
                v.extend(u.hint.iter().flat_map(|h| ui::wrap(h, w)).map(|l| plain(muted(l))));
            }
        }
        v
    };
    let current = steps.get(cur.at).copied();
    page(f, r, top, rows, &mut cur, if steps.is_empty() { 0 } else { 3 }, |w, wide| {
        current.map_or(vec![], |s| update_detail(&s.update, added(s).map(|a| ui::fact("", format!("Not chosen by you: {a}."))).into_iter().collect(), w, wide))
    });
    app.pcur = cur;
}

/// Live, then the result: the same rows, so the eye never has to start over.
fn run_screen(f: &mut Frame, r: Rect, app: &mut App) {
    let area = inset(r);
    let w = area.width as usize;
    let (tick, quitting) = (app.tick, app.quit);
    let x = app.exec.as_mut().unwrap();
    let run = &x.run;
    let (n, done) = (run.steps.len(), run.is_done());
    let time = ui::secs(run.time());
    let mut top = if done {
        vec![headline(capital(&run.summary()), format!("in {time}"), r)]
    } else {
        let bad = run.count("failed");
        let right = format!("{} of {n} done{}  {time}", run.finished(), if bad > 0 { format!(", {bad} failed") } else { String::new() });
        let left = if quitting {
            format!("Upkeep closes after {}", x.running())
        } else if x.control.aborted() {
            format!("Stopping after {}", x.running())
        } else {
            format!("Installing {}", count(n, "update"))
        };
        vec![headline(ui::fit(&left, ui::width(&left).min(w.saturating_sub(right.len() + 2))), right, r), ui::bar(run.finished(), n, w)]
    };
    if done {
        let again = run.needs_restart();
        if !again.is_empty() {
            top.extend(warning(&format!("Restart your Mac to finish: {}.", ui::names(&again, 3)), w));
        }
        top.push(Line::default());
    }

    let order = x.order();
    let pairs = run.steps.iter().map(|s| (s.update.name.as_str(), s.update.current.as_str(), s.update.latest.as_str()));
    // The state must fit whole; the time stands at the right edge.
    let c = Cols::new(pairs, w - 2 - 8, 25);
    let mut rows = vec![];
    let mut ending = "";
    for (at, &i) in order.iter().enumerate() {
        let (t, u) = (&run.tasks[i], &run.steps[i].update);
        let key = t.outcome.as_ref().map_or("", |o| o.key());
        if done && key != ending {
            ending = key;
            rows.push(group(&capital(ui::word(key)), if key == "failed" { BAD } else { BOLD }, w));
        }
        let mark = match &t.outcome {
            Some(o) => ui::glyph(o.key()),
            None if run.active(i) => ui::spinner(tick),
            None => muted("·"),
        };
        let mut line = vec![mark, Span::raw(" ")];
        let state = run.state(i);
        line.extend(c.noted(c.row(text(u.name.clone()), &u.current, &u.latest), if t.outcome.is_none() && !run.active(i) { muted(state) } else { text(state) }));
        let spent = run.spent(i);
        rows.push(Row { line: spread(line, if spent.as_secs() > 0 { vec![muted(ui::secs(spent))] } else { vec![] }, w), item: Some(at) });
        if done && let Some(Outcome::Failed(e) | Outcome::Unverified(e)) = &t.outcome {
            let mut why = ui::wrap(e, w - 2);
            if why.len() > 3 {
                why.truncate(3);
                why[2] = ui::fit(&format!("{}   …", why[2]), w - 2);
            }
            rows.extend(why.into_iter().map(|l| Row { line: Line::from(vec![Span::raw("  "), text(l)]), item: Some(at) }));
        }
    }

    let i = x.selected();
    let tall = r.height.saturating_sub(top.len() as u16);
    // Half for the output of the selected step, more when the list is short.
    let list_h = (rows.len() as u16).min(tall.saturating_sub((tall / 2).max(4)));
    let [head, l, line, out] = Layout::vertical([Constraint::Length(top.len() as u16), Constraint::Length(list_h), Constraint::Length(1), Constraint::Min(0)]).areas(r);
    let title = format!("Output of {} ", run.steps[i].update.name);
    f.render_widget(Line::from(vec![muted(title.clone()), hairline(w.saturating_sub(ui::width(&title)))]), inset(line));
    let log = step_output(run, i, w);
    let h = out.height as usize;
    let max = log.len().saturating_sub(h);
    x.scroll = x.scroll.min(max);
    let from = max - x.scroll;
    f.render_widget(Paragraph::new(top), inset(head));
    f.render_widget(Paragraph::new(log.into_iter().skip(from).take(h).collect::<Vec<_>>()), inset(out));
    list(f, l, rows, &mut x.cur);
}

/// The command and what it printed; for a shared command, the lines of all its packages.
fn step_output(run: &Progress, i: usize, w: usize) -> Vec<Line<'static>> {
    let t = &run.tasks[i];
    let mut v = vec![];
    if let Some(r) = t.record.as_ref().filter(|r| !r.command.is_empty()) {
        v.extend(ui::chop(&format!("$ {}", r.command.join(" ")), w).into_iter().map(|l| Line::from(bold(l))));
    }
    let mut said: Vec<&str> = run.log.iter().filter(|(g, _)| g.contains(&i)).map(|(_, l)| l.as_str()).collect();
    if said.is_empty() {
        said = t.record.iter().flat_map(|r| &r.output_tail).map(String::as_str).collect();
    }
    if said.is_empty() {
        let why = match &t.outcome {
            Some(Outcome::NotRun) => "It was never started.",
            Some(_) => "It printed nothing.",
            None if run.active(i) => "Nothing printed yet.",
            None => "Waiting for its turn.",
        };
        v.push(Line::from(muted(why)));
    }
    v.extend(said.iter().flat_map(|l| ui::chop(l, w)).map(|l| Line::from(text(l))));
    v
}

fn capital(s: &str) -> String {
    let mut c = s.chars();
    c.next().map_or(String::new(), |f| f.to_uppercase().chain(c).collect())
}

// ---------- History ----------

fn history(f: &mut Frame, r: Rect, app: &mut App) {
    let recs: Vec<Record> = app.visible_history().into_iter().cloned().collect();
    let title = search(app.input == Some(InputTarget::History), &app.rsearch, recs.len(), app.hist.len(), r).unwrap_or_else(|| {
        let only = if app.rfailed { "only failed, f shows all" } else { "" };
        headline(if recs.is_empty() { "Nothing here yet".into() } else { count(recs.len(), "change") }, only, r)
    });
    let rows = |w: usize| {
        let c = Cols::new(recs.iter().map(|r| (r.name.as_str(), r.from.as_str(), r.to.as_str())), w - 2, 20);
        let mut v = vec![];
        let mut last = String::new();
        for (i, r) in recs.iter().enumerate() {
            let (day, time) = ui::day(r.date);
            if day != last {
                v.push(group(&day, BOLD, w));
                last = day;
            }
            let mut note = time;
            if r.operation == "rollback" {
                note += " undo";
            }
            if r.outcome != "success" {
                note += &format!(" {}", ui::word(&r.outcome));
            } else if r.rollback.is_some() {
                note += " can be undone";
            }
            let mut line = vec![ui::glyph(&r.outcome), Span::raw(" ")];
            line.extend(c.noted(c.row(text(r.name.clone()), &r.from, &r.to), muted(note)));
            v.push(row(i, line));
        }
        if recs.is_empty() {
            let why = if app.rfailed || !app.rsearch.is_empty() { "No change matches. Press esc to see them all." } else { "What Upkeep installs is listed here, and from here some of it can be undone." };
            v.extend(ui::wrap(why, w).into_iter().map(|l| plain(text(l))));
        }
        v
    };
    let current = recs.get(app.rcur.at);
    let mut cur = std::mem::take(&mut app.rcur);
    page(f, r, vec![title, Line::default()], rows, &mut cur, if recs.is_empty() { 0 } else { 4 }, |w, wide| {
        let Some(r) = current else { return vec![] };
        if !wide {
            return ui::facts_short(&record(r), w);
        }
        let mut v = vec![Line::from(bold(r.name.clone())), Line::from(ui::pair(&r.from, &r.to)), Line::default()];
        v.extend(ui::facts(&record(r), w));
        v
    });
    app.rcur = cur;
}

pub fn record(r: &Record) -> Vec<Fact> {
    let mut v = vec![];
    if let Some(d) = r.detail.as_ref().filter(|_| r.outcome != "success") {
        v.push(ui::fact("", capital(d)));
    }
    let what = if r.operation == "rollback" { "undo, " } else { "" };
    v.push(ui::fact("Result", format!("{what}{}", ui::word(&r.outcome))));
    v.push(ui::fact("Undo", if r.rollback.is_some() { "possible, press u" } else { "not possible" }));
    v.push(ui::fact("Took", r.took()));
    v.push(ui::fact("When", config::fmt_time(r.date)));
    if !r.command.is_empty() {
        v.push(ui::fact("Command", r.command.join(" ")));
    }
    v
}

// ---------- Health ----------

/// Why, then what to do: the fix must be on screen even when there is little room.
pub fn issue(i: &HealthIssue) -> Vec<Fact> {
    let mut v = vec![ui::fact("Found", i.reason.clone()), ui::fact("To fix", i.fix.clone()), ui::fact("If not", i.consequence.clone()), ui::fact("Where", i.component.clone())];
    v.retain(|(_, t)| !t.is_empty());
    v
}

fn health(f: &mut Frame, r: Rect, app: &mut App) {
    let issues: Vec<HealthIssue> = app.visible_issues().into_iter().cloned().collect();
    let look = issues.iter().filter(|i| i.severity <= Severity::Warning).count();
    let passed = app.health.as_ref().map_or(0, |h| h.count(Severity::Healthy));
    let busy = app.health_busy || (app.health.is_none() && app.scanning());
    let title = match look {
        _ if app.health.is_none() => "Checking the health of this Mac…".into(),
        0 => "Nothing needs your attention".into(),
        1 => "1 thing to look at".into(),
        n => format!("{n} things to look at"),
    };
    let right = if busy { "checking…".into() } else { format!("{} passed", count(passed, "check")) };
    let rows = |w: usize| {
        let name = issues.iter().map(|i| ui::width(&i.title)).max().unwrap_or(0).min(w.saturating_sub(16));
        let mut v = vec![];
        let mut last = None;
        for (i, x) in issues.iter().enumerate() {
            let serious = x.severity <= Severity::Warning;
            if last != Some(serious) {
                v.push(group(if serious { "Look at these" } else { "Good to know" }, BOLD, w));
                last = Some(serious);
            }
            let mark = match x.severity {
                Severity::Critical => Span::styled("✗ ", BAD),
                Severity::Warning => Span::styled("! ", WARN),
                _ => muted("· "),
            };
            v.push(row(i, vec![mark, text(ui::fit(&x.title, name)), muted(format!("  {}", x.component))]));
        }
        v
    };
    let current = issues.get(app.hcur.at);
    let mut cur = std::mem::take(&mut app.hcur);
    page(f, r, vec![headline(title, right, r), Line::default()], rows, &mut cur, if issues.is_empty() { 0 } else { 7 }, |w, wide| {
        let Some(i) = current else { return vec![] };
        let mut v = if wide { vec![Line::from(bold(i.title.clone())), Line::default()] } else { vec![] };
        v.extend(ui::facts(&issue(i), w));
        v
    });
    app.hcur = cur;
}

// ---------- Settings ----------

fn settings(f: &mut Frame, r: Rect, app: &mut App) {
    let all = app.settings();
    let rows = |w: usize| {
        let mut v = vec![];
        let mut last = "";
        for (i, s) in all.iter().enumerate() {
            if s.section != last {
                v.push(group(s.section, BOLD, w));
                last = s.section;
            }
            let on = match s.on {
                Some(true) => bold("on "),
                Some(false) => muted("off"),
                None => text("ignored"),
            };
            v.push(Row { line: spread(vec![text(ui::fit(&s.label, ui::width(&s.label).min(w.saturating_sub(10))))], vec![on], w), item: Some(i) });
        }
        v
    };
    let current = all.get(app.scur.at);
    let mut cur = std::mem::take(&mut app.scur);
    page(f, r, vec![headline("Changes are saved at once".into(), "", r), Line::default()], rows, &mut cur, 5, |w, wide| {
        let Some(s) = current else { return vec![] };
        let mut v = if wide { ui::wrap(&s.label, w).into_iter().map(|l| Line::from(bold(l))).chain([Line::default()]).collect() } else { vec![] };
        v.extend(ui::facts(&s.about, w));
        v
    });
    app.scur = cur;
}

// ---------- pages of text ----------

fn reader(f: &mut Frame, r: Rect, app: &mut App) {
    let area = inset(r);
    // Long lines are hard to follow.
    let w = (area.width as usize).min(90);
    let x = app.reader.as_mut().unwrap();
    let mut lines = ui::facts(&x.body, w);
    if !x.output.is_empty() {
        lines.extend([Line::default(), Line::from(bold("Last output"))]);
        lines.extend(x.output.iter().flat_map(|l| ui::chop(l, area.width as usize)).map(|l| Line::from(text(l))));
    }
    let h = area.height.saturating_sub(2) as usize;
    let max = lines.len().saturating_sub(h);
    x.top = x.top.min(max);
    let right = if max > 0 { format!("{}%", x.top * 100 / max) } else { String::new() };
    f.render_widget(headline(x.title.clone(), right, r), Rect { height: 1, ..area });
    f.render_widget(Paragraph::new(lines.into_iter().skip(x.top).take(h).collect::<Vec<_>>()), Rect { y: area.y + 2, height: h as u16, ..area });
}

/// The words Upkeep uses and the keys that work where the user is.
pub fn help(app: &App) -> Reader {
    let mut b: Vec<Fact> = vec![];
    let head = |b: &mut Vec<Fact>, s: &str| {
        if !b.is_empty() {
            b.push(ui::fact("", " "));
        }
        b.push(ui::fact(s, ""));
    };
    let here: &[(&str, &str)] = match (app.tab, &app.exec, &app.plan) {
        (Tab::Updates, Some(x), _) if !x.run.is_done() => &[
            ("↑ ↓", "choose an update; its output is below"),
            ("pgup pgdn", "scroll the output"),
            ("s", "skip the chosen update, if it can still be skipped"),
            ("esc", "stop: what is running finishes, nothing new starts"),
        ],
        (Tab::Updates, Some(_), _) => &[
            ("↑ ↓", "choose an update; its output is below"),
            ("pgup pgdn", "scroll the output"),
            ("t", "try the failed ones again; you confirm first"),
            ("enter", "back to the list, and check again"),
        ],
        (Tab::Updates, _, Some(_)) => &[("i", "install everything listed"), ("esc", "back to the list; your marks stay"), ("↑ ↓", "choose an update to read about it")],
        (Tab::Updates, ..) => &[
            ("space", "mark or unmark"),
            ("a", "mark all except what may break your projects; again: none"),
            ("enter", "review what is marked; nothing is installed yet"),
            ("/", "search by name or source"),
            ("x", "ignore this update from now on"),
            ("u", "bring back the one you just ignored"),
            ("r", "check again, asking every source"),
        ],
        (Tab::History, ..) => &[("enter", "read everything about a change"), ("u", "undo it, where possible; you confirm first"), ("f", "only what failed"), ("/", "search by name")],
        (Tab::Health, ..) => &[("enter", "read everything about a finding"), ("r", "check again")],
        (Tab::Settings, ..) => &[("space", "turn a setting on or off, or stop ignoring an update")],
    };
    head(&mut b, "Keys here");
    b.extend(here.iter().map(|(k, t)| ui::fact(*k, *t)));
    head(&mut b, "Keys everywhere");
    b.extend([("1 2 3 4", "Updates, History, Health, Settings"), ("esc", "one step back"), ("q", "quit")].map(|(k, t)| ui::fact(k, t)));
    head(&mut b, "How it works");
    b.push(ui::fact("", "Upkeep asks every source on this Mac for new versions. Routine updates start marked. Press enter to review what is marked, then i to install it. After each update Upkeep reads the installed version back: only then it shows ✓."));
    head(&mut b, "Words");
    b.extend(
        [
            ("Routine", "a small step that needs nothing from you"),
            ("Read first", "a new major version, a package many others use, or one that asks for your password or a restart"),
            ("May break", "a new version of a language, or a big change: mark it by hand if you want it"),
            ("By hand", "Upkeep can't install it; press enter to read how to do it"),
            ("Not confirmed", "the command ended well, but the new version was not found"),
        ]
        .map(|(k, t)| ui::fact(k, t)),
    );
    Reader { title: "Help".into(), body: b, ..Default::default() }
}

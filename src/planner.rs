//! Smart Update: risk analysis, dependency expansion and ordering into an Update Plan.

use crate::model::*;
use crate::providers::Provider;
use crate::version::{Bump, bump};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Risk {
    Low,
    Medium,
    High,
}

/// Whether to mark it before the user chose anything: a routine update that installs unattended. Asking for a password or a restart is a cost, not a risk, but nobody should run into it unasked.
pub fn default_selected(u: &Update) -> bool {
    u.support == Support::Supported && !u.requires_admin && !u.requires_restart && assess(u).0 == Risk::Low
}

/// Risk level and the reasons behind it.
pub fn assess(u: &Update) -> (Risk, Vec<String>) {
    let mut risk = Risk::Low;
    let mut why = vec![];
    let mut raise = |r: Risk, reason: String, risk: &mut Risk| {
        *risk = (*risk).max(r);
        why.push(reason);
    };
    let b = bump(&u.current, &u.latest);
    if crate::version::is_newer(&u.current, &u.latest) {
        raise(Risk::Medium, "older than the version you have".into(), &mut risk);
    }
    match b {
        Bump::Major | Bump::Minor if u.is_runtime => raise(Risk::High, "new language version, projects may need changes".into(), &mut risk),
        Bump::Major => raise(Risk::Medium, "new major version".into(), &mut risk),
        Bump::Unknown => raise(Risk::Medium, "can't tell how big this update is".into(), &mut risk),
        _ => {}
    }
    if u.dependents.len() >= 5 {
        raise(Risk::Medium, format!("used by {} others", u.dependents.len()), &mut risk);
    }
    if u.notes.iter().any(|n| n.contains("externally managed")) {
        raise(Risk::Medium, "shared with Homebrew's Python".into(), &mut risk);
    }
    if u.notes.iter().any(|n| n.contains("deprecated")) {
        raise(Risk::Medium, "no longer maintained".into(), &mut risk);
    }
    if why.is_empty() {
        why.push("small update".into());
    }
    (risk, why)
}

#[derive(Serialize, Clone, Debug)]
pub struct Step {
    pub update: Update,
    pub risk: Risk,
    pub reasons: Vec<String>,
    /// Added automatically: the update that brings it along, as its dependency or its dependent.
    pub linked_by: Option<String>,
    /// Depth in the provider `after` graph: groups the plan for display. The executor schedules
    /// on the finer per-step dependency graph.
    pub stage: usize,
}

#[derive(Serialize, Clone, Debug, Default)]
pub struct Plan {
    pub steps: Vec<Step>,
    /// Selected but not executable by Upkeep: shown with instructions.
    pub manual: Vec<Update>,
    /// Ignored by the user, yet Homebrew may update them with these steps.
    pub ignored: Vec<String>,
    pub warnings: Vec<String>,
}

impl Step {
    /// Why it is in the plan when nobody chose it. True for a dependency and for a dependent.
    pub fn added(&self) -> Option<String> {
        self.linked_by.as_ref().map(|by| format!("added, it is updated together with {by}"))
    }
}

impl Plan {
    pub fn with_rollback(&self) -> usize {
        self.steps.iter().filter(|s| s.update.rollback.is_some()).count()
    }
}

/// An update plus who pulled it in (None = chosen by the user).
type Pick = (Update, Option<String>);

pub fn build(selected: &[Update], all: &[Update], providers: &[Box<dyn Provider>]) -> Plan {
    let mut plan = Plan::default();
    let by_id: HashMap<String, &Update> = all.iter().map(|u| (u.id(), u)).collect();
    let mut chosen: Vec<Pick> = vec![];
    let mut seen = HashSet::new();
    let mut queue: Vec<Pick> = selected.iter().map(|u| (u.clone(), None)).collect();
    // Expand what the package manager would upgrade anyway, so the plan shows it.
    while let Some((u, by)) = queue.pop() {
        if !seen.insert(u.id()) {
            continue;
        }
        if u.support == Support::Supported {
            // From the current list: a copy from an earlier run names what is already done.
            let along = by_id.get(&u.id()).map_or(&u.along, |x| &x.along);
            for d in along.iter().filter(|d| !by_id.contains_key(&format!("{}:{d}", u.provider))) {
                if !plan.ignored.contains(d) {
                    plan.ignored.push(d.clone());
                    plan.warnings.push(format!("You ignored {d}, but Homebrew may update it too, together with {}.", u.name));
                }
            }
            for d in u.dependencies.iter().chain(along) {
                if let Some(dep) = by_id.get(&format!("{}:{d}", u.provider))
                    && !seen.contains(&dep.id()) {
                        queue.push(((*dep).clone(), Some(u.name.clone())));
                    }
            }
        }
        // Chosen by the user too: not an automatic addition.
        let by = if selected.iter().any(|s| s.id() == u.id()) { None } else { by };
        chosen.push((u, by));
    }
    let (exec, manual): (Vec<_>, Vec<_>) = chosen.into_iter().partition(|(u, _)| u.support == Support::Supported && u.command.is_some());
    plan.manual = manual.into_iter().map(|(u, _)| u).collect();

    // Stage = depth in the provider `after` graph, counting only providers present in the plan.
    let present: HashSet<String> = exec.iter().map(|(u, _)| u.provider.clone()).collect();
    let after: HashMap<&str, &[&str]> = providers.iter().map(|p| (p.id(), p.after())).collect();
    fn depth(p: &str, after: &HashMap<&str, &[&str]>, present: &HashSet<String>, guard: usize) -> usize {
        if guard > 16 {
            return 0;
        }
        after.get(p).map_or(0, |a| a.iter().filter(|x| present.contains(**x)).map(|x| depth(x, after, present, guard + 1) + 1).max().unwrap_or(0))
    }

    let mut lanes: BTreeMap<(usize, String), Vec<Pick>> = BTreeMap::new();
    for (u, by) in exec {
        lanes.entry((depth(&u.provider, &after, &present, 0), u.provider.clone())).or_default().push((u, by));
    }
    for ((stage, provider), items) in lanes {
        for (u, by) in order_lane(items, &mut plan.warnings, &provider) {
            let (risk, reasons) = assess(&u);
            plan.steps.push(Step { update: u, risk, reasons, linked_by: by, stage });
        }
    }
    conflicts(&mut plan);
    plan.warnings.extend(free_space().and_then(|free| tight(free, &plan.steps)));
    plan
}

/// Self-update first, then dependencies before dependents (Kahn), alphabetical otherwise.
fn order_lane(mut items: Vec<Pick>, warnings: &mut Vec<String>, provider: &str) -> Vec<Pick> {
    items.sort_by(|a, b| b.0.is_self_update.cmp(&a.0.is_self_update).then(a.0.name.cmp(&b.0.name)));
    let names: HashSet<String> = items.iter().map(|(u, _)| u.name.clone()).collect();
    let mut done: HashSet<String> = HashSet::new();
    let mut out = vec![];
    while !items.is_empty() {
        let ready = items.iter().position(|(u, _)| u.is_self_update || u.dependencies.iter().all(|d| !names.contains(d) || done.contains(d)));
        let i = ready.unwrap_or_else(|| {
            warnings.push(format!("{provider}: dependency cycle, remaining steps keep alphabetical order"));
            0
        });
        let it = items.remove(i);
        done.insert(it.0.name.clone());
        out.push(it);
    }
    out
}

fn conflicts(plan: &mut Plan) {
    let has = |p: &str, n: &str| plan.steps.iter().any(|s| s.update.provider == p && (s.update.name == n || n == "*"));
    let mut w = vec![];
    if has("homebrew", "node") && plan.steps.iter().any(|s| s.update.provider == "npm" && s.update.is_self_update) {
        w.push("Installing node also puts back the npm that comes with it, so npm is updated after node.".to_string());
    }
    for rt in ["node", "python@3", "ruby"] {
        let upgrading = plan.steps.iter().any(|s| s.update.provider == "homebrew" && s.update.name.starts_with(rt));
        let pkg = match rt {
            "node" => "npm",
            "ruby" => "gem",
            _ => "pip",
        };
        if upgrading && has(pkg, "*") {
            w.push(format!("{rt} is updated first; the {pkg} packages come after it and use the new version."));
        }
    }
    plan.warnings.extend(w);
}

const GB: u64 = 1_000_000_000;
/// Free space below which nothing starts.
const RESERVE: u64 = GB;

/// Free bytes on the volume that holds the home, Homebrew and /Applications on a standard Mac.
/// A low estimate: macOS frees more ("purgeable") when it has to.
fn free_space() -> Option<u64> {
    let home = std::ffi::CString::new(std::env::var("HOME").ok()?).ok()?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    (unsafe { libc::statvfs(home.as_ptr(), &mut s) } == 0).then_some(s.f_bavail as u64 * s.f_frsize)
}

/// Bytes of a size as providers write it: "6.9 GB", "1031 MB".
fn bytes(size: &str) -> Option<u64> {
    let (n, unit) = size.trim().split_once(' ')?;
    let unit = match unit {
        "KB" => 1e3,
        "MB" => 1e6,
        "GB" => 1e9,
        _ => return None,
    };
    Some((n.parse::<f64>().ok()? * unit) as u64)
}

/// Known downloads of these steps; most sources don't tell theirs.
fn downloads(steps: &[Step]) -> u64 {
    steps.iter().filter_map(|s| bytes(s.update.download_size.as_deref()?)).sum()
}

/// Why these steps must not start, when they clearly don't fit.
pub fn no_room(steps: &[Step]) -> Option<String> {
    no_room_in(free_space()?, steps)
}

fn no_room_in(free: u64, steps: &[Step]) -> Option<String> {
    let need = downloads(steps) + RESERVE;
    (free < need).then(|| format!("Not enough disk space: {:.1} GB free, at least {:.1} GB needed. Free some space, then try again.", free as f64 / 1e9, need as f64 / 1e9))
}

/// Tight, but macOS may still make room: only a warning. Counts a download, its unpacked copy and
/// 3 GB for the unknown ones (Docker, the largest app measured, takes 2.7 GB).
fn tight(free: u64, steps: &[Step]) -> Option<String> {
    let need = 2 * downloads(steps) + 3 * GB;
    (!steps.is_empty() && free < need).then(|| format!("Low disk space: {:.1} GB free, installing all this may need {:.1} GB.", free as f64 / 1e9, need as f64 / 1e9))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::registry;

    fn up(provider: &str, name: &str, cur: &str, new: &str) -> Update {
        Update {
            name: name.into(),
            provider: provider.into(),
            current: cur.into(),
            latest: new.into(),
            support: Support::Supported,
            command: Some(vec!["true".into()]),
            ..Default::default()
        }
    }

    #[test]
    fn risk_levels() {
        assert_eq!(assess(&up("homebrew", "gh", "2.103.1", "2.103.3")).0, Risk::Low);
        assert_eq!(assess(&up("npm", "npm", "11.20.0", "12.2.2")).0, Risk::Medium);
        let mut py = up("homebrew", "python@3.13", "3.13.1", "3.14.0");
        py.is_runtime = true;
        assert_eq!(assess(&py).0, Risk::High);
        let mut admin = up("homebrew", "zoom", "6.0", "6.0.1");
        assert!(default_selected(&admin) && !default_selected(&py) && !default_selected(&up("npm", "npm", "11.0", "12.0")));
        admin.requires_admin = true;
        assert_eq!(assess(&admin).0, Risk::Low, "a password is a cost, not a risk");
        assert!(!default_selected(&admin), "but never marked for the user");
        let mut shared = up("homebrew", "glib", "2.88.3", "2.88.4");
        shared.dependents = (0..6).map(|i| format!("d{i}")).collect();
        assert_eq!(assess(&shared).0, Risk::Medium);
        let (r, why) = assess(&up("homebrew", "openssl@3", "3.6.4", "3.5.9"));
        assert_eq!(r, Risk::Medium);
        assert!(why[0].contains("older"));
    }

    #[test]
    fn plan_links_deps_orders_lanes_and_separates_manual() {
        let mut glib = up("homebrew", "glib", "2.88", "2.90");
        glib.dependencies = vec!["pcre2".into()];
        let pcre = up("homebrew", "pcre2", "10.44", "10.45");
        let ts = up("npm", "typescript", "5.4.0", "5.6.2");
        let mut npm = up("npm", "npm", "11.0.0", "11.1.0");
        npm.is_self_update = true;
        let mut mac = up("softwareupdate", "macOS 27.1", "27.0", "27.1");
        mac.support = Support::Manual;
        mac.command = None;
        let all = vec![glib.clone(), pcre, ts.clone(), npm.clone(), mac.clone()];
        let plan = build(&[ts, glib, npm, mac], &all, &registry());
        let order: Vec<&str> = plan.steps.iter().map(|s| s.update.name.as_str()).collect();
        assert_eq!(order, vec!["pcre2", "glib", "npm", "typescript"]);
        assert_eq!(plan.steps[0].linked_by.as_deref(), Some("glib"));
        assert_eq!(plan.steps[0].stage, 0);
        assert_eq!(plan.steps[2].stage, 1, "npm runs after homebrew");
        assert_eq!(plan.manual.len(), 1);
        let both = build(&[all[0].clone(), all[1].clone()], &all, &registry());
        assert!(both.steps.iter().all(|s| s.linked_by.is_none()), "user-selected deps are not 'linked'");
    }

    #[test]
    fn what_brew_upgrades_along_is_in_the_plan() {
        let mut sqlite = up("homebrew", "sqlite", "3.50.0", "3.50.1");
        sqlite.along = vec!["node".into(), "held-back".into()];
        let mut node = up("homebrew", "node", "24.0", "25.0");
        node.is_runtime = true;
        node.dependencies = vec!["sqlite".into()];
        node.along = vec!["sqlite".into(), "yarn".into()];
        let all = [sqlite.clone(), node, up("homebrew", "yarn", "1.0", "1.1")];
        let plan = build(&all[..1], &all, &registry());
        let steps: Vec<_> = plan.steps.iter().map(|s| (s.update.name.as_str(), s.linked_by.as_deref())).collect();
        assert_eq!(steps, [("sqlite", None), ("node", Some("sqlite")), ("yarn", Some("node"))]);
        assert_eq!(crate::ui::unasked(&plan), ["node"], "asked about before installing");
        assert_eq!(plan.ignored, ["held-back"]);
        assert!(plan.warnings.iter().any(|w| w.contains("ignored held-back") && w.contains("sqlite")));
        // A retry works on a copy from before node was updated.
        sqlite.along = vec![];
        assert!(build(&all[..1], &[sqlite], &registry()).ignored.is_empty());
    }

    #[test]
    fn disk_space_is_checked_with_known_sizes_and_a_reserve() {
        let mut mac = up("softwareupdate", "macOS 27.1", "27.0", "27.1");
        let step = |u: &Update| Step { update: u.clone(), risk: Risk::Low, reasons: vec![], linked_by: None, stage: 0 };
        let small = [step(&mac)];
        mac.download_size = Some("6.9 GB".into());
        let big = [step(&mac)];
        assert!(no_room_in(2 * GB, &small).is_none() && no_room_in(GB / 2, &small).is_some());
        assert!(no_room_in(5 * GB, &big).unwrap().contains("7.9 GB needed"));
        assert!(tight(10 * GB, &big).is_some() && tight(20 * GB, &big).is_none() && tight(2 * GB, &small).is_some());
        assert_eq!((bytes("1031 MB"), bytes("?")), (Some(1_031_000_000), None));
        assert!(free_space().is_some());
    }
}

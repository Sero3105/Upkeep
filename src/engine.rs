//! Core engine: runs every provider scan concurrently (scans are read-only, so this is safe),
//! merges the results, removes cross-provider duplicates and caches the snapshot.

use crate::config;
use crate::model::*;
use crate::providers::Provider;
use crate::shell::Ctx;
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::Instant;

pub enum ScanEvent<'a> {
    Finished(&'a ProviderStatus),
}

/// Provider id → (scan time, result) for providers with `cache_secs`.
type SlowCache = HashMap<String, (u64, ScanResult)>;

fn load_slow() -> SlowCache {
    std::fs::read_to_string(config::path(config::SLOW_CACHE)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

/// Change the cache as it is on disk now: what others wrote in the meantime stays.
fn edit_slow(change: impl FnOnce(&mut SlowCache)) {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _guard = ONE_AT_A_TIME.lock().unwrap();
    let mut c = load_slow();
    change(&mut c);
    if let Err(e) = config::write_atomic(config::SLOW_CACHE, &serde_json::to_string(&c).unwrap()) {
        config::log(&format!("could not save scan cache: {e}"));
    }
}

/// Drop cached results of providers Upkeep just changed something with.
pub fn forget(ids: &[&str]) {
    if load_slow().keys().any(|k| ids.contains(&k.as_str())) {
        edit_slow(|c| c.retain(|k, _| !ids.contains(&k.as_str())));
    }
}

/// What a scan may take from earlier answers.
#[derive(Clone, Copy, Default)]
pub struct Ask {
    /// Ignore cached results of slow providers (an explicit "check again").
    pub fresh: bool,
    /// Also ask the providers that are asked only on request.
    pub on_request: bool,
}

pub fn scan(ctx: &Ctx, providers: &[Box<dyn Provider>], ask: Ask, progress: &(dyn Fn(ScanEvent) + Sync)) -> Snapshot {
    scan_live(ctx, providers, ask, &|st, _| progress(ScanEvent::Finished(st)))
}

/// Like `scan`, handing out the merged picture so far each time a provider answers. The last one
/// equals the returned snapshot: results are always merged in registry order, not arrival order.
pub fn scan_live(ctx: &Ctx, providers: &[Box<dyn Provider>], ask: Ask, on_source: &(dyn Fn(&ProviderStatus, Snapshot) + Sync)) -> Snapshot {
    if ask.fresh {
        providers.iter().for_each(|p| p.expire());
    }
    let cache = load_slow();
    let now = config::now();
    let again = |p: &dyn Provider| if p.on_request() { ask.on_request } else { ask.fresh };
    let cached = |p: &dyn Provider| cache.get(p.id()).filter(|(t, _)| !again(p) && now.saturating_sub(*t) < p.cache_secs()).map(|(_, r)| r.clone());
    let slots: Mutex<Vec<Option<(ProviderStatus, ScanResult)>>> = Mutex::new(vec![None; providers.len()]);
    std::thread::scope(|s| {
        for (i, p) in providers.iter().enumerate() {
            let slots = &slots;
            s.spawn(move || {
                let mut st = ProviderStatus { id: p.id().into(), name: p.name().into(), enabled: ctx.config.enabled(p.id()), ..Default::default() };
                let mut res = ScanResult::default();
                if st.enabled {
                    st.available = p.available(ctx);
                    let known = cached(p.as_ref());
                    st.unasked = st.available && p.on_request() && !ask.on_request && known.is_none();
                    if st.available && !st.unasked {
                        let t = Instant::now();
                        match known.map_or_else(|| p.scan(ctx), Ok) {
                            Ok(r) => res = r,
                            Err(e) => res.warnings.push(e),
                        }
                        st.duration = t.elapsed().as_secs_f64();
                    } else if let Some(h) = p.missing_hint().filter(|_| !st.available) {
                        res.issues.push(HealthIssue::new(Severity::Info, format!("{} not checked", p.name()), p.name(), "its command-line tool is not installed").fix(h));
                    }
                }
                st.installed = res.installed.len();
                st.updates = res.updates.len();
                st.error = (!res.warnings.is_empty()).then(|| res.warnings.join("; "));
                // Held while reporting: pictures arrive one at a time, each more complete than the last.
                let mut done = slots.lock().unwrap();
                done[i] = Some((st.clone(), res));
                on_source(&st, assemble(done.iter().flatten(), now, &ctx.config));
            });
        }
    });
    let results: Vec<(ProviderStatus, ScanResult)> = slots.into_inner().unwrap().into_iter().flatten().collect();

    // Remember slow providers that were really scanned (not served from the cache) and fully succeeded;
    // after a failure the older answer goes too, or the next scan would hide the failure behind it.
    let asked: Vec<_> = providers.iter().zip(&results).filter(|(p, (st, _))| p.cache_secs() > 0 && st.available && !st.unasked && cached(p.as_ref()).is_none()).map(|(_, r)| r).collect();
    if !asked.is_empty() {
        edit_slow(|c| {
            for (st, r) in asked {
                if st.error.is_none() {
                    c.insert(st.id.clone(), (now, r.clone()));
                } else {
                    c.remove(&st.id);
                }
            }
        });
    }
    for u in results.iter().flat_map(|(_, r)| &r.updates).filter(|u| stray_downgrade(u)) {
        config::log(&format!("ignored downgrade offered by {}: {} {} → {}", u.source, u.name, u.current, u.latest));
    }
    assemble(results.iter(), now, &ctx.config)
}

fn assemble<'a>(results: impl Iterator<Item = &'a (ProviderStatus, ScanResult)>, date: u64, cfg: &config::Config) -> Snapshot {
    let mut snap = Snapshot { date, ..Default::default() };
    for (st, r) in results.cloned() {
        snap.warnings.extend(r.warnings.into_iter().map(|w| format!("{}: {w}", st.name)));
        snap.installed.extend(r.installed);
        snap.updates.extend(r.updates);
        snap.issues.extend(r.issues);
        snap.providers.push(st);
    }
    merge(&mut snap, cfg);
    snap
}

/// An *older* version offered as an update (e.g. a vendor feed behind the installed app). Homebrew
/// formulae are the exception: there the maintainers went back to an older version on purpose.
fn stray_downgrade(u: &Update) -> bool {
    crate::version::is_newer(&u.current, &u.latest) && !(u.provider == "homebrew" && u.source == "Homebrew formula")
}

/// Cross-provider cleanup, kept out of providers so they stay independent.
pub fn merge(snap: &mut Snapshot, cfg: &config::Config) {
    // Apps installed by a Homebrew cask: the cask is the update channel.
    let cask_paths: HashMap<String, String> = snap.installed.iter().filter(|i| i.provider == "homebrew").filter_map(|i| Some((i.path.clone()?, i.name.clone()))).collect();
    let mut cask_apps = HashMap::new();
    for i in snap.installed.iter_mut().filter(|i| i.provider == "apps") {
        if let Some(cask) = i.path.as_ref().and_then(|p| cask_paths.get(p)) {
            i.source = "Homebrew cask".into();
            i.note = None;
            cask_apps.insert(i.name.clone(), cask.clone());
        }
    }
    // Same app reported by the Homebrew provider and by the apps provider: keep Homebrew's.
    let brew_casks: HashSet<String> = snap.updates.iter().filter(|u| u.provider == "homebrew" && u.source == "Homebrew cask").map(|u| u.name.clone()).collect();
    snap.updates.retain(|u| u.provider != "apps" || !u.cask.as_ref().or(cask_apps.get(&u.name)).is_some_and(|c| brew_casks.contains(c)));
    snap.updates.retain(|u| !stray_downgrade(u));
    hide_ignored(snap, cfg);
    sort(snap);
}

/// Adds to `excluded`: a merged snapshot can go through this again.
pub fn hide_ignored(snap: &mut Snapshot, cfg: &config::Config) {
    let before = snap.updates.len();
    snap.updates.retain(|u| !cfg.is_excluded(&u.id(), &u.name));
    snap.excluded += before - snap.updates.len();
}

pub fn sort(snap: &mut Snapshot) {
    snap.updates.sort_by(|a, b| a.category.cmp(&b.category).then(a.name.to_lowercase().cmp(&b.name.to_lowercase())));
}

pub fn save(snap: &Snapshot) {
    if let Err(e) = config::write_atomic(config::SNAPSHOT, &serde_json::to_string(snap).unwrap()) {
        config::log(&format!("could not save snapshot: {e}"));
    }
}

pub fn load_cached() -> Option<Snapshot> {
    serde_json::from_str(&std::fs::read_to_string(config::path(config::SNAPSHOT)).ok()?).ok()
}

/// Take updates that are installed now out of the list.
pub fn drop_done(snap: &mut Snapshot, done: &[&Update]) {
    snap.updates.retain(|u| !done.iter().any(|d| d.id() == u.id() && d.latest == u.latest));
    for u in &mut snap.updates {
        u.along.retain(|n| !done.iter().any(|d| d.provider == u.provider && d.name == *n));
    }
}

/// The same in the saved scan, so the next launch doesn't offer them again.
pub fn drop_done_saved(done: &[&Update]) {
    if let Some(mut s) = load_cached() {
        let n = s.updates.len();
        drop_done(&mut s, done);
        if s.updates.len() != n {
            save(&s);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Slow provider: counts its real scans.
    struct Slow(&'static str, std::sync::Arc<std::sync::atomic::AtomicUsize>);
    impl Provider for Slow {
        fn id(&self) -> &'static str {
            self.0
        }
        fn name(&self) -> &'static str {
            self.0
        }
        fn on_request(&self) -> bool {
            self.0 == "asked"
        }
        fn category(&self) -> Category {
            Category::Apps
        }
        fn available(&self, _: &Ctx) -> bool {
            true
        }
        fn cache_secs(&self) -> u64 {
            3600
        }
        fn scan(&self, _: &Ctx) -> Result<ScanResult, String> {
            self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(ScanResult { updates: vec![Update { name: "Word".into(), provider: "slow".into(), current: "1".into(), latest: "2".into(), ..Default::default() }], ..Default::default() })
        }
    }

    #[test]
    fn slow_providers_are_served_from_cache_until_forced_or_changed() {
        let c = crate::shell::mock::ctx(crate::shell::mock::MockRunner::new(&[]));
        let runs = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let reg: Vec<Box<dyn Provider>> = vec![Box::new(Slow("slow", runs.clone()))];
        let scan_n = |fresh| scan(&c, &reg, Ask { fresh, ..Default::default() }, &|_| {}).updates.len();
        let real = || runs.load(std::sync::atomic::Ordering::SeqCst);
        forget(&["slow"]);
        assert_eq!((scan_n(false), real()), (1, 1));
        assert_eq!((scan_n(false), real()), (1, 1), "second scan: same result, from the cache");
        assert_eq!((scan_n(true), real()), (1, 2), "check again: really scans");
        forget(&["slow"]);
        assert_eq!((scan_n(false), real()), (1, 3), "after Upkeep changed something there: really scans");
    }

    #[test]
    fn a_source_on_request_is_asked_only_then_and_says_so_otherwise() {
        let c = crate::shell::mock::ctx(crate::shell::mock::MockRunner::new(&[]));
        let runs = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let reg: Vec<Box<dyn Provider>> = vec![Box::new(Slow("asked", runs.clone()))];
        forget(&["asked"]);
        let scan = |fresh, on_request| {
            let s = scan(&c, &reg, Ask { fresh, on_request }, &|_| {});
            (s.providers[0].unasked, s.updates.len(), runs.load(std::sync::atomic::Ordering::SeqCst))
        };
        assert_eq!(scan(false, false), (true, 0, 0));
        assert_eq!(scan(true, false), (true, 0, 0), "\"check again\" is not a request");
        assert_eq!(scan(false, true), (false, 1, 1));
        assert_eq!(scan(true, false), (false, 1, 1), "the answer stays for a while");
        assert_eq!(scan(false, true), (false, 1, 2), "a request always asks");
    }

    /// Answers after `ms`, or fails.
    struct Timed(&'static str, u64, Result<ScanResult, String>);
    impl Provider for Timed {
        fn id(&self) -> &'static str {
            self.0
        }
        fn name(&self) -> &'static str {
            self.0
        }
        fn category(&self) -> Category {
            Category::Apps
        }
        fn available(&self, _: &Ctx) -> bool {
            true
        }
        fn scan(&self, _: &Ctx) -> Result<ScanResult, String> {
            std::thread::sleep(std::time::Duration::from_millis(self.1));
            self.2.clone()
        }
    }

    #[test]
    fn live_pictures_grow_and_the_final_list_ignores_arrival_order() {
        let c = crate::shell::mock::ctx(crate::shell::mock::MockRunner::new(&[]));
        let up = |provider: &str, name: &str, cask: Option<&str>| Update { name: name.into(), provider: provider.into(), source: if provider == "homebrew" { "Homebrew cask".into() } else { String::new() }, cask: cask.map(String::from), latest: "2".into(), current: "1".into(), ..Default::default() };
        let run = |brew_ms, apps_ms| {
            let reg: Vec<Box<dyn Provider>> = vec![
                Box::new(Timed("homebrew", brew_ms, Ok(ScanResult { updates: vec![up("homebrew", "slack", None)], ..Default::default() }))),
                Box::new(Timed("apps", apps_ms, Ok(ScanResult { updates: vec![up("apps", "Slack", Some("slack")), up("apps", "Zed", None)], warnings: vec!["one feed unreachable".into()], ..Default::default() }))),
                Box::new(Timed("broken", 0, Err("offline".into()))),
            ];
            let seen = Mutex::new(vec![]);
            let last = scan_live(&c, &reg, Ask::default(), &|_, s| seen.lock().unwrap().push(s));
            (seen.into_inner().unwrap(), last)
        };
        let ids = |s: &Snapshot| s.updates.iter().map(Update::id).collect::<Vec<_>>();
        let (seen, a) = run(60, 0);
        let (_, b) = run(0, 60);
        assert_eq!(seen.iter().map(|s| s.providers.len()).collect::<Vec<_>>(), [1, 2, 3]);
        assert_eq!(ids(&a), ["homebrew:slack", "apps:Zed"], "the app's own row gives way to its cask");
        assert_eq!((ids(&a), &a.warnings), (ids(&b), &b.warnings));
        assert_eq!(ids(&seen[2]), ids(&a));
        assert_eq!(a.warnings, ["apps: one feed unreachable", "broken: offline"]);
        assert!(a.providers[2].error.is_some() && a.providers[1].error.is_some() && a.providers[0].error.is_none());
    }

    #[test]
    fn a_cask_whose_release_or_hash_changed_stays_in_the_list() {
        let mut snap = Snapshot::default();
        for (current, latest) in [("5.5,2257", "5.5.1,2273"), ("1.2.3,ffff", "1.2.3,aaaa")] {
            snap.updates.push(Update { name: latest.into(), provider: "homebrew".into(), source: "Homebrew cask".into(), current: current.into(), latest: latest.into(), ..Default::default() });
        }
        merge(&mut snap, &config::Config::default());
        assert_eq!(snap.updates.len(), 2);
    }

    #[test]
    fn what_is_done_is_no_longer_updated_along() {
        let up = |name: &str| Update { name: name.into(), provider: "homebrew".into(), latest: "2".into(), ..Default::default() };
        let mut snap = Snapshot { updates: vec![up("node"), Update { along: vec!["node".into(), "gh".into()], ..up("sqlite") }], ..Default::default() };
        drop_done(&mut snap, &[&up("node")]);
        assert_eq!((snap.updates.len(), &snap.updates[0].along), (1, &vec!["gh".to_string()]));
    }

    #[test]
    fn merge_matches_apps_to_their_cask_and_drops_stray_downgrades() {
        let mut snap = Snapshot::default();
        snap.installed.push(Installed { name: "google-chrome".into(), provider: "homebrew".into(), source: "Homebrew cask".into(), path: Some("/Applications/Google Chrome.app".into()), ..Default::default() });
        snap.installed.push(Installed { name: "Google Chrome".into(), provider: "apps".into(), source: "manual".into(), path: Some("/Applications/Google Chrome.app".into()), note: Some("update not verifiable".into()), ..Default::default() });
        snap.updates.push(Update { name: "google-chrome".into(), provider: "homebrew".into(), source: "Homebrew cask".into(), ..Default::default() });
        snap.updates.push(Update { name: "Google Chrome".into(), provider: "apps".into(), cask: Some("google-chrome".into()), ..Default::default() });
        snap.updates.push(Update { name: "Slack".into(), provider: "apps".into(), cask: Some("slack".into()), ..Default::default() });
        snap.updates.push(Update { name: "node".into(), provider: "homebrew".into(), ..Default::default() });
        snap.installed.push(Installed { name: "zed".into(), provider: "homebrew".into(), source: "Homebrew cask".into(), path: Some("/Applications/Zed.app".into()), ..Default::default() });
        snap.installed.push(Installed { name: "Zed".into(), provider: "apps".into(), path: Some("/Applications/Zed.app".into()), ..Default::default() });
        snap.updates.push(Update { name: "Zed".into(), provider: "apps".into(), current: "1.0".into(), latest: "1.1".into(), ..Default::default() });
        let down = |provider: &str, source: &str, name: &str| Update { name: name.into(), provider: provider.into(), source: source.into(), current: "3.6.4".into(), latest: "3.5.10".into(), category: Category::Homebrew, ..Default::default() };
        snap.updates.push(down("homebrew", "Homebrew formula", "openssl@3"));
        snap.updates.push(down("homebrew", "Homebrew cask", "old-cask"));
        snap.updates.push(down("apps", "Sparkle feed (vendor)", "Old Feed"));
        let cfg = config::Config { excluded: vec!["homebrew:node".into()], ..Default::default() };
        merge(&mut snap, &cfg);
        assert_eq!(snap.installed[1].source, "Homebrew cask");
        assert!(snap.installed[1].note.is_none());
        let names: Vec<&str> = snap.updates.iter().map(|u| u.name.as_str()).collect();
        assert_eq!(names, ["google-chrome", "Slack", "Zed", "openssl@3"], "chrome deduped; Zed's own cask is current, so its update stays; only a formula may go down");
        assert_eq!(snap.excluded, 1);
    }
}

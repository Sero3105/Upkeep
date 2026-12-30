use super::macos::last_line;
use super::{Provider, argv, is_runtime_name, mark, recent, unmark};
use crate::model::*;
use crate::shell::Ctx;
use crate::version;
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;

pub struct Homebrew;

const QUIET: [(&str, &str); 3] = [("HOMEBREW_NO_AUTO_UPDATE", "1"), ("HOMEBREW_NO_ENV_HINTS", "1"), ("HOMEBREW_NO_COLOR", "1")];

fn brew(ctx: &Ctx, args: &[&str], secs: u64) -> crate::shell::RunResult {
    let mut a = vec!["brew"];
    a.extend_from_slice(args);
    ctx.runner.run(&a, &crate::shell::RunOpts { timeout: std::time::Duration::from_secs(secs), env: QUIET.to_vec(), ..Default::default() })
}

/// Set when `brew update` succeeds. 15 minutes: how often Homebrew rebuilds the lists it downloads.
const UPDATED: &str = "brew-updated";
const UPDATE_SECS: u64 = 900;

/// Version of the keg in use (`opt/<name>` points to it) when several are installed.
fn linked_keg(ctx: &Ctx, name: &str) -> Option<String> {
    let name = name.rsplit('/').next()?; // taps: user/tap/name
    ctx.cellars.iter().find_map(|c| {
        let keg = std::fs::canonicalize(Path::new(c).parent()?.join("opt").join(name)).ok()?;
        Some(keg.file_name()?.to_string_lossy().into_owned())
    })
}

fn strs(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default()
}

impl Provider for Homebrew {
    fn id(&self) -> &'static str {
        "homebrew"
    }
    fn name(&self) -> &'static str {
        "Homebrew"
    }
    fn category(&self) -> Category {
        Category::Homebrew
    }
    fn available(&self, ctx: &Ctx) -> bool {
        ctx.has("brew")
    }

    fn expire(&self) {
        unmark(UPDATED);
    }

    fn scan(&self, ctx: &Ctx) -> Result<ScanResult, String> {
        let mut res = ScanResult::default();
        if ctx.config.refresh_indexes && !ctx.config.no_refresh && !recent(UPDATED, UPDATE_SECS) {
            let r = brew(ctx, &["update", "--quiet"], 300);
            if r.ok() {
                mark(UPDATED);
            } else {
                res.warnings.push(format!("brew update failed, results may be stale: {}", r.err.lines().last().unwrap_or("")));
            }
        }
        // Three read-only queries, ~0.5s each mostly loading Homebrew: run them side by side.
        let (info, outdated, auto) = std::thread::scope(|s| {
            let info = s.spawn(|| brew(ctx, &["info", "--json=v2", "--installed"], 180));
            let outdated = s.spawn(|| brew(ctx, &["outdated", "--json=v2"], 180));
            // Dependencies nothing needs any more (dry run).
            let auto = brew(ctx, &["autoremove", "--dry-run"], 60);
            (info.join().unwrap(), outdated.join().unwrap(), auto)
        });
        if !info.ok() {
            return Err(format!("brew info failed: {}", info.err.trim()));
        }
        let info: Value = serde_json::from_str(&info.out).map_err(|e| format!("brew info: bad JSON: {e}"))?;
        if !outdated.ok() {
            res.warnings.push(format!("brew outdated failed, some updates may be missing: {}", last_line(&outdated.err)));
        }
        let outdated: Value = serde_json::from_str(&outdated.out).map_err(|e| format!("brew outdated: bad JSON: {e}: {}", last_line(&outdated.err)))?;
        parse(&info, &outdated, &|name| linked_keg(ctx, name), &mut res);

        let unused: Vec<&str> = auto.out.lines().filter(|l| !l.starts_with("==>") && !l.trim().is_empty()).map(str::trim).collect();
        if auto.ok() && !unused.is_empty() {
            res.issues.push(
                HealthIssue::new(Severity::Info, format!("{} unused Homebrew dependencies", unused.len()), "Homebrew", unused.join(", "))
                    .consequence("Disk space used by formulae no installed package needs.")
                    .fix("Review, then run `brew autoremove` (Upkeep never removes packages itself)."),
            );
        }
        Ok(res)
    }

    fn installed_version(&self, ctx: &Ctx, name: &str) -> Option<String> {
        if let Some(v) = linked_keg(ctx, name) {
            return Some(v);
        }
        for kind in ["--formula", "--cask"] {
            let r = brew(ctx, &["list", "--versions", kind, name], 30);
            // "name 1.2 1.3": several kegs, none linked: the newest.
            if let Some(v) = r.out.split_whitespace().skip(1).max_by(|a, b| version::compare(a, b)) {
                return Some(v.to_string());
            }
        }
        None
    }
}

/// `linked`: version in use of a formula, when known.
pub fn parse(info: &Value, outdated: &Value, linked: &dyn Fn(&str) -> Option<String>, res: &mut ScanResult) {
    let empty = vec![];
    let formulae = info["formulae"].as_array().unwrap_or(&empty);
    // By full name ("user/tap/name"), as in `outdated` and in the dependencies themselves.
    let mut deps: HashMap<String, Vec<String>> = HashMap::new();
    // The same with the indirect ones; and what Homebrew has no ready-made build of.
    let mut all_deps: HashMap<String, Vec<String>> = HashMap::new();
    let mut unbottled: Vec<String> = vec![];
    for f in formulae {
        let name = f["name"].as_str().unwrap_or_default().to_string();
        let ver = linked(&name).or_else(|| f["linked_keg"].as_str().map(String::from)).or_else(|| {
            f["installed"].as_array().and_then(|a| a.last()).and_then(|i| i["version"].as_str()).map(String::from)
        });
        let on_request = f["installed"].as_array().and_then(|a| a.last()).is_some_and(|i| i["installed_on_request"].as_bool() == Some(true));
        let full = f["full_name"].as_str().unwrap_or(&name).to_string();
        let direct = strs(&f["dependencies"]);
        let indirect = f["installed"].as_array().and_then(|a| a.last()).and_then(|i| i["runtime_dependencies"].as_array()).into_iter().flatten();
        all_deps.insert(full.clone(), direct.iter().cloned().chain(indirect.filter_map(|d| d["full_name"].as_str().map(String::from))).collect());
        if f["versions"]["bottle"] == false {
            unbottled.push(full.clone());
        }
        deps.insert(full, direct);
        res.installed.push(Installed {
            name: name.clone(),
            version: ver.unwrap_or_else(|| "?".into()),
            category: Category::Homebrew,
            provider: "homebrew".into(),
            source: if on_request { "Homebrew formula".into() } else { "Homebrew formula (dependency)".into() },
            note: f["desc"].as_str().map(String::from),
            ..Default::default()
        });
        let reason = f["deprecation_reason"].as_str().or(f["disable_reason"].as_str()).unwrap_or("no reason given");
        if f["disabled"].as_bool() == Some(true) {
            res.issues.push(
                HealthIssue::new(Severity::Critical, format!("{name} is disabled upstream"), format!("Homebrew: {name}"), reason)
                    .consequence("No more updates or security fixes; it may stop installing.")
                    .fix(format!("Find a replacement, then `brew uninstall {name}`.")),
            );
        } else if f["deprecated"].as_bool() == Some(true) {
            res.issues.push(
                HealthIssue::new(Severity::Warning, format!("{name} is deprecated"), format!("Homebrew: {name}"), reason)
                    .consequence("It will be disabled in a future Homebrew release.")
                    .fix("Plan a migration to a maintained alternative."),
            );
        }
    }
    let mut cask_meta: HashMap<String, (bool, Option<String>, bool)> = HashMap::new();
    for c in info["casks"].as_array().unwrap_or(&empty) {
        let token = c["token"].as_str().unwrap_or_default().to_string();
        let arts = c["artifacts"].as_array().cloned().unwrap_or_default();
        let needs_admin = arts.iter().any(|a| a.get("pkg").is_some() || a.get("installer").is_some());
        // `target`: where Homebrew puts the app, which a cask may rename.
        let app = arts.iter().filter(|a| a.get("app").is_some()).find_map(|a| {
            a["target"].as_str().map(String::from).or_else(|| a["app"][0].as_str().map(|n| format!("/Applications/{n}")))
        });
        let deprecated = c["deprecated"].as_bool() == Some(true) || c["disabled"].as_bool() == Some(true);
        res.installed.push(Installed {
            name: token.clone(),
            version: c["installed"].as_str().unwrap_or("?").to_string(),
            category: Category::Apps,
            provider: "homebrew".into(),
            source: "Homebrew cask".into(),
            path: app.clone(),
            note: c["auto_updates"].as_bool().filter(|b| *b).map(|_| "app updates itself".to_string()),
            key: None,
        });
        if deprecated {
            res.issues.push(
                HealthIssue::new(Severity::Warning, format!("cask {token} is deprecated"), format!("Homebrew cask: {token}"), "Marked deprecated/disabled upstream")
                    .fix("Check the vendor site for an alternative distribution."),
            );
        }
        cask_meta.insert(token, (needs_admin, app, deprecated));
    }

    let mut dependents: HashMap<&str, Vec<String>> = HashMap::new();
    for (n, ds) in &deps {
        for d in ds {
            dependents.entry(d.as_str()).or_default().push(n.clone());
        }
    }
    let old: Vec<&str> = outdated["formulae"].as_array().unwrap_or(&empty).iter().filter(|o| o["pinned"] != true).filter_map(|o| o["name"].as_str()).collect();
    for o in outdated["formulae"].as_array().unwrap_or(&empty) {
        let name = o["name"].as_str().unwrap_or_default().to_string();
        let current = linked(&name).or_else(|| Some(o["installed_versions"].as_array()?.last()?.as_str()?.to_string())).unwrap_or_else(|| "?".into());
        let mut u = Update {
            name: name.clone(),
            provider: "homebrew".into(),
            category: Category::Homebrew,
            current,
            latest: o["current_version"].as_str().unwrap_or("?").into(),
            source: "Homebrew formula".into(),
            support: Support::Supported,
            command: argv(&["brew", "upgrade", "--formula", &name]),
            prefetch: argv(&["brew", "fetch", "--formula", &name]),
            hint: Some("Homebrew cannot downgrade: rollback not available.".into()),
            dependencies: deps.get(&name).cloned().unwrap_or_default().into_iter().filter(|d| deps.contains_key(d)).collect(),
            dependents: dependents.get(name.as_str()).cloned().unwrap_or_default(),
            is_self_update: false,
            is_runtime: is_runtime_name(&name),
            ..Default::default()
        };
        u.dependents.sort();
        // `brew upgrade` rule (upgrade/dependents.rb): no dependents of a versioned core formula, none it would have to build.
        let versioned = name.contains('@') && !name.contains('/');
        let dependent = |n: &str| !versioned && !unbottled.iter().any(|x| x == n) && all_deps.get(n).is_some_and(|d| d.contains(&name));
        u.along = old.iter().filter(|n| **n != name && (u.dependencies.iter().any(|d| d == *n) || dependent(n))).map(|n| n.to_string()).collect();
        if version::is_newer(&u.current, &u.latest) {
            u.notes.push(format!("goes back to an older version: Homebrew's maintainers replaced {} with {}", u.current, u.latest));
        }
        if o["pinned"].as_bool() == Some(true) {
            u.support = Support::Manual;
            u.command = None;
            u.notes.push("pinned".into());
            u.hint = Some(format!("Pinned on purpose. To update: `brew unpin {name} && brew upgrade {name}`."));
        }
        res.updates.push(u);
    }
    for o in outdated["casks"].as_array().unwrap_or(&empty) {
        let name = o["name"].as_str().unwrap_or_default().to_string();
        let (admin, app, deprecated) = cask_meta.get(&name).cloned().unwrap_or((false, None, false));
        let mut u = Update {
            name: name.clone(),
            provider: "homebrew".into(),
            category: Category::Apps,
            current: o["installed_versions"].as_array().and_then(|a| a.last()).and_then(|v| v.as_str()).unwrap_or("?").into(),
            latest: o["current_version"].as_str().unwrap_or("?").into(),
            source: "Homebrew cask".into(),
            support: Support::Supported,
            command: argv(&["brew", "upgrade", "--cask", &name]),
            prefetch: argv(&["brew", "fetch", "--cask", &name]),
            hint: Some("Homebrew cannot downgrade casks: rollback not available.".into()),
            requires_admin: admin,
            ..Default::default()
        };
        if let Some(a) = app {
            u.notes.push(format!("replaces {a}; quit the app first"));
            u.app_path = Some(a);
        }
        if admin {
            u.notes.push("installer package: needs administrator password".into());
        }
        if deprecated {
            u.notes.push("deprecated cask".into());
        }
        res.updates.push(u);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::mock::{MockRunner, ctx};
    use serde_json::json;

    fn fixtures() -> (Value, Value) {
        let info = json!({
            "formulae": [
                {"name": "glib", "dependencies": ["pcre2"], "linked_keg": "2.88.3", "deprecated": false, "disabled": false,
                 "installed": [{"version": "2.88.3", "installed_on_request": false}]},
                {"name": "pcre2", "dependencies": [], "linked_keg": "10.44", "installed": [{"version": "10.44"}]},
                {"name": "cairo", "dependencies": ["glib"], "linked_keg": "1.18.4", "installed": [{"version": "1.18.4", "installed_on_request": true}]},
                {"name": "harfbuzz", "dependencies": ["glib", "cairo"], "linked_keg": "14.4.0", "installed": [{"version": "14.4.0"}]},
                {"name": "oldtool", "dependencies": [], "deprecated": true, "deprecation_reason": "unmaintained", "installed": [{"version": "1.0"}]}
            ],
            "casks": [
                {"token": "zoom", "installed": "6.0", "version": "6.1", "artifacts": [{"pkg": ["Zoom.pkg"]}]},
                {"token": "google-chrome", "installed": "150.0", "auto_updates": true, "artifacts": [{"app": ["Google Chrome.app"]}]}
            ]
        });
        let outdated = json!({
            "formulae": [
                {"name": "glib", "installed_versions": ["2.88.3"], "current_version": "2.90.1", "pinned": false},
                {"name": "pcre2", "installed_versions": ["10.44"], "current_version": "10.45", "pinned": true}
            ],
            "casks": [
                {"name": "zoom", "installed_versions": ["6.0"], "current_version": "6.1"},
                {"name": "google-chrome", "installed_versions": ["150.0"], "current_version": "157.0"}
            ]
        });
        (info, outdated)
    }

    #[test]
    fn parses_updates_dependencies_and_issues() {
        let (info, outdated) = fixtures();
        let mut r = ScanResult::default();
        parse(&info, &outdated, &|_| None, &mut r);
        assert_eq!(r.installed.len(), 7);
        let glib = r.updates.iter().find(|u| u.name == "glib").unwrap();
        assert_eq!((glib.current.as_str(), glib.latest.as_str()), ("2.88.3", "2.90.1"));
        assert_eq!(glib.dependencies, vec!["pcre2"]);
        assert_eq!(glib.dependents, vec!["cairo", "harfbuzz"]);
        assert_eq!(glib.support, Support::Supported);
        let pcre = r.updates.iter().find(|u| u.name == "pcre2").unwrap();
        assert_eq!(pcre.support, Support::Manual, "pinned formulae are never auto-upgraded");
        let zoom = r.updates.iter().find(|u| u.name == "zoom").unwrap();
        assert!(zoom.requires_admin && zoom.category == Category::Apps);
        assert!(r.issues.iter().any(|i| i.title.contains("oldtool") && i.severity == Severity::Warning));
        let chrome = r.installed.iter().find(|i| i.name == "google-chrome").unwrap();
        assert_eq!(chrome.path.as_deref(), Some("/Applications/Google Chrome.app"));
    }

    #[test]
    fn knows_what_brew_upgrades_along() {
        let f = |name: &str, deps: &[&str], indirect: &[&str], bottle: bool| {
            let indirect: Vec<Value> = indirect.iter().map(|d| json!({"full_name": d})).collect();
            json!({"name": name.rsplit('/').next(), "full_name": name, "dependencies": deps, "versions": {"bottle": bottle}, "installed": [{"version": "1.0", "runtime_dependencies": indirect}]})
        };
        let info = json!({"formulae": [
            f("sqlite", &["readline"], &["readline"], true), f("readline", &[], &[], true), f("openssl@3", &[], &[], true),
            f("node", &["sqlite", "openssl@3"], &["sqlite", "readline", "openssl@3"], true),
            f("current", &["sqlite"], &[], true), f("far", &["current"], &["current", "sqlite"], true),
            f("me/tap/mine", &["sqlite"], &["sqlite"], true), f("built", &["sqlite"], &[], false), f("held", &["sqlite"], &[], true)]});
        let out = |name: &str, pinned: bool| json!({"name": name, "installed_versions": ["1.0"], "current_version": "1.1", "pinned": pinned});
        let outdated = json!({"formulae": [out("sqlite", false), out("openssl@3", false), out("node", false), out("far", false), out("me/tap/mine", false), out("built", false), out("held", true)]});
        let mut r = ScanResult::default();
        parse(&info, &outdated, &|_| None, &mut r);
        let along = |n: &str| r.updates.iter().find(|u| u.name == n).unwrap().along.clone();
        assert_eq!(along("sqlite"), ["node", "far", "me/tap/mine"], "through a current one too; not pinned, not what must be built");
        assert!(along("openssl@3").is_empty(), "versioned core formula");
        assert_eq!(along("node"), ["sqlite", "openssl@3"]);
        assert!(along("far").is_empty(), "only direct dependencies");
    }

    #[test]
    fn a_formula_can_go_down_and_the_linked_keg_is_the_installed_one() {
        let info = json!({"formulae": [{"name": "openssl@3", "linked_keg": null, "installed": [{"version": "3.5.10"}, {"version": "3.6.4"}]}],
            "casks": [{"token": "cmm", "installed": "5.0", "artifacts": [{"app": ["CMM_5.app", {"target": "CMM.app"}], "target": "/Applications/CMM.app"}]}]});
        let outdated = json!({"formulae": [{"name": "openssl@3", "installed_versions": ["3.6.4"], "current_version": "3.5.10"}], "casks": [{"name": "cmm", "installed_versions": ["5.0"], "current_version": "5.1"}]});
        let mut r = ScanResult::default();
        parse(&info, &outdated, &|_| None, &mut r);
        let u = &r.updates[0];
        assert!(u.support == Support::Supported && u.current == "3.6.4" && u.notes[0].contains("older version"), "{:?}", u.notes);
        assert_eq!(r.updates[1].app_path.as_deref(), Some("/Applications/CMM.app"), "renamed by the cask");
        assert_eq!(r.installed[1].path.as_deref(), Some("/Applications/CMM.app"));

        let tmp = std::env::temp_dir().join(format!("upkeep-opt-{}", std::process::id()));
        std::fs::create_dir_all(tmp.join("Cellar/openssl@3/3.5.10")).unwrap();
        std::fs::create_dir_all(tmp.join("Cellar/openssl@3/3.6.4")).unwrap();
        std::fs::create_dir_all(tmp.join("opt")).unwrap();
        let _ = std::os::unix::fs::symlink("../Cellar/openssl@3/3.5.10", tmp.join("opt/openssl@3"));
        let mut c = ctx(MockRunner::new(&["brew"]));
        c.cellars = vec![tmp.join("Cellar").to_string_lossy().into()];
        assert_eq!(Homebrew.installed_version(&c, "openssl@3").as_deref(), Some("3.5.10"));
        assert_eq!(Homebrew.installed_version(&c, "user/tap/openssl@3").as_deref(), Some("3.5.10"));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn index_refresh_runs_again_only_when_old_failed_or_forced() {
        let runner = std::sync::Arc::new(
            MockRunner::new(&["brew"])
                .on("brew update --quiet", 1, "")
                .on("brew update --quiet", 0, "")
                .on("brew info --json=v2 --installed", 0, "{}")
                .on("brew outdated --json=v2", 0, "{}")
                .on("brew autoremove --dry-run", 0, ""),
        );
        let mut c = ctx(MockRunner::new(&[]));
        c.runner = runner.clone();
        let refreshes = || runner.calls.lock().unwrap().iter().filter(|c| c.starts_with("brew update")).count();
        Homebrew.expire();
        assert!(Homebrew.scan(&c).unwrap().warnings[0].contains("may be stale"));
        assert!(Homebrew.scan(&c).unwrap().warnings.is_empty());
        assert_eq!(refreshes(), 2, "a failed refresh does not count as recent");
        Homebrew.scan(&c).unwrap();
        assert_eq!(refreshes(), 2, "just refreshed");
        crate::config::write_atomic(UPDATED, &(crate::config::now() - UPDATE_SECS).to_string()).unwrap();
        Homebrew.scan(&c).unwrap();
        assert_eq!(refreshes(), 3, "too old");
        Homebrew.expire();
        Homebrew.scan(&c).unwrap();
        assert_eq!(refreshes(), 4, "check again");
        Homebrew.expire();
        c.config.no_refresh = true;
        Homebrew.scan(&c).unwrap();
        assert_eq!(refreshes(), 4, "not in this run");
    }

    #[test]
    fn verifies_installed_version_via_brew_list() {
        let c = ctx(MockRunner::new(&["brew"])
            .on("brew list --versions --formula gh", 0, "gh 2.103.1 2.103.3\n")
            .on("brew list --versions --formula zoom", 1, "")
            .on("brew list --versions --cask zoom", 0, "zoom 6.1\n"));
        assert_eq!(Homebrew.installed_version(&c, "gh").as_deref(), Some("2.103.3"));
        assert_eq!(Homebrew.installed_version(&c, "zoom").as_deref(), Some("6.1"));
    }
}

use super::macos::last_line;
use super::{Provider, argv, by_hand, writable};
use crate::model::*;
use crate::shell::Ctx;
use crate::version;
use serde_json::Value;

pub struct Rustup;

impl Provider for Rustup {
    fn id(&self) -> &'static str {
        "rustup"
    }
    fn name(&self) -> &'static str {
        "rustup"
    }
    fn category(&self) -> Category {
        Category::Runtimes
    }
    fn after(&self) -> &'static [&'static str] {
        &["homebrew"]
    }
    fn available(&self, ctx: &Ctx) -> bool {
        ctx.has("rustup")
    }

    fn scan(&self, ctx: &Ctx) -> Result<ScanResult, String> {
        let r = ctx.run(&["rustup", "check"], 120);
        // Homebrew's rustup disables self-update; brew upgrades it instead.
        let brew_managed = ctx.runner.which("rustup").is_some_and(|p| super::origin(&p) == "Homebrew");
        let res = parse_check(&r.out, brew_managed);
        // Exit 100 = updates available.
        if !matches!(r.status, 0 | 100) || r.timed_out || res.installed.is_empty() {
            return Err(format!("rustup check failed (exit {}): {}", r.status, last_line(&format!("{}\n{}", r.out, r.err))));
        }
        Ok(res)
    }

    fn installed_version(&self, ctx: &Ctx, name: &str) -> Option<String> {
        // Not `ctx.out`: exit 100 = updates available.
        let r = ctx.run(&["rustup", "check"], 120);
        let label = if name == "rustup" { name.to_string() } else { format!("Rust {name}") };
        parse_check(&r.out, false).installed.into_iter().find(|i| i.name == label).map(|i| i.version)
    }
}

/// "stable-aarch64-apple-darwin - update available: 1.98.0 (x 2026-09-01) -> 1.99.1 (y 2026-10-13)";
/// older rustup writes "Update available : ".
pub fn parse_check(text: &str, brew_managed: bool) -> ScanResult {
    let mut res = ScanResult::default();
    for l in text.lines() {
        let Some((name, status)) = l.split_once(" - ") else { continue };
        let Some((state, vers)) = status.split_once(':') else { continue };
        let is_self = name == "rustup";
        // Nightlies keep their number for weeks: the date tells them apart.
        let ver = |s: &str| {
            let date = if name.starts_with("nightly") { s.trim().trim_end_matches(')').rsplit(' ').next().unwrap_or("") } else { "" };
            version::extract(s).map(|v| version::with_build(&v, date))
        };
        let (cur, new) = match vers.split_once("->") {
            Some((a, b)) => (ver(a), ver(b)),
            None => (ver(vers), None),
        };
        let cur = cur.unwrap_or_else(|| "?".into());
        res.installed.push(Installed {
            name: if is_self { "rustup".into() } else { format!("Rust {name}") },
            version: cur.clone(),
            category: Category::Runtimes,
            provider: "rustup".into(),
            source: "rustup".into(),
            ..Default::default()
        });
        if !state.to_lowercase().contains("update available") || (is_self && brew_managed) {
            continue;
        }
        res.updates.push(Update {
            name: name.into(),
            provider: "rustup".into(),
            category: Category::Runtimes,
            current: cur,
            latest: new.unwrap_or_else(|| "?".into()),
            source: "rustup".into(),
            support: Support::Supported,
            command: if is_self { argv(&["rustup", "self", "update"]) } else { argv(&["rustup", "update", name]) },
            hint: Some("rustup channels move forward only; pin an exact version with `rustup toolchain install <ver>` if a project needs it.".into()),
            is_self_update: is_self,
            is_runtime: !is_self,
            ..Default::default()
        });
    }
    res
}

/// Binaries installed with `cargo install`, checked against the crates.io index.
pub struct Cargo;

impl Provider for Cargo {
    fn id(&self) -> &'static str {
        "cargo"
    }
    fn name(&self) -> &'static str {
        "cargo install"
    }
    fn category(&self) -> Category {
        Category::Packages
    }
    fn after(&self) -> &'static [&'static str] {
        &["homebrew", "rustup"]
    }
    fn available(&self, ctx: &Ctx) -> bool {
        ctx.has("cargo")
    }

    fn scan(&self, ctx: &Ctx) -> Result<ScanResult, String> {
        let mut res = ScanResult::default();
        let list = ctx.out(&["cargo", "install", "--list"], 30).ok_or("cargo install --list failed")?;
        let crates = parse_install_list(&list);
        // None = no answer, Some(None) = only pre-releases or yanked versions.
        let latest: Vec<Option<Option<String>>> = std::thread::scope(|s| {
            let hs: Vec<_> = crates.iter().map(|(n, _)| s.spawn(move || crates_io_latest(ctx, n))).collect();
            hs.into_iter().map(|h| h.join().ok().flatten()).collect()
        });
        for ((name, cur), new) in crates.into_iter().zip(latest) {
            res.installed.push(Installed {
                name: name.clone(),
                version: cur.clone(),
                category: Category::Packages,
                provider: "cargo".into(),
                source: "cargo install (crates.io)".into(),
                ..Default::default()
            });
            match new {
                Some(Some(new)) if version::is_newer(&new, &cur) => res.updates.push(Update {
                    command: argv(&["cargo", "install", "--locked", &name]),
                    rollback: argv(&["cargo", "install", "--locked", "--version", &cur, &name]),
                    name,
                    provider: "cargo".into(),
                    category: Category::Packages,
                    current: cur,
                    latest: new,
                    source: "crates.io".into(),
                    support: Support::Supported,
                    hint: Some("Builds from source: can take minutes.".into()),
                    ..Default::default()
                }),
                Some(_) => {}
                None => res.warnings.push(format!("could not query crates.io for {name}")),
            }
        }
        Ok(res)
    }

    fn installed_version(&self, ctx: &Ctx, name: &str) -> Option<String> {
        let list = ctx.out(&["cargo", "install", "--list"], 30)?;
        parse_install_list(&list).into_iter().find(|(n, _)| n == name).map(|(_, v)| v)
    }
}

/// Registry crates only ("name v1.2.3:"); path/git installs ("name v1 (/src):") are skipped.
pub fn parse_install_list(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter(|l| !l.starts_with(char::is_whitespace) && l.ends_with(':') && !l.contains('('))
        .filter_map(|l| {
            let (n, v) = l.trim_end_matches(':').split_once(' ')?;
            Some((n.to_string(), v.trim_start_matches('v').to_string()))
        })
        .collect()
}

fn crates_io_latest(ctx: &Ctx, name: &str) -> Option<Option<String>> {
    let url = format!("https://index.crates.io/{}", index_path(name));
    let out = ctx.out(&["curl", "-fsSL", "--compressed", "--proto", "=https", "--max-time", "10", "-A", "upkeep (macOS update manager)", &url], 15)?;
    Some(newest_release(&out))
}

/// Where the sparse index keeps a crate: 1/a, 2/ab, 3/a/abc, se/rd/serde.
fn index_path(name: &str) -> String {
    let n = name.to_lowercase();
    match n.len() {
        l @ (1 | 2) => format!("{l}/{n}"),
        3 => format!("3/{}/{n}", &n[..1]),
        _ => format!("{}/{}/{n}", &n[..2], &n[2..4]),
    }
}

/// One JSON object per published version, one per line.
fn newest_release(index: &str) -> Option<String> {
    index
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["yanked"] != true)
        .filter_map(|v| v["vers"].as_str().map(String::from))
        .filter(|v| !v.split('+').next().unwrap_or("").contains('-'))
        .max_by(|a, b| version::compare(a, b))
}

/// RubyGems. The macOS system Ruby (/usr/bin/gem) is never modified.
pub struct Gem;

impl Provider for Gem {
    fn id(&self) -> &'static str {
        "gem"
    }
    fn name(&self) -> &'static str {
        "RubyGems"
    }
    fn category(&self) -> Category {
        Category::Packages
    }
    fn after(&self) -> &'static [&'static str] {
        &["homebrew"]
    }
    fn available(&self, ctx: &Ctx) -> bool {
        ctx.runner.which("gem").is_some_and(|p| p != "/usr/bin/gem")
    }

    fn scan(&self, ctx: &Ctx) -> Result<ScanResult, String> {
        let r = ctx.run(&["gem", "outdated"], 120);
        if !r.ok() {
            return Err(format!("gem outdated failed: {}", r.err.trim()));
        }
        let gemdir = ctx.out(&["gem", "env", "gemdir"], 30).unwrap_or_default();
        let admin = !gemdir.trim().is_empty() && !writable(&gemdir);
        let updates = parse_gem(&r.out, admin);
        // Offline, `gem outdated` prints nothing and exits 0: ask for a gem that surely exists.
        if updates.is_empty() && !ctx.out(&["gem", "list", "--remote", "--exact", "rake"], 60).is_some_and(|o| o.contains("rake (")) {
            return Err("the gem server did not answer".into());
        }
        Ok(ScanResult { updates, ..Default::default() })
    }

    fn installed_version(&self, ctx: &Ctx, name: &str) -> Option<String> {
        // "rake (13.2.1, 13.0.6)": newest first.
        let out = ctx.out(&["gem", "list", "--exact", name], 30)?;
        let l = out.lines().find(|l| l.starts_with(&format!("{name} (")))?;
        l[l.find('(')? + 1..].split([',', ')']).filter_map(version::extract).max_by(|a, b| version::compare(a, b))
    }
}

/// "rake (13.0.6 < 13.2.1)"
pub fn parse_gem(text: &str, admin: bool) -> Vec<Update> {
    text.lines()
        .filter_map(|l| {
            let (name, rest) = l.split_once(" (")?;
            let (cur, new) = rest.trim_end_matches(')').split_once(" < ")?;
            let mut u = Update {
                name: name.into(),
                provider: "gem".into(),
                category: Category::Packages,
                current: cur.into(),
                latest: new.into(),
                source: "RubyGems".into(),
                support: Support::Supported,
                command: argv(&["gem", "update", name]),
                // `gem update` keeps the old version installed: removing the new one restores it.
                rollback: argv(&["gem", "uninstall", name, "-v", new]),
                ..Default::default()
            };
            if admin {
                by_hand(&mut u, "This Ruby's gem folder belongs to the administrator. Use a Ruby of your own, for example `brew install ruby`.");
            }
            Some(u)
        })
        .collect()
}

/// Composer global packages (within the global composer.json constraints).
pub struct Composer;

impl Provider for Composer {
    fn id(&self) -> &'static str {
        "composer"
    }
    fn name(&self) -> &'static str {
        "Composer (global)"
    }
    fn category(&self) -> Category {
        Category::Packages
    }
    fn after(&self) -> &'static [&'static str] {
        &["homebrew"]
    }
    fn available(&self, ctx: &Ctx) -> bool {
        ctx.has("composer")
    }

    fn scan(&self, ctx: &Ctx) -> Result<ScanResult, String> {
        let r = ctx.run(&["composer", "global", "outdated", "--direct", "--format=json", "--no-interaction"], 120);
        let v: Value = serde_json::from_str(&r.out).map_err(|_| format!("composer outdated failed: {}", r.err.lines().last().unwrap_or("")))?;
        // Composer then answers from its cache, exit 0.
        let stale = r.err.contains("could not be fully loaded").then(|| "packagist did not answer, results may be stale".to_string());
        let updates = v["installed"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|p| {
                let (name, cur, new) = (p["name"].as_str()?, p["version"].as_str()?, p["latest"].as_str()?);
                Some(Update {
                    name: name.into(),
                    provider: "composer".into(),
                    category: Category::Packages,
                    current: cur.into(),
                    latest: new.into(),
                    source: "Composer (global)".into(),
                    support: Support::Supported,
                    command: argv(&["composer", "global", "update", name, "--no-interaction"]),
                    rollback: argv(&["composer", "global", "require", &format!("{name}:{cur}"), "--no-interaction"]),
                    notes: (p["latest-status"].as_str() == Some("update-possible")).then(|| "major update: may exceed composer.json constraint".to_string()).into_iter().collect(),
                    ..Default::default()
                })
            })
            .collect();
        Ok(ScanResult { updates, warnings: stale.into_iter().collect(), ..Default::default() })
    }

    fn installed_version(&self, ctx: &Ctx, name: &str) -> Option<String> {
        let out = ctx.out(&["composer", "global", "show", name, "--format=json", "--no-interaction"], 60)?;
        let v: Value = serde_json::from_str(&out).ok()?;
        v["versions"].as_array()?.first()?.as_str().map(|s| s.trim_start_matches('v').to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rustup_check() {
        let out = "stable-aarch64-apple-darwin - Update available : 1.98.0 (aaa 2026-09-01) -> 1.99.1 (bbb 2026-10-13)\n\
                   nightly-aarch64-apple-darwin - Up to date : 1.100.0-nightly (ccc 2026-11-01)\n\
                   rustup - Update available : 1.28.1 -> 1.28.2\n";
        let r = parse_check(out, true);
        assert_eq!(r.installed.len(), 3);
        assert_eq!(r.updates.len(), 1, "brew-managed rustup must not self-update");
        assert_eq!((r.updates[0].current.as_str(), r.updates[0].latest.as_str()), ("1.98.0", "1.99.1"));
        assert_eq!(parse_check(out, false).updates.len(), 2);
    }

    #[test]
    fn rustup_exit_100_means_updates_and_the_installed_version_is_the_old_one() {
        use crate::shell::mock::{MockRunner, ctx};
        // As printed by rustup 1.29, plus a nightly.
        let out = "stable-aarch64-apple-darwin - update available: 1.99.1 (58cf8f9c3 2026-10-13) -> 1.101.0 (4fe83d837 2026-12-22)\n\
                   nightly-aarch64-apple-darwin - update available: 1.103.0-nightly (aaa 2026-12-01) -> 1.103.0-nightly (bbb 2026-12-28)\n";
        let c = ctx(MockRunner::new(&["rustup"]).on("rustup check", 100, out));
        let r = Rustup.scan(&c).unwrap();
        assert_eq!((r.updates[0].current.as_str(), r.updates[0].latest.as_str()), ("1.99.1", "1.101.0"));
        assert_eq!((r.updates[1].current.as_str(), r.updates[1].latest.as_str()), ("1.103.0 (2026-12-01)", "1.103.0 (2026-12-28)"));
        for u in &r.updates {
            assert_eq!(Rustup.installed_version(&c, &u.name).as_ref(), Some(&u.current));
            assert!(version::is_newer(&u.latest, &u.current));
        }
        for (status, out) in [(1, ""), (1, "stable-x - up to date: 1.99.1 (a 2026-10-13)\n"), (0, "something else\n")] {
            assert!(Rustup.scan(&ctx(MockRunner::new(&["rustup"]).on("rustup check", status, out))).is_err());
        }
    }

    #[test]
    fn crates_index_and_a_silent_gem_server() {
        use crate::shell::mock::{MockRunner, ctx};
        assert_eq!(["a", "ab", "abc", "Serde"].map(index_path), ["1/a", "2/ab", "3/a/abc", "se/rd/serde"]);
        let v = |vers: &str, yanked: bool| format!("{{\"name\":\"x\",\"vers\":\"{vers}\",\"yanked\":{yanked}}}\n");
        let index = v("1.9.0", false) + &v("1.10.0+build-1", false) + &v("1.11.0", true) + &v("2.0.0-foo.1", false);
        assert_eq!(newest_release(&index).as_deref(), Some("1.10.0+build-1"));
        assert_eq!(newest_release(&v("0.1.0-alpha.1", false)), None);
        let gem = |remote: &str| Gem.scan(&ctx(MockRunner::new(&["gem"]).on("gem outdated", 0, "").on("gem list --remote --exact rake", 0, remote)));
        assert!(gem("\n").is_err() && gem("rake (13.4.2)\n").unwrap().updates.is_empty());
    }

    #[test]
    fn parses_cargo_and_gem() {
        let l = parse_install_list("ripgrep v14.1.0:\n    rg\nlocal v0.1.0 (/src/local):\n    local\n");
        assert_eq!(l, vec![("ripgrep".to_string(), "14.1.0".to_string())]);
        let g = parse_gem("rake (13.0.6 < 13.2.1)\nminitest (5.16.0 < 5.25.1)\n", false);
        assert_eq!(g.len(), 2);
        assert_eq!(g[0].rollback.as_ref().unwrap().join(" "), "gem uninstall rake -v 13.2.1");
        let g = parse_gem("rake (13.0.6 < 13.2.1)\n", true);
        assert!(g[0].support == Support::Manual && g[0].command.is_none() && g[0].hint.is_some(), "a folder of the administrator");
    }
}

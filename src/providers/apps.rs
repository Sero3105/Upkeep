//! Applications in /Applications and ~/Applications. For each app Upkeep picks the official
//! channel, in this order:
//!   App Store (→ `mas` provider) · Microsoft AutoUpdate (→ `msupdate` provider) ·
//!   Homebrew cask that owns it · the vendor's Sparkle feed · the Homebrew cask catalog.
//! Downloads always go through `upkeep __app-install`, which verifies bundle id, code signature,
//! Team ID (same developer as the installed app) and Gatekeeper before replacing anything.

use super::catalog::{self, Entry};
use super::{Provider, by_hand, plist_strings, unescape_xml, unmark};
use crate::model::*;
use crate::shell::Ctx;
use crate::version;
use std::collections::HashMap;
use std::path::Path;

pub struct Apps;

pub const CASKROOMS: [&str; 2] = ["/opt/homebrew/Caskroom", "/usr/local/Caskroom"];
pub const MSUPDATE: &str = "/Library/Application Support/Microsoft/MAU2.0/Microsoft AutoUpdate.app/Contents/MacOS/msupdate";

struct App {
    name: String,
    file: String,
    path: String,
    id: String,
    short: String,
    build: String,
    feed: Option<String>,
    source: &'static str,
}

/// Newest stable appcast item this Mac can install.
#[derive(Debug, PartialEq)]
pub struct Cast {
    pub build: String,
    pub short: String,
    pub url: Option<String>,
}

impl Provider for Apps {
    fn id(&self) -> &'static str {
        "apps"
    }
    fn name(&self) -> &'static str {
        "Applications"
    }
    fn category(&self) -> Category {
        Category::Apps
    }
    fn available(&self, _ctx: &Ctx) -> bool {
        true
    }

    fn scan(&self, ctx: &Ctx) -> Result<ScanResult, String> {
        let mut res = ScanResult::default();
        let apps = find_apps(ctx);
        let online = ctx.config.check_appcasts;
        let idx = if online && ctx.has("brew") {
            let (idx, problem) = catalog::load(ctx);
            res.warnings.extend(problem);
            idx
        } else {
            vec![]
        };
        let os = ctx.out(&["sw_vers", "-productVersion"], 10).unwrap_or_default().trim().to_string();
        let os = os.as_str();
        // Appcast checks hit the network: run them concurrently. None = no feed read, Some(None) = nothing for this Mac.
        let casts: Vec<Option<Option<Cast>>> = std::thread::scope(|s| {
            let hs: Vec<_> = apps
                .iter()
                .map(|a| {
                    s.spawn(move || {
                        let feed = a.feed.as_deref().filter(|f| f.starts_with("https://") && online)?;
                        let xml = ctx.out(&["curl", "-fsSL", "--proto", "=https", "--max-time", "10", feed], 15)?;
                        xml.contains("<item").then(|| latest_from_appcast(&xml, os, &a.build))
                    })
                })
                .collect();
            hs.into_iter().map(|h| h.join().ok().flatten()).collect()
        });
        let exe = std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "upkeep".into());
        let ms = Path::new(MSUPDATE).exists();
    // Apps Microsoft AutoUpdate actually updates (VS Code, OneDrive… have their own updaters).
    const MAU_APPS: [&str; 7] = ["com.microsoft.Word", "com.microsoft.Excel", "com.microsoft.Powerpoint", "com.microsoft.Outlook", "com.microsoft.onenote.mac", "com.microsoft.teams2", "com.microsoft.edgemac"];

        let mut by_id: HashMap<&str, Vec<&App>> = HashMap::new();
        for (a, cast) in apps.iter().zip(casts) {
            by_id.entry(&a.id).or_default().push(a);
            let entry = catalog::lookup(&idx, &a.file, &a.id);
            let owned_cask = entry.filter(|e| CASKROOMS.iter().any(|r| Path::new(r).join(&e.token).is_dir()));
            let microsoft = ms && MAU_APPS.contains(&a.id.as_str());
            let (mut update, how) = plan_update(a, cast, entry, owned_cask.is_some(), microsoft, os, &exe);
            if online && how.as_deref() == Some(FEED_SILENT) {
                res.warnings.push(format!("{}: its update feed did not answer", a.name));
            }
            res.installed.push(Installed {
                name: a.name.clone(),
                version: a.short.clone(),
                category: Category::Apps,
                provider: "apps".into(),
                source: if owned_cask.is_some() { "Homebrew cask".into() } else if microsoft { "Microsoft AutoUpdate".into() } else { a.source.into() },
                path: Some(a.path.clone()),
                note: how,
                key: Some(a.id.clone()),
            });
            // `installed_version` reads the first copy with this file name: only that one can be verified.
            if let Some(u) = &mut update && let Some(first) = apps.iter().find(|b| b.file == a.file).filter(|b| b.path != a.path) {
                u.name = format!("{} ({})", a.name, Path::new(&a.path).parent().unwrap_or(Path::new("/")).display());
                by_hand(u, format!("This is a second copy, at {}. Upkeep updates only {}. Move this copy to the Trash, or update it from its own menu.", a.path, first.path));
            }
            res.updates.extend(update);
        }
        for (id, list) in by_id.iter().filter(|(_, l)| l.len() > 1) {
            let paths: Vec<String> = list.iter().map(|a| format!("{} ({})", a.path, a.short)).collect();
            res.issues.push(
                HealthIssue::new(Severity::Warning, format!("Duplicate app: {}", list[0].name), format!("App {id}"), paths.join(", "))
                    .consequence("Spotlight/Dock may open the stale copy; wastes disk space.")
                    .fix("Keep one copy (usually /Applications) and move the other to the Trash."),
            );
        }
        Ok(res)
    }

    fn expire(&self) {
        unmark(catalog::CHECKED);
    }

    /// With the build, "2.0 (200)": the only thing that changes in some updates.
    fn installed_version(&self, ctx: &Ctx, name: &str) -> Option<String> {
        let file = format!("{name}.app");
        find_apps(ctx).into_iter().find(|a| a.file == file).map(|a| version::with_build(&a.short, &a.build))
    }
}

const FEED_SILENT: &str = "update not verifiable: its update feed was not read";

/// Which channel updates this app, and the note shown when none can be checked.
fn plan_update(a: &App, cast: Option<Option<Cast>>, entry: Option<&Entry>, cask_owned: bool, microsoft: bool, os: &str, exe: &str) -> (Option<Update>, Option<String>) {
    if a.source == "Mac App Store" || microsoft {
        return (None, None); // `mas` / `msupdate` providers report these.
    }
    let base = |latest: String, source: &str| Update {
        name: a.name.clone(),
        provider: "apps".into(),
        category: Category::Apps,
        current: a.short.clone(),
        latest,
        source: source.into(),
        support: Support::Supported,
        ..Default::default()
    };
    let admin = crate::appinstall::needs_root(Path::new(&a.path));
    let install = |src: &str| {
        let backup = crate::appinstall::backup_path(&a.path, &a.short).to_string_lossy().into_owned();
        (Some(vec![exe.to_string(), "__app-install".into(), a.path.clone(), src.to_string()]), Some(vec![exe.to_string(), "__app-restore".into(), backup, a.path.clone()]))
    };

    let too_new = entry.filter(|e| version::is_newer(&e.version, &a.short) && version::is_newer(&e.min_os, os));
    let too_new = too_new.map(|e| format!("{} needs macOS {} or later", e.version, e.min_os));

    if let Some(e) = entry.filter(|_| cask_owned) {
        if too_new.is_some() {
            return (None, too_new);
        }
        // Cask-managed app that updates itself but fell behind: brew upgrades it (with --greedy).
        if version::is_newer(&e.version, &a.short) {
            let mut u = base(e.version.clone(), "Homebrew cask");
            u.command = super::argv(&["brew", "upgrade", "--cask", "--greedy", &e.token]);
            u.prefetch = super::argv(&["brew", "fetch", "--cask", &e.token]);
            u.cask = Some(e.token.clone());
            u.app_path = Some(a.path.clone());
            u.requires_admin = e.pkg;
            u.hint = Some("Homebrew cannot downgrade casks: rollback not available.".into());
            return (Some(u), None);
        }
        return (None, None);
    }
    let feed_checked = cast.is_some();
    let installed = version::with_build(&a.short, &a.build);
    if let Some(c) = cast.flatten().filter(|c| version::is_newer(&version::with_build(&c.short, &c.build), &installed)) {
        // Feeds may give only the build, which for many apps is the visible version too.
        let short = if !c.short.is_empty() { &c.short } else if a.build == a.short { &c.build } else { &a.short };
        let mut u = base(short.clone(), "Sparkle feed (vendor)");
        if !version::is_newer(short, &a.short) {
            // Only the build changes: show it, or the update would read "1.0 → 1.0" and never look done.
            (u.current, u.latest) = (installed, version::with_build(short, &c.build));
        }
        match c.url.filter(|u| supported_archive(u)) {
            Some(url) => {
                (u.command, u.rollback) = install(&url);
                u.independent = true;
                u.requires_admin = admin;
                u.hint = Some("Downloaded from the vendor feed; installed only if signed by the same developer and accepted by Gatekeeper.".into());
            }
            None => {
                u.support = Support::Manual;
                u.hint = Some(format!("Open {} and use its “Check for Updates…” menu.", a.name));
            }
        }
        return (Some(u), None);
    }
    if let Some(e) = entry {
        if too_new.is_some() {
            return (None, too_new);
        }
        if version::is_newer(&e.version, &a.short) {
            let mut u = base(e.version.clone(), &format!("Homebrew catalog ({})", e.token));
            if e.pkg {
                // Installer packages can't be swapped bundle-by-bundle: let brew run the vendor .pkg.
                u.command = super::argv(&["brew", "install", "--cask", "--force", &e.token]);
                u.prefetch = super::argv(&["brew", "fetch", "--cask", &e.token]);
                u.requires_admin = true;
                u.app_path = Some(a.path.clone());
                u.notes.push("installer package: the app becomes Homebrew-managed".into());
            } else {
                (u.command, u.rollback) = install(&format!("cask:{}", e.token));
                u.independent = true;
                u.requires_admin = admin;
                u.hint = Some("Vendor download via Homebrew (checksum), then same-developer + Gatekeeper checks.".into());
            }
            u.cask = Some(e.token.clone());
            return (Some(u), None);
        }
        return (None, None);
    }
    let note = match a.source {
        "self-updating (Squirrel)" => "updates itself when opened (Electron/Squirrel): channel not readable from outside",
        "Sparkle" if a.feed.is_none() => "updates itself (Sparkle) but publishes no feed URL: use its “Check for Updates…” menu",
        _ if feed_checked => return (None, None),
        _ if a.feed.is_some() => FEED_SILENT,
        _ => "update not verifiable: no official update channel found",
    };
    (None, Some(note.into()))
}

fn supported_archive(url: &str) -> bool {
    let u = url.to_lowercase();
    let path = u.split(['?', '#']).next().unwrap_or("");
    [".zip", ".dmg", ".tar.gz", ".tar.xz", ".tar.bz2", ".tgz", ".tbz"].iter().any(|x| path.ends_with(x))
}

fn find_apps(ctx: &Ctx) -> Vec<App> {
    let mut bundles = vec![];
    for dir in &ctx.app_dirs {
        let Ok(rd) = std::fs::read_dir(dir) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "app") {
                bundles.push(p);
            } else if p.is_dir() && !p.ends_with("Utilities") {
                // Vendor folders like "/Applications/Epson Software/*.app"
                if let Ok(sub) = std::fs::read_dir(&p) {
                    bundles.extend(sub.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "app")));
                }
            }
        }
    }
    bundles.iter().filter_map(|b| read_app(ctx, b)).collect()
}

fn read_app(ctx: &Ctx, bundle: &Path) -> Option<App> {
    let plist = bundle.join("Contents/Info.plist");
    let v = plist_strings(ctx, &plist.to_string_lossy(), &["CFBundleIdentifier", "CFBundleShortVersionString", "CFBundleVersion", "SUFeedURL"]);
    let id = v[0].clone()?;
    if id.starts_with("com.apple.") {
        return None; // Updated with macOS itself (includes Safari web apps).
    }
    let has = |rel: &str| bundle.join(rel).exists();
    let feed = v[3].clone();
    let source = if has("Contents/_MASReceipt/receipt") {
        "Mac App Store"
    } else if feed.is_some() || has("Contents/Frameworks/Sparkle.framework") {
        "Sparkle"
    } else if has("Contents/Frameworks/Squirrel.framework") {
        "self-updating (Squirrel)"
    } else {
        "manual"
    };
    let build = v[2].clone().unwrap_or_default();
    Some(App {
        name: bundle.file_stem()?.to_string_lossy().into_owned(),
        file: bundle.file_name()?.to_string_lossy().into_owned(),
        path: bundle.to_string_lossy().into_owned(),
        id,
        short: v[1].clone().unwrap_or_else(|| build.clone()),
        build,
        feed,
        source,
    })
}

/// Newest item of a Sparkle appcast, outside special channels, that a Mac on macOS `os` with
/// `installed_build` of the app can install.
pub fn latest_from_appcast(xml: &str, os: &str, installed_build: &str) -> Option<Cast> {
    xml.split("<item")
        .skip(1)
        .map(|item| &item[..item.find("</item>").unwrap_or(item.len())])
        .filter(|item| !item.contains("<sparkle:channel>"))
        .filter_map(|item| {
            // Deltas patch one exact old build, and may come before the full download.
            let (item, _) = cut(item, "sparkle:deltas");
            let (item, announced) = cut(&item, "sparkle:informationalUpdate");
            if announced.is_some_and(|a| only_announced(&a, installed_build)) {
                return None;
            }
            // No full download: an announcement with a link.
            let enclosure = &item[item.find("<enclosure")?..];
            let above = |k: &str, have: &str| field(&item, k).is_some_and(|min| version::is_newer(&min, have));
            let fits = !above("sparkle:minimumSystemVersion", os)
                && !above("sparkle:minimumUpdateVersion", installed_build)
                && !field(&item, "sparkle:maximumSystemVersion").is_some_and(|max| version::is_newer(os, &max))
                && field(&item, "sparkle:hardwareRequirements").is_none_or(|h| h.split(',').all(|r| r.trim().is_empty() || (r.trim() == "arm64" && cfg!(target_arch = "aarch64"))))
                && field(enclosure, "sparkle:os").is_none_or(|o| o == "macos");
            fits.then_some(Cast {
                build: field(&item, "sparkle:version")?,
                short: field(&item, "sparkle:shortVersionString").unwrap_or_default(),
                url: field(enclosure, "url"),
            })
        })
        .max_by(|a, b| version::compare(&version::with_build(&a.short, &a.build), &version::with_build(&b.short, &b.build)))
}

/// `item` without its `<tag>` element, and that element's content.
fn cut(item: &str, tag: &str) -> (String, Option<String>) {
    let Some(start) = item.find(&format!("<{tag}")) else { return (item.to_string(), None) };
    let (open, close) = (&item[start..], format!("</{tag}>"));
    let (body, rest) = match (open.find("/>"), open.find('>')) {
        (Some(e), Some(gt)) if e < gt => ("", &open[e + 2..]),
        _ => open.split_once(&close).unwrap_or((open, "")),
    };
    (format!("{}{rest}", &item[..start]), Some(body.to_string()))
}

/// `informationalUpdate` applies to everyone, or just to the installed builds it lists.
fn only_announced(body: &str, installed_build: &str) -> bool {
    let builds: Vec<&str> = body.split("<sparkle:version>").skip(1).filter_map(|s| s.split('<').next()).collect();
    let below = field(body, "sparkle:belowVersion");
    (builds.is_empty() && below.is_none())
        || builds.iter().any(|b| version::compare(b.trim(), installed_build).is_eq())
        || below.is_some_and(|b| version::is_newer(&b, installed_build))
}

/// `<k>v</k>` element or `k="v"` attribute.
fn field(item: &str, k: &str) -> Option<String> {
    let open = format!("<{k}>");
    if let Some(i) = item.find(&open) {
        let rest = &item[i + open.len()..];
        return Some(unescape_xml(rest[..rest.find('<')?].trim()));
    }
    // Attribute: must follow whitespace (attributes are often on their own line).
    let attr = format!("{k}=\"");
    let mut from = 0;
    while let Some(off) = item[from..].find(&attr) {
        let at = from + off;
        if item[..at].ends_with(char::is_whitespace) {
            let i = at + attr.len();
            return Some(unescape_xml(&item[i..i + item[i..].find('"')?]));
        }
        from = at + attr.len();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::mock::{MockRunner, ctx};

    #[test]
    fn appcast_picks_newest_stable_item_with_url() {
        let xml = r#"<rss><channel>
            <item><title>2.0</title><enclosure url="https://x/a-2.0.zip" sparkle:version="200" sparkle:shortVersionString="2.0"/></item>
            <item><sparkle:version>310</sparkle:version><x sparkle:url="no"/><sparkle:shortVersionString>3.1</sparkle:shortVersionString><enclosure
                url="https://x/a-3.1.dmg" length="1"/></item>
            <item><sparkle:channel>beta</sparkle:channel><sparkle:version>400</sparkle:version></item>
        </channel></rss>"#;
        let latest_from_appcast = |xml| latest_from_appcast(xml, "27.3.1", "100");
        assert_eq!(latest_from_appcast(xml), Some(Cast { build: "310".into(), short: "3.1".into(), url: Some("https://x/a-3.1.dmg".into()) }));
        assert_eq!(latest_from_appcast("<rss/>"), None);
        assert!(supported_archive("https://x/a.dmg?x=1") && !supported_archive("https://x/a.pkg") && !supported_archive("https://x/a.delta"));
    }

    #[test]
    fn appcast_skips_what_this_mac_cannot_install() {
        let good = r#"<item><enclosure url="https://x/2.zip" sparkle:version="200" sparkle:shortVersionString="2.0"/></item>"#;
        let build = |extra: &str| {
            let xml = format!(r#"{good}<item>{extra}<sparkle:version>300</sparkle:version><enclosure url="https://x/3.zip"/></item>"#);
            let c = latest_from_appcast(&xml, "27.3.1", "100").unwrap();
            assert!(c.build != "300" || c.url.as_deref() == Some("https://x/3.zip"), "{extra}: {c:?}");
            c.build
        };
        for skipped in [
            "<sparkle:minimumSystemVersion>99.0</sparkle:minimumSystemVersion>",
            "<sparkle:maximumSystemVersion>26.9</sparkle:maximumSystemVersion>",
            "<sparkle:minimumUpdateVersion>150</sparkle:minimumUpdateVersion>",
            "<sparkle:hardwareRequirements>quantum</sparkle:hardwareRequirements>",
            "<sparkle:informationalUpdate/>",
            "<sparkle:informationalUpdate></sparkle:informationalUpdate>",
            "<sparkle:informationalUpdate><sparkle:version>90</sparkle:version><sparkle:version>100</sparkle:version></sparkle:informationalUpdate>",
            "<sparkle:informationalUpdate><sparkle:belowVersion>120</sparkle:belowVersion></sparkle:informationalUpdate>",
        ] {
            assert_eq!(build(skipped), "200", "{skipped}");
        }
        for fine in [
            "<sparkle:minimumSystemVersion>27.3</sparkle:minimumSystemVersion><sparkle:maximumSystemVersion>27.3.1</sparkle:maximumSystemVersion>",
            "<sparkle:informationalUpdate><sparkle:version>90</sparkle:version></sparkle:informationalUpdate>",
            r#"<sparkle:deltas><enclosure url="https://x/3-from-100.delta" sparkle:deltaFrom="100" sparkle:version="300"/></sparkle:deltas>"#,
        ] {
            assert_eq!(build(fine), "300", "{fine}");
        }
        assert_eq!(latest_from_appcast("<item><sparkle:version>300</sparkle:version><link>https://x</link></item>", "27.3.1", "100"), None, "nothing to download");
    }

    #[test]
    fn a_build_only_update_is_offered_until_that_build_is_installed() {
        let cast = |short: &str, build: &str| Some(Some(Cast { build: build.into(), short: short.into(), url: Some("https://v/foo.zip".into()) }));
        let plan = |a: &App, c| plan_update(a, c, None, false, false, "27.3.1", "u").0.map(|u| (u.current, u.latest));
        let mut a = app("Sparkle", Some("f"));
        let s = |c: &str, l: &str| Some((c.to_string(), l.to_string()));
        assert_eq!(plan(&a, cast("1.0", "101")), s("1.0 (100)", "1.0 (101)"));
        assert_eq!(plan(&a, cast("1.0", "100")), None);
        assert_eq!(plan(&a, cast("2.0", "5")), s("1.0", "2.0"), "another build scheme");
        assert_eq!(plan(&a, cast("0.9", "999")), None);
        assert_eq!(plan(&a, cast("", "101")), s("1.0 (100)", "1.0 (101)"));
        a.build = "1.0".into();
        assert_eq!(plan(&a, cast("", "1.1")), s("1.0", "1.1"));
    }

    fn app(source: &'static str, feed: Option<&str>) -> App {
        App { name: "Foo".into(), file: "Foo.app".into(), path: "/Applications/Foo.app".into(), id: "com.x.foo".into(), short: "1.0".into(), build: "100".into(), feed: feed.map(String::from), source }
    }

    #[test]
    fn channel_priority() {
        let e = Entry { app: "Foo.app".into(), token: "foo".into(), version: "2.0".into(), ids: vec![], pkg: false, min_os: "13".into() };
        let cast = || Some(Some(Cast { build: "200".into(), short: "2.0".into(), url: Some("https://v/foo.zip".into()) }));
        let plan_update = |a: &App, cast, entry, owned, ms, exe: &str| plan_update(a, cast, entry, owned, ms, "27.3.1", exe);
        // cask-owned → brew upgrade --greedy
        let (u, _) = plan_update(&app("Sparkle", Some("f")), cast(), Some(&e), true, false, "upkeep");
        assert_eq!(u.unwrap().command.unwrap().join(" "), "brew upgrade --cask --greedy foo");
        // Sparkle feed beats catalog, installs through the verifier, with rollback
        let (u, _) = plan_update(&app("Sparkle", Some("f")), cast(), Some(&e), false, false, "upkeep");
        let u = u.unwrap();
        assert_eq!(u.command.as_ref().unwrap()[1..].join(" "), "__app-install /Applications/Foo.app https://v/foo.zip");
        assert_eq!(u.rollback.as_ref().unwrap()[1], "__app-restore");
        // catalog only
        let (u, _) = plan_update(&app("manual", None), None, Some(&e), false, false, "upkeep");
        assert_eq!(u.unwrap().command.unwrap()[3], "cask:foo");
        // pkg cask → brew install --force, admin
        let pkg = Entry { pkg: true, ..e.clone() };
        let u = plan_update(&app("manual", None), None, Some(&pkg), false, false, "upkeep").0.unwrap();
        assert!(u.requires_admin && u.command.unwrap().contains(&"--force".to_string()));
        // App Store / Microsoft: other providers
        assert!(plan_update(&app("Mac App Store", None), cast(), Some(&e), false, false, "u").0.is_none());
        assert!(plan_update(&app("manual", None), None, Some(&e), false, true, "u").0.is_none());
        // needs a newer macOS → said, not offered
        let future = Entry { min_os: "99".into(), ..e.clone() };
        for owned in [true, false] {
            let (u, note) = plan_update(&app("manual", None), None, Some(&future), owned, false, "u");
            assert!(u.is_none() && note.unwrap() == "2.0 needs macOS 99 or later");
        }
        // feed that did not answer, or has nothing for this Mac
        assert_eq!(plan_update(&app("Sparkle", Some("f")), None, None, false, false, "u").1.as_deref(), Some(FEED_SILENT));
        assert_eq!(plan_update(&app("Sparkle", Some("f")), Some(None), None, false, false, "u"), (None, None));
        // nothing known → honest note
        let (u, note) = plan_update(&app("self-updating (Squirrel)", None), None, None, false, false, "u");
        assert!(u.is_none() && note.unwrap().contains("Squirrel"));
    }

    fn fake_app(root: &Path, dir: &str, name: &str, id: &str, ver: &str, extra: &[&str]) {
        let c = root.join(dir).join(format!("{name}.app/Contents"));
        std::fs::create_dir_all(&c).unwrap();
        let plist = format!(
            "<?xml version=\"1.0\"?><plist><dict><key>CFBundleIdentifier</key><string>{id}</string>\
             <key>CFBundleShortVersionString</key><string>{ver}</string><key>CFBundleVersion</key><string>{ver}</string></dict></plist>"
        );
        std::fs::write(c.join("Info.plist"), plist).unwrap();
        for e in extra {
            std::fs::create_dir_all(c.join(e).parent().unwrap()).unwrap();
            std::fs::write(c.join(e), "").unwrap();
        }
    }

    #[test]
    fn only_the_copy_that_can_be_verified_is_updated() {
        let tmp = std::env::temp_dir().join(format!("upkeep-copies-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        fake_app(&tmp, "A", "Two", "com.x.two", "1.0", &[]);
        fake_app(&tmp, "B", "Two", "com.x.two", "0.9", &[]);
        for d in ["A", "B"] {
            let p = tmp.join(d).join("Two.app/Contents/Info.plist");
            let xml = std::fs::read_to_string(&p).unwrap().replace("</dict>", "<key>SUFeedURL</key><string>https://x/feed</string></dict>");
            std::fs::write(p, xml).unwrap();
        }
        let feed = r#"<item><sparkle:version>2.0</sparkle:version><sparkle:shortVersionString>2.0</sparkle:shortVersionString><enclosure url="https://x/2.zip"/></item>"#;
        let mut c = ctx(MockRunner::new(&[]).on("curl -fsSL --proto =https --max-time 10 https://x/feed", 0, feed).on("sw_vers -productVersion", 0, "27.3.1"));
        c.app_dirs = ["A", "B"].map(|d| tmp.join(d).to_string_lossy().into_owned()).to_vec();
        let u = Apps.scan(&c).unwrap().updates;
        assert!(u.len() == 2 && u[0].name == "Two" && u[0].support == Support::Supported);
        assert!(u[1].support == Support::Manual && u[1].command.is_none() && u[1].id() != u[0].id());
        assert!(u[1].hint.as_ref().unwrap().contains(&*tmp.join("B/Two.app").to_string_lossy()));
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn detects_sources_duplicates_and_skips_apple_apps() {
        let tmp = std::env::temp_dir().join(format!("upkeep-apps-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        fake_app(&tmp, "A", "Store", "com.x.store", "1.0", &["_MASReceipt/receipt"]);
        fake_app(&tmp, "A", "Dup", "com.x.dup", "1.0", &[]);
        fake_app(&tmp, "B", "Dup", "com.x.dup", "0.9", &[]);
        fake_app(&tmp, "A", "Safari", "com.apple.Safari", "18.0", &[]);
        fake_app(&tmp, "A/Vendor", "Nested", "com.x.nested", "2.0", &["Frameworks/Sparkle.framework/x"]);
        let mut c = ctx(MockRunner::new(&[]));
        c.app_dirs = vec![tmp.join("A").to_string_lossy().into(), tmp.join("B").to_string_lossy().into()];
        let r = Apps.scan(&c).unwrap();
        let src = |n: &str| r.installed.iter().find(|i| i.name == n).map(|i| i.source.clone());
        assert_eq!(src("Store").as_deref(), Some("Mac App Store"));
        assert_eq!(src("Nested").as_deref(), Some("Sparkle"));
        assert_eq!(src("Safari"), None);
        assert_eq!(r.installed.len(), 4);
        assert!(r.issues.iter().any(|i| i.title == "Duplicate app: Dup"));
        assert_eq!(Apps.installed_version(&c, "Nested").as_deref(), Some("2.0 (2.0)"));
        let _ = std::fs::remove_dir_all(&tmp);
    }
}

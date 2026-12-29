//! Installs a self-updating (Sparkle) app's update from its vendor feed, the way Sparkle would,
//! but with stricter checks before touching anything:
//!   HTTPS download → unpack (zip / dmg / tar) → same bundle id → copy next to the installed app →
//!   that copy: SAME Team ID as the installed app → Gatekeeper → valid Developer ID signature,
//!   notarized → newer version → swap.
//! The old bundle is kept as a backup (rollback = put it back). Runs as `upkeep __app-install`.

use crate::config;
use crate::shell::{RunOpts, Runner, SystemRunner};
use crate::version;
use std::cmp::Ordering;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

fn run(args: &[&str]) -> Result<String, String> {
    let out = Command::new(args[0]).args(&args[1..]).stdin(Stdio::inherit()).output().map_err(|e| format!("{}: {e}", args[0]))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr))
    } else {
        Err(format!("`{}` failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim()))
    }
}

/// Plain command, or the same through `sudo` when the user can't write there.
/// sudo inherits the terminal, so the password prompt is the normal one.
fn run_maybe_sudo(args: &[&str], needs_root: bool) -> Result<String, String> {
    if !needs_root {
        return run(args);
    }
    let mut a = vec!["sudo"];
    a.extend_from_slice(args);
    let st = Command::new("sudo").args(&a[1..]).status().map_err(|e| e.to_string())?;
    if st.success() { Ok(String::new()) } else { Err(format!("`{}` failed", a.join(" "))) }
}

fn plist(app: &Path, key: &str) -> Option<String> {
    let s = crate::providers::plist_strings(&crate::shell::Ctx::system(Default::default()), &app.join("Contents/Info.plist").to_string_lossy(), &[key]);
    s.into_iter().next().flatten()
}

fn versions(app: &Path) -> (String, String) {
    (plist(app, "CFBundleShortVersionString").unwrap_or_default(), plist(app, "CFBundleVersion").unwrap_or_default())
}

/// The version people see decides; the build number settles a tie, or a version that isn't
/// plain numbers ("1.0-beta2"). Build first would refuse 2.0 (build 5) over 1.9 (build 1234),
/// and accept the way back.
fn newer(new: &(String, String), old: &(String, String)) -> bool {
    let plain = |v: &str| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    let builds = !new.1.is_empty() && !old.1.is_empty();
    match version::compare(&new.0, &old.0) {
        o if o != Ordering::Equal && (!builds || plain(&new.0) && plain(&old.0)) => o == Ordering::Greater,
        _ => builds && version::is_newer(&new.1, &old.1),
    }
}

/// Signature checks go through `Runner`, so tests can fake their answers.
fn check(r: &dyn Runner, argv: &[&str]) -> Result<String, String> {
    let x = r.run(argv, &RunOpts { timeout: Duration::from_secs(600), detach_tty: false, ..Default::default() });
    if x.ok() { Ok(x.out + &x.err) } else { Err(x.err.trim().to_string()) }
}

fn team_id(r: &dyn Runner, app: &Path) -> Option<String> {
    let text = check(r, &["codesign", "-dv", "--verbose=2", &app.to_string_lossy()]).ok()?;
    // Alphanumeric only ("not set" is not): it ends up inside a code requirement.
    text.lines().find_map(|l| l.strip_prefix("TeamIdentifier=")).filter(|t| t.bytes().all(|b| b.is_ascii_alphanumeric())).map(str::to_string)
}

/// Signed by `team`, accepted by Gatekeeper, notarized, and not modified since.
fn verify(r: &dyn Runner, app: &Path, team: &str) -> Result<(), String> {
    let path = app.to_string_lossy();
    let found = team_id(r, app).ok_or("downloaded app is not signed")?;
    if found != team {
        return Err(format!("Team ID mismatch: installed app signed by {team}, download by {found}. Not installing."));
    }
    // Before codesign: `notarized` below only knows tickets macOS has already looked up.
    check(r, &["spctl", "--assess", "--type", "execute", &path]).map_err(|e| format!("Gatekeeper rejected the download: {e}"))?;
    // Apple-issued Developer ID certificate of that team. The two OIDs mark its issuer and its leaf (Apple TN3127).
    let rule = format!(
        "=anchor apple generic and certificate 1[field.1.2.840.113635.100.6.2.6] and certificate leaf[field.1.2.840.113635.100.6.1.13] and certificate leaf[subject.OU] = \"{team}\" and notarized"
    );
    check(r, &["codesign", "--verify", "--deep", "--strict", "-R", &rule, &path]).map_err(|e| format!("signature check failed: {e}"))?;
    Ok(())
}

fn find_app(dir: &Path, bundle_id: &str, depth: u8) -> Option<PathBuf> {
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let p = e.path();
        if p.extension().is_some_and(|x| x == "app") {
            if plist(&p, "CFBundleIdentifier").as_deref() == Some(bundle_id) {
                return Some(p);
            }
        } else if depth > 0 && p.is_dir() && !p.is_symlink()
            && let Some(f) = find_app(&p, bundle_id, depth - 1) {
                return Some(f);
            }
    }
    None
}

pub fn writable(p: &Path) -> bool {
    crate::providers::writable(&p.to_string_lossy())
}

/// Replacing a bundle needs root only if someone else owns it or /Applications is locked.
/// Read-only bundles you own (common from DMGs) just get `chmod u+w`.
pub fn needs_root(app: &Path) -> bool {
    let mine = std::fs::symlink_metadata(app).is_ok_and(|m| m.uid() == unsafe { libc::getuid() });
    !mine || !writable(app.parent().unwrap_or(Path::new("/")))
}

/// rm -rf that also works on read-only bundles.
fn remove(p: &Path, root: bool) -> Result<String, String> {
    let s = p.to_string_lossy();
    let _ = run_maybe_sudo(&["chmod", "-R", "u+w", &s], root);
    run_maybe_sudo(&["rm", "-rf", &s], root)
}

/// Where the previous version is kept for rollback.
pub fn backup_path(app: &str, version: &str) -> PathBuf {
    let name = Path::new(app).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    config::root().join("backups").join(format!("{name}-{version}.app"))
}

/// Where an update of `app` puts the new bundle (a folder holding it) and, during the swap, the old one.
fn leftovers(app: &Path) -> (PathBuf, PathBuf) {
    (app.with_extension("app.upkeep-new"), app.with_extension("app.upkeep-old"))
}

/// Repair what an interrupted update left behind. `paths`: apps, or folders to search for leftovers.
/// Only call it while no other Upkeep is installing. Returns what the user should know.
/// `sudo`: may ask for the password; without it, leftovers that need root stay where they are.
pub fn recover(paths: &[String], sudo: bool) -> Vec<String> {
    let mut apps = std::collections::BTreeSet::new();
    for p in paths.iter().map(PathBuf::from) {
        if p.extension().is_some_and(|x| x == "app") {
            apps.insert(p);
            continue;
        }
        let list = |d: &Path| std::fs::read_dir(d).into_iter().flatten().flatten().map(|e| e.path()).collect::<Vec<_>>();
        for e in list(&p) {
            // Vendor folders like "/Applications/Epson Software" hold apps too.
            let inside = if e.extension().is_none_or(|x| x != "app") && !e.is_symlink() { list(&e) } else { vec![] };
            for f in inside.into_iter().chain([e]) {
                let app = f.with_extension("");
                if f.extension().is_some_and(|x| x == "upkeep-old" || x == "upkeep-new") && app.extension().is_some_and(|x| x == "app") {
                    apps.insert(app);
                }
            }
        }
    }
    apps.iter().filter_map(|a| recover_app(a, sudo).unwrap_or_else(|e| Some(format!("{}: could not clean up an interrupted update: {e}", a.display())))).collect()
}

fn recover_app(app: &Path, sudo: bool) -> Result<Option<String>, String> {
    let there = |p: &Path| p.symlink_metadata().is_ok();
    let (new, old) = leftovers(app);
    if !there(&new) && !there(&old) {
        return Ok(None);
    }
    let missing = !there(app);
    if missing && !there(&old) {
        return Ok(Some(format!("{} is missing; an unchecked copy of its update is at {}", app.display(), new.display())));
    }
    let root = needs_root(if missing { &old } else { app });
    if root && !sudo {
        return Ok(missing.then(|| format!("an interrupted update left {0} out of place. Put it back with: sudo mv '{1}' '{0}'", app.display(), old.display())));
    }
    if missing {
        run_maybe_sudo(&["mv", &old.to_string_lossy(), &app.to_string_lossy()], root)?;
    } else if there(&old) {
        // Older Upkeep versions restored straight into place: `app` may be half a copy.
        if run(&["codesign", "--verify", "--deep", "--strict", &app.to_string_lossy()]).is_err() {
            return Ok(Some(format!("{} looks damaged; its previous copy is kept at {}", app.display(), old.display())));
        }
        // Files a root helper left inside need root even when the bundle is yours.
        remove(&old, root).or_else(|e| if sudo && !root { remove(&old, true) } else { Err(e) })?;
    }
    if there(&new) {
        remove(&new, root)?;
    }
    Ok(missing.then(|| format!("{}: put back after an interrupted update", app.display())))
}

/// Recover before replacing `app`, and stop if that needs a decision from the user.
fn prepare(app: &str) -> Result<(), String> {
    recover(&[app.to_string()], true).iter().for_each(|m| println!("{m}"));
    let (app, old) = (Path::new(app), leftovers(Path::new(app)).1);
    if old.exists() {
        return Err(format!("an interrupted update left {}: compare it with {} and delete the one you don't need", old.display(), app.display()));
    }
    if app.exists() { Ok(()) } else { Err(format!("{} is not installed", app.display())) }
}

/// Clear error instead of a copy that dies halfway.
/// shortcut: ignores space macOS could purge on demand; ask Foundation for the "important usage" capacity if this refuses too often.
fn room_for(src: &Path, dir: &Path) -> Result<(), String> {
    fn size(p: &Path) -> u64 {
        match p.symlink_metadata() {
            Ok(m) if m.is_dir() => std::fs::read_dir(p).into_iter().flatten().flatten().map(|e| size(&e.path())).sum(),
            Ok(m) => m.len(),
            Err(_) => 0,
        }
    }
    let dev = |p: &Path| p.metadata().map(|m| m.dev()).ok();
    if dev(src) == dev(dir) {
        return Ok(()); // An APFS clone takes no space.
    }
    let c = std::ffi::CString::new(dir.to_string_lossy().as_ref()).map_err(|e| e.to_string())?;
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return Err(format!("{}: {}", dir.display(), std::io::Error::last_os_error()));
    }
    let (need, free) = (size(src), s.f_bavail as u64 * s.f_frsize);
    if need > free {
        return Err(format!("not enough disk space in {}: {:.1} GB needed, {:.1} GB free", dir.display(), need as f64 / 1e9, free as f64 / 1e9));
    }
    Ok(())
}

/// Refuse to replace a running app.
fn closed(app: &Path) -> Result<(), String> {
    // pgrep takes a regular expression: escape names like "Note++ (2).app".
    let mut path = String::new();
    for c in format!("{}/Contents/MacOS/", app.display()).chars() {
        if r"\.[](){}*+?^$|".contains(c) {
            path.push('\\');
        }
        path.push(c);
    }
    let name = app.file_stem().unwrap_or_default().to_string_lossy();
    match Command::new("pgrep").args(["-f", "--", &path]).stdout(Stdio::null()).status().map(|s| s.code()) {
        Ok(Some(1)) => Ok(()),
        Ok(Some(0)) => Err(format!("{name} is open: quit it and try again")),
        x => Err(format!("could not check whether {name} is open: pgrep {x:?}")),
    }
}

/// Root's copy is closed to everyone else until it belongs to root, so what gets verified is what
/// gets installed. No setuid bits: file modes are not covered by the signature.
const STAGE_AS_ROOT: &str = r#"set -e; PATH=/usr/bin:/bin:/usr/sbin:/sbin
mkdir -m 700 "$2"; ditto --clone --noacl "$1" "$3"
chmod -R ug-s,u+w,a+rX,go-w "$3"; chown -hR "$4" "$2"; chmod 755 "$2""#;

/// Never without an app for longer than the two renames, not even if Upkeep is stopped meanwhile.
const SWAP: &str = r#"trap '' HUP INT TERM; PATH=/usr/bin:/bin:/usr/sbin:/sbin
[ ! -e "$3" ] && mv "$1" "$3" || exit 1
mv "$2" "$1" || { mv "$3" "$1"; exit 1; }
[ -z "$4" ] || chown -hR "$4" "$1" || true"#;

/// The new bundle next to the installed one. The copy goes away on drop, unless `swap` used it.
struct Staged {
    app: PathBuf,
    new: PathBuf,
    root: bool,
}

impl Drop for Staged {
    fn drop(&mut self) {
        let dir = leftovers(&self.app).0;
        if dir.exists() {
            let _ = remove(&dir, self.root);
        }
    }
}

impl Staged {
    fn copy(src: &Path, app: &Path) -> Result<Staged, String> {
        let (dir, parent) = (leftovers(app).0, app.parent().unwrap_or(Path::new("/")));
        room_for(src, parent)?;
        let st = Staged { app: app.into(), new: dir.join(app.file_name().unwrap_or_default()), root: needs_root(app) };
        let (from, to) = (src.to_string_lossy(), st.new.to_string_lossy());
        if st.root {
            run_maybe_sudo(&["/bin/sh", "-c", STAGE_AS_ROOT, "sh", &from, &dir.to_string_lossy(), &to, "root:wheel"], true).map_err(|_| "could not copy the app as administrator")?;
        } else {
            std::fs::DirBuilder::new().mode(0o700).create(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
            run(&["ditto", "--clone", &from, &to])?;
            if !writable(&st.new) {
                run(&["chmod", "u+w", &to])?; // Read-only bundles can't move to another folder.
            }
        }
        Ok(st)
    }

    fn swap(self) -> Result<(), String> {
        closed(&self.app)?;
        let old = leftovers(&self.app).1;
        // Root's copy gets the owner of the app it replaces.
        let owner = self.app.symlink_metadata().ok().filter(|_| self.root).map(|m| format!("{}:{}", m.uid(), m.gid())).unwrap_or_default();
        let (app, new, tmp) = (self.app.to_string_lossy(), self.new.to_string_lossy(), old.to_string_lossy());
        run_maybe_sudo(&["/bin/sh", "-c", SWAP, "sh", &app, &new, &tmp, &owner], self.root).map_err(|e| {
            let why = e.rsplit_once("failed: ").map_or("", |x| x.1);
            let hint = if why.contains("not permitted") { ". Allow your terminal in System Settings > Privacy & Security > App Management" } else { "" };
            format!("could not replace {app}: {why}{hint}")
        })?;
        if let Err(e) = remove(&old, self.root) {
            println!("Could not remove {tmp}, the next update will: {e}");
        }
        Ok(())
    }
}

/// Fixed place per app for the download, so an interrupted one can continue.
struct Work {
    dir: PathBuf,
    /// Leave the download for the next try.
    keep: bool,
}

impl Work {
    fn open(app: &Path) -> Result<Work, String> {
        let dir = std::env::temp_dir().join(format!("upkeep-app-{}", app.to_string_lossy().replace('/', "_")));
        let _ = std::fs::DirBuilder::new().mode(0o700).create(&dir);
        if !dir.symlink_metadata().is_ok_and(|m| m.is_dir() && m.uid() == unsafe { libc::getuid() }) {
            return Err(format!("{} is not a folder of yours", dir.display()));
        }
        let w = Work { dir, keep: false };
        w.clear();
        std::fs::create_dir_all(w.dir.join("unpacked")).map_err(|e| e.to_string())?;
        Ok(w)
    }

    /// Unmount the image and drop the unpacked files, also those of an interrupted run.
    fn clear(&self) {
        let mnt = self.dir.join("mnt");
        if mnt.exists() {
            let _ = Command::new("hdiutil").args(["detach", "-quiet", "-force"]).arg(&mnt).stderr(Stdio::null()).status();
            let _ = std::fs::remove_dir(&mnt);
        }
        let _ = remove(&self.dir.join("unpacked"), false);
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        self.clear();
        if !self.keep {
            let _ = remove(&self.dir, false);
        }
    }
}

/// A line for Upkeep itself (see `executor::marker`), at once: stdout is a pipe.
fn tell(line: &str) {
    let mut o = std::io::stdout();
    let _ = writeln!(o, "::{line}").and_then(|_| o.flush());
}

/// Wait for a download, reporting about once a second the bytes `progress` knows of, done and total.
fn follow(child: &mut Child, progress: impl Fn() -> Option<(u64, Option<u64>)>, mut report: impl FnMut(&str)) {
    let mut last = None;
    for tick in 0.. {
        let running = matches!(child.try_wait(), Ok(None));
        if tick % 10 == 0 || !running {
            let now = progress();
            if let Some((done, total)) = now.filter(|_| now != last) {
                report(&format!("bytes {done}{}", total.map(|t| format!(" {t}")).unwrap_or_default()));
                last = now;
            }
        }
        if !running {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// From the last response, if it carries the file: what identifies that file (strong ETag, else
/// its date), and its full size.
fn answer(headers: &str) -> (Option<String>, Option<u64>) {
    let (mut status, mut etag, mut date, mut size) = ("", None, None, None);
    for l in headers.lines() {
        if l.starts_with("HTTP/") {
            (status, etag, date, size) = (l.split(' ').nth(1).unwrap_or(""), None, None, None);
        } else if let Some((k, v)) = l.split_once(':') {
            let v = v.trim();
            match k.to_ascii_lowercase().as_str() {
                "etag" if !v.starts_with("W/") => etag = Some(v.to_string()),
                "last-modified" => date = Some(v.to_string()),
                "content-length" if status == "200" => size = v.parse().ok(),
                // "bytes 100-199/200": the length of a resumed answer is only what was missing.
                "content-range" if status == "206" => size = v.rsplit('/').next().and_then(|n| n.parse().ok()),
                _ => {}
            }
        }
    }
    if matches!(status, "200" | "206") { (etag.or(date), size) } else { (None, None) }
}

/// Fetch `url` into `file`, continuing what an earlier try left there if the server still has the
/// same file. Slow is fine, stalled is not: there is no limit on the total time.
fn download(url: &str, file: &Path) -> Result<(), String> {
    let (origin, tag, headers) = (file.with_extension("url"), file.with_extension("tag"), file.with_extension("headers"));
    let read = |p: &Path| std::fs::read_to_string(p).unwrap_or_default();
    let forget = || [file, &tag, &headers].iter().for_each(|p| drop(std::fs::remove_file(p)));
    if read(&origin) != url {
        forget();
        std::fs::write(&origin, url).map_err(|e| e.to_string())?;
    }
    let proto = if cfg!(test) { "=http" } else { "=https" }; // Tests use a local server without TLS.
    let mut error = String::new();
    for attempt in 0..5 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_secs(2));
        }
        if let Some(t) = answer(&read(&headers)).0 {
            let _ = std::fs::write(&tag, t);
        }
        let same = read(&tag);
        if same.is_empty() {
            forget();
        }
        let partial = file.metadata().is_ok_and(|m| m.len() > 0);
        let mut c = Command::new("curl");
        c.args(["-fL", "--proto", proto, "-sS", "--connect-timeout", "30", "--speed-limit", "1000", "--speed-time", "60", "-C", "-", "-D"]).arg(&headers).arg("-o").arg(file);
        if partial {
            c.args(["-H", &format!("If-Range: {same}")]);
        }
        let fail = |e| format!("curl: {e}");
        let mut child = c.arg(url).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().map_err(fail)?;
        follow(&mut child, || Some((file.metadata().ok()?.len(), answer(&read(&headers)).1)), tell);
        let out = child.wait_with_output().map_err(fail)?;
        error = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let refused = error.contains("error: 4") && !error.contains("error: 429") && !error.contains("error: 408");
        match out.status.code() {
            Some(0) => return Ok(()),
            Some(23) => {
                forget(); // Can't write, most likely a full disk: don't keep it full.
                break;
            }
            Some(22) if refused && !partial => break,
            Some(22) if refused => forget(),
            Some(33 | 36) => forget(), // The file changed, or the server can't continue it.
            _ => {}
        }
    }
    Err(format!("download failed: {error}"))
}

/// Bytes of a download Homebrew is still working on. `cached` is what `brew --cache` prints:
/// ".../<sha256 of the URL>--<name>"; meanwhile the file is "<sha256>[--<name>].incomplete".
/// Homebrew's own business: when that changes, there is simply nothing to report.
fn incomplete(cached: &Path) -> Option<u64> {
    let name = cached.file_name()?.to_string_lossy();
    let sha = name.split("--").next().filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))?;
    let part = std::fs::read_dir(cached.parent()?).ok()?.flatten().find(|e| {
        let n = e.file_name().to_string_lossy().into_owned();
        n.starts_with(sha) && n.ends_with(".incomplete")
    })?;
    Some(part.metadata().ok()?.len())
}

fn fetch_cask(token: &str) -> Result<PathBuf, String> {
    let cache = || run(&["brew", "--cache", "--cask", token]).map(|p| PathBuf::from(p.trim()));
    let mut child = Command::new("brew").args(["fetch", "--cask", token]).env("HOMEBREW_NO_AUTO_UPDATE", "1").spawn().map_err(|e| e.to_string())?;
    // Asked meanwhile, only for the progress: brew takes a moment to answer.
    let early = std::sync::OnceLock::new();
    std::thread::scope(|s| {
        s.spawn(|| cache().map(|p| early.set(p)));
        follow(&mut child, || Some((incomplete(early.get()?)?, None)), tell);
    });
    if !child.wait().is_ok_and(|s| s.success()) {
        return Err(format!("brew fetch --cask {token} failed"));
    }
    cache() // Again: the name can change once the server has answered.
}

/// `source`: an https URL (vendor feed) or `cask:<token>` (vendor download fetched by Homebrew,
/// which checks the cask's sha256 when it has one).
pub fn install(app: &str, source: &str, check_only: bool) -> Result<String, String> {
    if !source.starts_with("cask:") && !source.starts_with("https://") {
        return Err("refusing non-HTTPS download".into());
    }
    install_with(&SystemRunner::new(), app, source, check_only)
}

fn install_with(r: &dyn Runner, app: &str, source: &str, check_only: bool) -> Result<String, String> {
    if !check_only {
        prepare(app)?;
    }
    let app = Path::new(app);
    let id = plist(app, "CFBundleIdentifier").ok_or("installed app has no bundle id")?;
    let old = versions(app);
    let old_team = team_id(r, app).ok_or("installed app is not signed by a developer: refusing to replace it automatically")?;

    // Before the download: finding out after fetching gigabytes wastes the wait.
    if !check_only {
        closed(app)?;
    }

    let mut tmp = Work::open(app)?;
    tell("phase downloading");
    let file = match source.strip_prefix("cask:") {
        Some(token) => {
            println!("Fetching cask {token} with Homebrew");
            fetch_cask(token)?
        }
        None => {
            let f = tmp.dir.join("download");
            println!("Downloading {source}");
            tmp.keep = true;
            download(source, &f)?;
            tmp.keep = false;
            f
        }
    };

    tell("phase installing");
    let mut head = vec![];
    std::fs::File::open(&file).and_then(|f| f.take(8).read_to_end(&mut head)).map_err(|e| format!("{}: {e}", file.display()))?;
    let lower = format!("{source} {}", file.display()).to_lowercase();
    let unpacked = tmp.dir.join("unpacked");
    let search = if head.starts_with(b"PK") {
        run(&["ditto", "-x", "-k", &file.to_string_lossy(), &unpacked.to_string_lossy()])?;
        unpacked
    } else if lower.contains(".dmg") || !head.starts_with(b"xar!") && run(&["hdiutil", "imageinfo", &file.to_string_lossy()]).is_ok() {
        let mnt = tmp.dir.join("mnt");
        run(&["hdiutil", "attach", "-nobrowse", "-readonly", "-noautoopen", "-mountpoint", &mnt.to_string_lossy(), &file.to_string_lossy()])?;
        mnt
    } else if lower.contains(".tar") || lower.ends_with(".tgz") || lower.ends_with(".tbz") {
        run(&["tar", "-xf", &file.to_string_lossy(), "-C", &unpacked.to_string_lossy()])?;
        unpacked
    } else {
        return Err("unsupported package format (installer .pkg?): update it from the app's own menu".into());
    };
    let found = find_app(&search, &id, 2).ok_or(format!("download contains no app with bundle id {id}"))?;

    // Copy first, then check the copy: those exact bytes get installed, and reading a compressed
    // image once instead of three times is much faster.
    let staged = if check_only { None } else { Some(Staged::copy(&found, app)?) };
    if staged.is_some() {
        tmp.clear();
    }
    let new = staged.as_ref().map_or(&found, |s| &s.new);
    tell("phase verifying");
    println!("Verifying signature of {}", new.display());
    verify(r, new, &old_team)?;
    if plist(new, "CFBundleIdentifier").as_ref() != Some(&id) {
        return Err(format!("download is not {id}"));
    }
    let ver = versions(new);
    if !newer(&ver, &old) {
        return Err(format!("download is not newer ({} build {} vs installed {} build {})", ver.0, ver.1, old.0, old.1));
    }
    println!("Verified: {}, Team ID {old_team}, notarized", ver.0);
    let Some(staged) = staged else {
        return Ok(format!("ready to install {}", ver.0));
    };

    tell("phase installing");
    // Previous version → backup (copy, so a failure below never leaves the app missing).
    let backup = backup_path(&app.to_string_lossy(), &old.0);
    save_backup(app, &backup, &id)?;
    if let Err(e) = staged.swap() {
        tmp.keep = true; // Verified: if the app was just reopened, the next try needs no download.
        return Err(e);
    }
    prune_backups(app, &backup, &id);
    println!("Installed {}; previous version kept at {}", ver.0, backup.display());
    Ok(ver.0)
}

fn save_backup(app: &Path, backup: &Path, id: &str) -> Result<(), String> {
    let dir = backup.parent().unwrap_or(Path::new("/"));
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    room_for(app, dir)?;
    // Under its final name only when complete: half a backup must never be restored.
    let part = backup.with_extension("app.partial");
    if part.exists() {
        remove(&part, false)?;
    }
    let copy = ["ditto", "--clone", &app.to_string_lossy(), &part.to_string_lossy()];
    if let Err(e) = run(&copy).or_else(|e| if needs_root(app) { run_maybe_sudo(&copy, true) } else { Err(e) }) {
        let _ = remove(&part, false);
        return Err(format!("could not back up the installed version: {e}"));
    }
    if backup.exists() {
        if plist(backup, "CFBundleIdentifier").as_deref() == Some(id) {
            remove(backup, false)?;
        } else {
            // Another app with the same name, or unreadable: not ours to delete.
            std::fs::rename(backup, backup.with_extension(format!("app.{}", crate::history::new_id()))).map_err(|e| e.to_string())?;
        }
    }
    std::fs::rename(&part, backup).map_err(|e| format!("{}: {e}", backup.display()))
}

/// Keep only the newest backup per app: targeted, not a full software archive.
/// A backup is this app's only if its own bundle id says so and its name is exactly what
/// `backup_path` gives this app at the version inside: "Foo-Bar-1.0" is never Foo's.
fn prune_backups(app: &Path, keep: &Path, id: &str) {
    for e in keep.parent().and_then(|d| std::fs::read_dir(d).ok()).into_iter().flatten().flatten() {
        let p = e.path();
        if p != keep && plist(&p, "CFBundleIdentifier").as_deref() == Some(id) && p == backup_path(&app.to_string_lossy(), &versions(&p).0) {
            let _ = remove(&p, false);
        }
    }
}

/// Rollback: put the backed-up bundle back in place.
pub fn restore(backup: &str, app: &str) -> Result<String, String> {
    restore_with(&SystemRunner::new(), backup, app)
}

fn restore_with(r: &dyn Runner, backup: &str, app: &str) -> Result<String, String> {
    prepare(app)?;
    let (backup, app) = (Path::new(backup), Path::new(app));
    if !backup.exists() {
        return Err(format!("no backup at {}", backup.display()));
    }
    // A damaged app may have no readable id: that is what a rollback is for.
    let id = |p: &Path| plist(p, "CFBundleIdentifier");
    if id(app).is_some_and(|i| id(backup) != Some(i)) {
        return Err(format!("{} is a backup of another app", backup.display()));
    }
    let staged = Staged::copy(backup, app)?;
    if staged.root {
        // Any process of the user can write to the backup folder: don't let root install just anything.
        verify(r, &staged.new, &team_id(r, app).ok_or("installed app is not signed by a developer")?)?;
    }
    staged.swap()?;
    let v = versions(app).0;
    println!("Restored {} {v}", app.display());
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::RunResult;
    use std::sync::Mutex;

    /// Empty folder removed at the end of the test.
    struct Tmp(PathBuf);
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = remove(&self.0, false);
        }
    }
    fn tmp() -> Tmp {
        let d = std::env::temp_dir().join(format!("upkeep-apptest-{}-{}", std::process::id(), crate::history::new_id()));
        std::fs::create_dir_all(&d).unwrap();
        Tmp(d)
    }

    fn bundle(app: &Path, id: &str, short: &str, build: &str) {
        std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
        let xml = [("CFBundleIdentifier", id), ("CFBundleShortVersionString", short), ("CFBundleVersion", build), ("CFBundleExecutable", "run")].map(|(k, v)| format!("<key>{k}</key><string>{v}</string>")).join("");
        std::fs::write(app.join("Contents/Info.plist"), format!("<?xml version=\"1.0\"?><plist version=\"1.0\"><dict>{xml}</dict></plist>")).unwrap();
        std::fs::write(app.join("Contents/MacOS/run"), "#!/bin/sh\nread x\n").unwrap();
        run(&["chmod", "+x", &app.join("Contents/MacOS/run").to_string_lossy()]).unwrap();
    }

    /// Plays codesign and spctl: the installed app is signed by TEAM1.
    #[derive(Default)]
    struct Signer {
        new_team: &'static str,
        /// Fails with this message the command that starts like this.
        fail: Option<(&'static str, &'static str)>,
        calls: Mutex<Vec<String>>,
    }
    impl Runner for Signer {
        fn run(&self, argv: &[&str], _: &RunOpts) -> RunResult {
            let cmd = argv.join(" ");
            self.calls.lock().unwrap().push(cmd.clone());
            if let Some((_, e)) = self.fail.filter(|(c, _)| cmd.starts_with(c)) {
                return RunResult::fail(1, e);
            }
            let team = if cmd.contains(".app.upkeep-new/") { self.new_team } else { "TEAM1" };
            RunResult { err: format!("Identifier=x\nTeamIdentifier={team}\n"), ..Default::default() }
        }
        fn which(&self, _: &str) -> Option<String> {
            None
        }
    }

    type Requests = std::sync::Arc<Mutex<Vec<String>>>;

    /// Serves `body` with an ETag; the first `drops` answers stop halfway.
    fn serve(body: Vec<u8>, etag: &'static str, mut drops: usize) -> (String, Requests) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let (url, seen) = (format!("http://{}/new.zip", l.local_addr().unwrap()), Requests::default());
        let log = seen.clone();
        std::thread::spawn(move || {
            for mut c in l.incoming().flatten() {
                let (mut req, mut b) = (vec![], [0u8; 1]);
                while !req.ends_with(b"\r\n\r\n") && c.read(&mut b).unwrap_or(0) > 0 {
                    req.push(b[0]);
                }
                let req = String::from_utf8_lossy(&req).into_owned();
                let header = |k: &str| req.lines().find_map(|l| l.strip_prefix(k)).map(str::to_string);
                let from = header("Range: bytes=").filter(|_| header("If-Range: ").as_deref() == Some(etag)).map_or(0, |r| r.trim_end_matches('-').parse().unwrap());
                log.lock().unwrap().push(req.clone());
                let rest = &body[from..];
                let status = if from > 0 { format!("206 Partial Content\r\nContent-Range: bytes {from}-{}/{}", body.len() - 1, body.len()) } else { "200 OK".into() };
                let _ = write!(c, "HTTP/1.1 {status}\r\nETag: {etag}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", rest.len());
                let n = if drops > 0 { rest.len() / 2 } else { rest.len() };
                drops = drops.saturating_sub(1);
                let _ = c.write_all(&rest[..n]);
            }
        });
        (url, seen)
    }

    /// An installed Foo 1.0 and a server with a zip of Foo at `version`.
    fn setup(id: &str, version: &str) -> (Tmp, PathBuf, String) {
        let t = tmp();
        let app = t.0.join("Apps/Foo.app");
        bundle(&app, id, "1.0", "1");
        let new = t.0.join("new/Foo.app");
        bundle(&new, id, version, "2");
        let zip = t.0.join("new.zip");
        run(&["ditto", "-c", "-k", "--keepParent", &new.to_string_lossy(), &zip.to_string_lossy()]).unwrap();
        let (url, _) = serve(std::fs::read(&zip).unwrap(), "\"a\"", 0);
        (t, app, url)
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        v.sort();
        v
    }

    fn untouched(app: &Path) -> bool {
        versions(app).0 == "1.0" && names(app.parent().unwrap()) == ["Foo.app"]
    }

    #[test]
    fn refuses_plain_http_and_unsigned_apps() {
        assert!(install("/nonexistent.app", "http://x/y.zip", true).unwrap_err().contains("HTTPS"));
        assert!(!install("/nonexistent.app", "cask:foo", true).unwrap_err().contains("HTTPS"));
        assert!(install("/nonexistent.app", "https://x/y.zip", true).is_err());
    }

    #[test]
    fn installs_checks_the_staged_copy_and_restores() {
        let (_t, app, url) = setup("test.install", "2.0");
        let s = Signer { new_team: "TEAM1", ..Default::default() };
        let path = app.to_string_lossy();
        assert_eq!(install_with(&s, &path, &url, false).unwrap(), "2.0");
        assert_eq!(versions(&app).0, "2.0");
        assert_eq!(names(app.parent().unwrap()), ["Foo.app"], "nothing left behind");
        let calls = s.calls.lock().unwrap().clone();
        let at = |c: &str| calls.iter().position(|x| x.starts_with(c) && x.ends_with("Foo.app.upkeep-new/Foo.app")).unwrap();
        assert!(at("spctl --assess --type execute") < at("codesign --verify --deep --strict -R =anchor apple generic and "));
        assert!(calls[at("codesign --verify")].contains(r#"certificate leaf[subject.OU] = "TEAM1" and notarized"#));

        let backup = backup_path(&path, "1.0");
        assert_eq!(versions(&backup).0, "1.0");
        assert_eq!(restore_with(&s, &backup.to_string_lossy(), &path).unwrap(), "1.0");
        assert!(untouched(&app) && backup.exists());
    }

    #[test]
    fn installs_from_a_disk_image_left_mounted_by_an_interrupted_run() {
        let (t, app, _) = setup("test.image", "2.0");
        let dmg = t.0.join("new.dmg");
        run(&["hdiutil", "create", "-quiet", "-srcfolder", &t.0.join("new").to_string_lossy(), &dmg.to_string_lossy()]).unwrap();
        let mut w = Work::open(&app).unwrap();
        w.keep = true;
        let mnt = w.dir.join("mnt");
        let work = w.dir.clone();
        drop(w);
        run(&["hdiutil", "attach", "-nobrowse", "-readonly", "-mountpoint", &mnt.to_string_lossy(), &dmg.to_string_lossy()]).unwrap();
        let (url, _) = serve(std::fs::read(&dmg).unwrap(), "\"a\"", 0);
        let s = Signer { new_team: "TEAM1", ..Default::default() };
        assert_eq!(install_with(&s, &app.to_string_lossy(), &url, false).unwrap(), "2.0");
        assert!(!work.exists() && names(app.parent().unwrap()) == ["Foo.app"]);
    }

    #[test]
    fn a_failed_check_leaves_the_old_app_untouched() {
        let cases = [
            ("TEAM2", None, "2.0", "Team ID mismatch"),
            ("not set", None, "2.0", "not signed"),
            ("TEAM1", Some(("codesign --verify", "invalid signature")), "2.0", "invalid signature"),
            ("TEAM1", Some(("spctl", "rejected")), "2.0", "Gatekeeper rejected"),
            ("TEAM1", None, "0.9", "not newer"),
        ];
        for (new_team, fail, version, error) in cases {
            let (_t, app, url) = setup("test.refused", version);
            let s = Signer { new_team, fail, ..Default::default() };
            let e = install_with(&s, &app.to_string_lossy(), &url, false).unwrap_err();
            assert!(e.contains(error), "{e}");
            assert!(untouched(&app));
            assert!(!Work::open(&app).unwrap().dir.join("download").exists(), "a refused download is not reused");
        }
    }

    #[test]
    fn does_not_replace_an_app_opened_during_the_update() {
        let t = tmp();
        let app = t.0.join("Note++ (2).app");
        bundle(&app, "test.open", "1.0", "1");
        closed(&app).unwrap();
        let mut child = Command::new(app.join("Contents/MacOS/run")).stdin(Stdio::piped()).spawn().unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let new = t.0.join("new.app");
        bundle(&new, "test.open", "2.0", "2");
        let e = Staged::copy(&new, &app).unwrap().swap().unwrap_err();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(e.contains("is open"), "{e}");
        assert_eq!((versions(&app).0.as_str(), names(&t.0)), ("1.0", vec!["Note++ (2).app".to_string(), "new.app".to_string()]));
    }

    #[test]
    fn a_failed_swap_or_backup_keeps_the_old_app() {
        let (t, app, _) = setup("test.swap", "2.0");
        // The staged copy vanishes after its checks: the second rename fails.
        let staged = Staged::copy(&t.0.join("new/Foo.app"), &app).unwrap();
        remove(&staged.new, false).unwrap();
        assert!(staged.swap().unwrap_err().contains("could not replace"));
        assert!(untouched(&app));
        std::fs::write(t.0.join("file"), "").unwrap();
        assert!(save_backup(&app, &t.0.join("file/Foo-1.0.app"), "test.swap").is_err());
        assert!(untouched(&app));
    }

    #[test]
    fn recovers_interrupted_updates() {
        let t = tmp();
        let dirs = [t.0.to_string_lossy().into_owned()];
        // Stopped between the two renames, in a vendor folder.
        let app = t.0.join("Vendor 1.2/Foo.app");
        let (new, old) = leftovers(&app);
        bundle(&old, "test.foo", "1.0", "1");
        bundle(&new.join("Foo.app"), "test.foo", "2.0", "2");
        assert!(recover(&dirs, false)[0].contains("put back"));
        assert!(untouched(&app));
        // Stopped after the swap.
        bundle(&old, "test.foo", "0.9", "1");
        run(&["codesign", "-s", "-", &app.to_string_lossy()]).unwrap();
        assert!(recover(&dirs, false).is_empty() && untouched(&app));
        // A damaged app: the other copy may be the only good one.
        bundle(&old, "test.foo", "0.9", "1");
        std::fs::write(app.join("Contents/Info.plist"), "").unwrap();
        assert!(recover(&dirs, false)[0].contains("damaged") && old.exists());
        assert!(prepare(&app.to_string_lossy()).unwrap_err().contains("interrupted"));
        // Only an unchecked copy is left: keep it, don't install it.
        remove(&app, false).unwrap();
        remove(&old, false).unwrap();
        bundle(&new.join("Foo.app"), "test.foo", "2.0", "2");
        assert!(recover(&dirs, false)[0].contains("missing") && new.exists() && !app.exists());
    }

    #[test]
    fn download_continues_after_a_drop_and_restarts_when_the_file_changed() {
        let t = tmp();
        let f = t.0.join("download");
        let body: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let (url, seen) = serve(body.clone(), "\"a\"", 1);
        download(&url, &f).unwrap();
        assert!(std::fs::read(&f).unwrap() == body);
        let reqs = seen.lock().unwrap().clone();
        assert!(reqs.len() == 2 && reqs[1].contains("Range: bytes=100000-") && reqs[1].contains("If-Range: \"a\""), "{reqs:?}");

        // Left by an earlier run, but the server has another file now.
        std::fs::write(&f, &body[..5000]).unwrap();
        std::fs::write(f.with_extension("tag"), "\"old\"").unwrap();
        std::fs::remove_file(f.with_extension("headers")).unwrap();
        download(&url, &f).unwrap();
        assert!(std::fs::read(&f).unwrap() == body);
    }

    #[test]
    fn reads_the_last_real_answer() {
        let a = |h| { let (tag, size) = answer(h); (tag.unwrap_or_default(), size) };
        assert_eq!(a("HTTP/2 302\r\netag: \"r\"\r\ncontent-length: 5\r\n\r\nHTTP/2 200\r\nETag: \"f\"\r\nlast-modified: D\r\n"), ("\"f\"".into(), None));
        assert_eq!(a("HTTP/1.1 206 Partial\r\nContent-Length: 100\r\nContent-Range: bytes 100-199/200\r\nETag: W/\"weak\"\r\nLast-Modified: Tue, 1 Dec\r\n"), ("Tue, 1 Dec".into(), Some(200)));
        assert_eq!(a("HTTP/1.1 200 OK\r\nContent-Length: 200\r\n"), (String::new(), Some(200)));
        assert_eq!(a("HTTP/1.1 206 Partial\r\nContent-Range: bytes 1-2/*\r\n").1, None);
        assert_eq!(a("HTTP/1.1 503 Busy\r\nContent-Length: 9\r\nETag: \"error page\"\r\n"), (String::new(), None));
    }

    #[test]
    fn reports_known_bytes_while_a_download_runs() {
        let t = tmp();
        let (sha, lines) = ("a".repeat(64), Mutex::new(vec![]));
        let cached = t.0.join(format!("{sha}--Foo.dmg"));
        let part = t.0.join(format!("{sha}.incomplete"));
        std::fs::write(t.0.join(format!("{}.incomplete", "b".repeat(64))), "another download").unwrap();
        let mut c = Command::new("sh").args(["-c", r#"sleep 0.5; printf 12345 > "$1"; sleep 1.5; printf 678 >> "$1""#, "sh"]).arg(&part).spawn().unwrap();
        follow(&mut c, || Some((incomplete(&cached)?, None)), |l| lines.lock().unwrap().push(l.to_string()));
        assert_eq!(*lines.lock().unwrap(), ["bytes 5", "bytes 8"]);
        assert!(incomplete(&t.0.join("Foo.dmg")).is_none() && incomplete(Path::new("/nonexistent/x")).is_none());
        let mut c = Command::new("true").spawn().unwrap();
        follow(&mut c, || Some((3, Some(10))), |l| assert_eq!(l, "bytes 3 10"));
    }

    #[test]
    fn newer_versions() {
        let n = |a: (&str, &str), b: (&str, &str)| newer(&(a.0.into(), a.1.into()), &(b.0.into(), b.1.into()));
        assert!(n(("1.0", "101"), ("1.0", "100")) && !n(("1.0", "100"), ("1.0", "100")) && !n(("1.0", "99"), ("1.0", "100")));
        // Another build scheme: the visible version decides, both ways.
        assert!(n(("2.0", "5"), ("1.9", "1234")) && !n(("1.9", "1234"), ("2.0", "5")));
        // Not plain numbers: the build decides.
        assert!(n(("1.0", "105"), ("1.0-beta2", "100")) && !n(("1.0-beta2", "100"), ("1.0", "105")));
        assert!(n(("1.1", ""), ("1.0", "7")) && !n(("1.0", ""), ("1.0", "7")));
    }

    #[test]
    fn refuses_a_copy_that_does_not_fit() {
        let t = tmp();
        std::fs::write(t.0.join("x"), "data").unwrap();
        assert!(room_for(&t.0, Path::new("/dev")).unwrap_err().contains("not enough disk space"));
        room_for(&t.0, &t.0).unwrap();
    }

    #[test]
    fn backup_names_and_pruning() {
        assert!(backup_path("/Applications/TablePlus.app", "6.1").ends_with("backups/TablePlus-6.1.app"));
        let b = |name: &str, v: &str| backup_path(&format!("{name}.app"), v);
        let all = [("Pru", "1.0-rc1", "test.pru"), ("Pru", "1.0", "test.pru"), ("Pru", "2.0", "test.pru"), ("Pru-Bar", "1.0", "test.bar"), ("Pru-Beta", "1.0", "test.pru")];
        for (name, v, id) in all {
            bundle(&b(name, v), id, v, "1");
        }
        std::fs::create_dir_all(b("Pru", "unknown")).unwrap();
        prune_backups(Path::new("/Applications/Pru.app"), &b("Pru", "2.0"), "test.pru");
        let left = all.map(|(name, v, _)| b(name, v).exists());
        assert_eq!((left, b("Pru", "unknown").exists()), ([false, false, true, true, true], true));

        // Same name, other app: moved aside, never deleted.
        let t = tmp();
        let app = t.0.join("Pru.app");
        bundle(&app, "test.other", "2.0", "1");
        save_backup(&app, &b("Pru", "2.0"), "test.other").unwrap();
        assert_eq!(plist(&b("Pru", "2.0"), "CFBundleIdentifier").as_deref(), Some("test.other"));
        assert_eq!(names(&config::root().join("backups")).iter().filter(|n| n.starts_with("Pru-2.0.app")).count(), 2);
    }

    /// The root script, run as this user on a hostile copy.
    #[test]
    fn root_copy_loses_setuid_and_shared_write_bits() {
        let t = tmp();
        let (src, dir) = (t.0.join("Foo.app"), t.0.join("staged"));
        bundle(&src, "test.root", "1.0", "1");
        run(&["chmod", "-R", "6777", &src.to_string_lossy()]).unwrap();
        let me = format!("{}:{}", unsafe { libc::getuid() }, unsafe { libc::getgid() });
        let to = dir.join("Foo.app");
        run(&["/bin/sh", "-c", STAGE_AS_ROOT, "sh", &src.to_string_lossy(), &dir.to_string_lossy(), &to.to_string_lossy(), &me]).unwrap();
        for p in [&to, &to.join("Contents/MacOS/run")] {
            assert_eq!(p.metadata().unwrap().mode() & 0o7777, 0o755);
        }
    }
}

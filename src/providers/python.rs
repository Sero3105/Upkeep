use super::macos::last_line;
use super::{Provider, argv, by_hand};
use crate::model::*;
use crate::shell::Ctx;
use serde_json::Value;

/// Packages of the `python3` on PATH. Virtualenvs/conda envs are never touched, and
/// externally-managed interpreters (PEP 668, e.g. Homebrew's) are reported as manual.
pub struct Pip;

const MANAGED_CHECK: &str = "import sysconfig,os;print(os.path.exists(os.path.join(sysconfig.get_paths()['stdlib'],'EXTERNALLY-MANAGED')))";

impl Provider for Pip {
    fn id(&self) -> &'static str {
        "pip"
    }
    fn name(&self) -> &'static str {
        "pip (python3)"
    }
    fn category(&self) -> Category {
        Category::Packages
    }
    fn after(&self) -> &'static [&'static str] {
        &["homebrew"]
    }
    fn available(&self, ctx: &Ctx) -> bool {
        ctx.has("python3")
    }

    fn scan(&self, ctx: &Ctx) -> Result<ScanResult, String> {
        let mut res = ScanResult::default();
        if let Some(env) = ["VIRTUAL_ENV", "CONDA_PREFIX"].iter().find_map(|k| ctx.env.get(*k)) {
            res.warnings.push(format!("pip skipped: running inside an environment ({env}); Upkeep never modifies virtual environments"));
            return Ok(res);
        }
        let r = ctx.run(&["python3", "-m", "pip", "list", "--outdated", "--format=json", "--disable-pip-version-check"], 180);
        if !r.ok() {
            return Err(format!("pip list failed: {}", r.err.lines().last().unwrap_or("")));
        }
        // pip exits 0 with `[]` when the index does not answer.
        if ["Retry(total=0", "Could not fetch URL"].iter().any(|k| r.err.contains(k)) {
            res.warnings.push("the package index did not answer: some updates may be missing".into());
        }
        let managed = ctx.out(&["python3", "-c", MANAGED_CHECK], 20).is_some_and(|o| o.trim() == "True");
        let v: Value = serde_json::from_str(&r.out).map_err(|e| format!("pip: bad JSON: {e}"))?;
        res.updates = parse(&v, managed);
        let purelib = ctx.out(&["python3", "-c", "import sysconfig;print(sysconfig.get_paths()['purelib'])"], 20).unwrap_or_default();
        if !managed && !purelib.trim().is_empty() && !super::writable(&purelib) {
            // pip then installs into your own folder: right for what is there already, a second copy of the rest.
            let own = ctx.out(&["python3", "-m", "pip", "list", "--user", "--format=json", "--disable-pip-version-check"], 60).and_then(|o| serde_json::from_str::<Value>(&o).ok()).unwrap_or(Value::Null);
            let own: Vec<&str> = own.as_array().into_iter().flatten().filter_map(|p| p["name"].as_str()).collect();
            for u in res.updates.iter_mut().filter(|u| !own.contains(&u.name.as_str())) {
                by_hand(u, "This Python's package folder belongs to the administrator. Use a Python of your own, for example `brew install python`.");
            }
        }
        Ok(res)
    }

    fn installed_version(&self, ctx: &Ctx, name: &str) -> Option<String> {
        let out = ctx.out(&["python3", "-m", "pip", "show", name], 30)?;
        out.lines().find_map(|l| l.strip_prefix("Version:")).map(|v| v.trim().to_string())
    }
}

pub fn parse(v: &Value, externally_managed: bool) -> Vec<Update> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let name = p["name"].as_str()?;
            let (cur, new) = (p["version"].as_str()?, p["latest_version"].as_str()?);
            let pin = |ver: &str| argv(&["python3", "-m", "pip", "install", &format!("{name}=={ver}")]);
            Some(if externally_managed && name == "pip" {
                Update {
                    name: name.into(),
                    provider: "pip".into(),
                    category: Category::Packages,
                    current: cur.into(),
                    latest: new.into(),
                    source: "pip (externally managed Python)".into(),
                    support: Support::Manual,
                    hint: Some("pip ships with Homebrew's Python: it updates with `brew upgrade python@3.x`.".into()),
                    is_self_update: true,
                    ..Default::default()
                }
            } else if externally_managed {
                // Packages you installed into Homebrew's Python yourself (with --break-system-packages).
                let pin = |ver: &str| argv(&["python3", "-m", "pip", "install", "--break-system-packages", &format!("{name}=={ver}")]);
                Update {
                    name: name.into(),
                    provider: "pip".into(),
                    category: Category::Packages,
                    current: cur.into(),
                    latest: new.into(),
                    source: "pip (Homebrew Python)".into(),
                    support: Support::Supported,
                    command: pin(new),
                    rollback: pin(cur),
                    notes: vec!["externally managed Python (PEP 668)".into()],
                    ..Default::default()
                }
            } else {
                Update {
                    name: name.into(),
                    provider: "pip".into(),
                    category: Category::Packages,
                    current: cur.into(),
                    latest: new.into(),
                    source: "pip".into(),
                    support: Support::Supported,
                    command: pin(new),
                    rollback: pin(cur),
                    is_self_update: name == "pip",
                    ..Default::default()
                }
            })
        })
        .collect()
}

/// Tools installed with `uv tool install`.
pub struct Uv;

impl Provider for Uv {
    fn id(&self) -> &'static str {
        "uv"
    }
    fn name(&self) -> &'static str {
        "uv tools"
    }
    fn category(&self) -> Category {
        Category::Packages
    }
    fn after(&self) -> &'static [&'static str] {
        &["homebrew"]
    }
    fn available(&self, ctx: &Ctx) -> bool {
        ctx.has("uv")
    }

    fn scan(&self, ctx: &Ctx) -> Result<ScanResult, String> {
        let mut res = ScanResult::default();
        let list = ctx.out(&["uv", "tool", "list"], 60).unwrap_or_default();
        for l in list.lines().filter(|l| !l.starts_with('-') && !l.trim().is_empty() && !l.starts_with("No tools")) {
            let mut it = l.split_whitespace();
            if let (Some(n), Some(v)) = (it.next(), it.next()) {
                res.installed.push(Installed {
                    name: n.into(),
                    version: v.trim_start_matches('v').into(),
                    category: Category::Packages,
                    provider: "uv".into(),
                    source: "uv tool".into(),
                    ..Default::default()
                });
            }
        }
        let r = ctx.run(&["uv", "tool", "list", "--outdated"], 120);
        if !r.ok() {
            res.warnings.push(format!("uv tool list --outdated failed (uv too old?): {}", r.err.lines().next().unwrap_or("")));
        }
        res.updates = parse_uv(&r.out);
        Ok(res)
    }

    fn installed_version(&self, ctx: &Ctx, name: &str) -> Option<String> {
        let list = ctx.out(&["uv", "tool", "list"], 60)?;
        list.lines().find_map(|l| {
            let mut it = l.split_whitespace();
            (it.next() == Some(name)).then(|| it.next().map(|v| v.trim_start_matches('v').to_string())).flatten()
        })
    }
}

/// "ruff v0.6.0 [latest: 0.7.0]"
pub fn parse_uv(text: &str) -> Vec<Update> {
    text.lines()
        .filter_map(|l| {
            let (head, tail) = l.split_once("[latest:")?;
            let mut it = head.split_whitespace();
            let (name, cur) = (it.next()?, it.next()?.trim_start_matches('v'));
            let latest = tail.trim().trim_end_matches(']').trim().trim_start_matches('v');
            Some(Update {
                name: name.into(),
                provider: "uv".into(),
                category: Category::Packages,
                current: cur.into(),
                latest: latest.into(),
                source: "uv tool".into(),
                support: Support::Supported,
                command: argv(&["uv", "tool", "upgrade", name]),
                rollback: argv(&["uv", "tool", "install", "--force", &format!("{name}=={cur}")]),
                ..Default::default()
            })
        })
        .collect()
}

/// Applications installed with `pipx`, each in its own environment.
pub struct Pipx;

impl Provider for Pipx {
    fn id(&self) -> &'static str {
        "pipx"
    }
    fn name(&self) -> &'static str {
        "pipx"
    }
    fn category(&self) -> Category {
        Category::Packages
    }
    fn after(&self) -> &'static [&'static str] {
        &["homebrew"]
    }
    fn available(&self, ctx: &Ctx) -> bool {
        ctx.has("pipx")
    }

    fn scan(&self, ctx: &Ctx) -> Result<ScanResult, String> {
        let mut res = ScanResult::default();
        for (name, version) in pipx_list(ctx).ok_or("pipx list failed")? {
            res.installed.push(Installed { name, version, category: Category::Packages, provider: "pipx".into(), source: "pipx".into(), ..Default::default() });
        }
        if res.installed.is_empty() {
            return Ok(res);
        }
        let r = ctx.run(&["pipx", "list", "--outdated", "--json"], 180);
        let v: Value = serde_json::from_str(&r.out).unwrap_or(Value::Null);
        // An old pipx rejects `--outdated`.
        let Some(packages) = v["data"]["packages"].as_array() else {
            res.warnings.push(format!("pipx list --outdated failed (pipx too old?): {}", last_line(&r.err)));
            return Ok(res);
        };
        for e in v["errors"].as_array().into_iter().flatten() {
            let env = e["environment"].as_str().unwrap_or("pipx");
            res.warnings.push(format!("{env} could not be checked: {}", e["message"].as_str().unwrap_or("").lines().find_map(|l| l.strip_prefix("stderr: ")).unwrap_or("unknown error")));
        }
        res.updates = packages.iter().filter_map(parse_pipx).collect();
        Ok(res)
    }

    fn installed_version(&self, ctx: &Ctx, name: &str) -> Option<String> {
        pipx_list(ctx)?.into_iter().find(|(n, _)| n == name).map(|(_, v)| v)
    }
}

/// `pipx list --short`: "markitdown 0.1.5" per line.
fn pipx_list(ctx: &Ctx) -> Option<Vec<(String, String)>> {
    let out = ctx.out(&["pipx", "list", "--short"], 60)?;
    Some(out.lines().filter_map(|l| l.trim().split_once(' ')).map(|(n, v)| (n.to_string(), v.to_string())).collect())
}

fn parse_pipx(p: &Value) -> Option<Update> {
    let name = p["environment"].as_str()?;
    let pinned = p["pinned"] == true;
    Some(Update {
        name: name.into(),
        provider: "pipx".into(),
        category: Category::Packages,
        current: p["version"].as_str()?.into(),
        latest: p["latest_version"].as_str()?.into(),
        source: "pipx".into(),
        support: if pinned { Support::Manual } else { Support::Supported },
        command: if pinned { None } else { argv(&["pipx", "upgrade", name]) },
        hint: Some(if pinned {
            format!("Pinned on purpose. To update: `pipx unpin {name} && pipx upgrade {name}`.")
        } else {
            "No automatic undo: reinstalling an old version makes pipx stay on it.".into()
        }),
        notes: if pinned { vec!["pinned".into()] } else { vec![] },
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::mock::{MockRunner, ctx};

    #[test]
    fn pip_respects_pep668_and_virtualenvs() {
        let v: Value = serde_json::from_str(r#"[{"name": "pip", "version": "26.2.1", "latest_version": "26.3"}, {"name": "rich", "version": "13.0", "latest_version": "14.0"}]"#).unwrap();
        let managed = parse(&v, true);
        assert!(managed[0].support == Support::Manual && managed[0].command.is_none(), "pip itself stays with brew");
        assert!(managed[1].command.as_ref().unwrap().contains(&"--break-system-packages".to_string()));
        let free = parse(&v, false);
        assert_eq!(free[1].command.as_ref().unwrap().join(" "), "python3 -m pip install rich==14.0");
        assert!(free[0].is_self_update);

        let mut c = ctx(MockRunner::new(&["python3"]));
        c.env.insert("VIRTUAL_ENV".into(), "/proj/.venv".into());
        let r = Pip.scan(&c).unwrap();
        assert!(r.updates.is_empty() && r.warnings[0].contains("never modifies"));
    }

    #[test]
    fn a_folder_of_the_administrator_is_by_hand_but_your_own_packages_are_not() {
        let list = r#"[{"name": "mine", "version": "1.0", "latest_version": "1.1"}, {"name": "theirs", "version": "1.0", "latest_version": "1.1"}]"#;
        let c = ctx(MockRunner::new(&["python3"])
            .on("python3 -m pip list --outdated --format=json --disable-pip-version-check", 0, list)
            .on(&format!("python3 -c {MANAGED_CHECK}"), 0, "False\n")
            .on("python3 -c import sysconfig;print(sysconfig.get_paths()['purelib'])", 0, "/nonexistent\n")
            .on("python3 -m pip list --user --format=json --disable-pip-version-check", 0, r#"[{"name": "mine", "version": "1.0"}]"#));
        let u = Pip.scan(&c).unwrap().updates;
        assert!(u[0].support == Support::Supported && !u[0].requires_admin && u[0].command.is_some());
        assert!(u[1].support == Support::Manual && u[1].command.is_none() && u[1].hint.is_some());
    }

    #[test]
    fn pip_offline_is_not_up_to_date() {
        struct Offline;
        impl crate::shell::Runner for Offline {
            fn run(&self, _: &[&str], _: &crate::shell::RunOpts) -> crate::shell::RunResult {
                crate::shell::RunResult { out: "[]\n".into(), err: "WARNING: Retrying (Retry(total=0, connect=None)) after connection broken by 'X': /simple/pip/\n".into(), ..Default::default() }
            }
            fn which(&self, _: &str) -> Option<String> {
                None
            }
        }
        let mut c = ctx(MockRunner::new(&[]));
        c.runner = std::sync::Arc::new(Offline);
        assert_eq!(Pip.scan(&c).unwrap().warnings.len(), 1);
    }

    #[test]
    fn pipx_updates_failures_and_old_versions() {
        let scan = |short: &str, status, out: &str| Pipx.scan(&ctx(MockRunner::new(&["pipx"]).on("pipx list --short", 0, short).on("pipx list --outdated --json", status, out))).unwrap();
        let ok = r#"{"data": {"packages": [
            {"environment": "markitdown", "injected": false, "latest_version": "0.1.10", "package": "markitdown", "pinned": false, "version": "0.1.5"},
            {"environment": "black", "injected": false, "latest_version": "26.1", "package": "black", "pinned": true, "version": "25.1"}],
            "packages_checked": 2, "skipped": []}, "errors": []}"#;
        let r = scan("markitdown 0.1.5\nblack 25.1\n", 0, ok);
        assert_eq!((r.installed.len(), r.updates.len(), r.warnings.len()), (2, 2, 0));
        assert_eq!(r.updates[0].command.as_ref().unwrap().join(" "), "pipx upgrade markitdown");
        assert!(r.updates[1].support == Support::Manual && r.updates[1].command.is_none());

        let r = scan("", 1, "");
        assert!(r.updates.is_empty() && r.warnings.is_empty(), "no packages: nothing to ask");
        let r = scan("markitdown 0.1.5\n", 2, "");
        assert!(r.installed.len() == 1 && r.warnings[0].contains("too old"), "no --outdated option");
        let offline = r#"{"data": {"packages": []}, "errors": [{"code": "x", "environment": "markitdown", "message": "Package backend exited with code 2.\nstderr: error: Request failed after 3 retries\n"}]}"#;
        assert_eq!(scan("markitdown 0.1.5\n", 1, offline).warnings, ["markitdown could not be checked: error: Request failed after 3 retries"]);
    }

    #[test]
    fn parses_uv_outdated() {
        let u = parse_uv("ruff v0.6.0 [latest: 0.7.0]\n- ruff\nblack v24.1.0 [latest: 24.2.0]\n");
        assert_eq!(u.len(), 2);
        assert_eq!((u[0].current.as_str(), u[0].latest.as_str()), ("0.6.0", "0.7.0"));
        assert_eq!(u[0].rollback.as_ref().unwrap().join(" "), "uv tool install --force ruff==0.6.0");
    }
}

<div align="center">

<img src="assets/logo.png" alt="Upkeep logo" width="128" height="128">

# Upkeep

**Keep your whole Mac up to date from one terminal app — safely.**

Updates for Homebrew, the App Store, macOS, self-updating apps, language package managers
and runtimes, with a dependency-aware plan, risk analysis, history and rollback.

![macOS](https://img.shields.io/badge/macOS-13%2B-000?logo=apple&logoColor=white)
![Apple Silicon](https://img.shields.io/badge/Apple%20Silicon-native-2f81f7)
![Rust](https://img.shields.io/badge/Rust-2024-dea584?logo=rust&logoColor=white)
![Binary](https://img.shields.io/badge/binary-1.3%20MB-8957e5)
![License](https://img.shields.io/badge/license-MIT-3fb950)

[Features](#features) · [Install](#install) · [Usage](#usage) · [How it works](#how-it-works) · [Safety](#safety)

<img src="assets/screens/updates.png" alt="Upkeep" width="900">

</div>

## Why

A developer Mac collects software from a dozen places: Homebrew formulae and casks, the
App Store, macOS updates, apps that update themselves, `npm -g`, `pip`, `uv`, `cargo`,
`rustup`, several Java and Python versions… Each has its own command, and none of them
tells you whether upgrading one will break another.

Upkeep finds everything in one scan, tells you what is outdated and how risky each
update is, builds an ordered plan, and runs it only after you confirm. It never deletes
anything and never uses `sudo` behind your back.

## Features

<table>
<tr>
<td width="50%" valign="top">

**One list**<br>
Every update from every source, grouped by how much attention it deserves: *routine* ones are
already marked, *read first* says why, *may break your projects* is only marked by hand.

</td>
<td width="50%" valign="top">

**Review**<br>
Press `enter` to see what will happen: what can be undone, what asks for your password, what was
added because Homebrew updates it together with another one. Nothing has changed until you press `i`.

</td>
</tr>
<tr>
<td><img src="assets/screens/updates.png" alt="Updates"></td>
<td><img src="assets/screens/review.png" alt="Review screen"></td>
</tr>
<tr>
<td width="50%" valign="top">

**Install**<br>
One line per update, with the output of the chosen one below. Skip one, or stop. Each result is
verified by re-reading the installed version: an exit code alone is never reported as success.

</td>
<td width="50%" valign="top">

**Health**<br>
Problems with this Mac's software, each with what was found, how to fix it and what happens
otherwise. Fixes are suggested, never applied for you.

</td>
</tr>
<tr>
<td><img src="assets/screens/exec.png" alt="Install screen"></td>
<td><img src="assets/screens/health.png" alt="Health screen"></td>
</tr>
</table>

Also: persistent **update history** with search and filters, **undo** where the
package manager supports it, updates to **ignore**, **sources** to turn on or off,
and every command available as plain CLI with `--json` output.

### What it covers

| Source | How it is checked | Upkeep can update | Rollback |
| --- | --- | :---: | :---: |
| Homebrew formulae & casks | `brew info` / `brew outdated` (JSON), dependency graph | ✅ | — |
| Mac App Store | [`mas`](https://github.com/mas-cli/mas) | ✅ | — |
| macOS, security updates, Xcode CLT | `softwareupdate --list` | ✅ sudo¹ | — |
| **Any app in /Applications**, even installed by hand | the vendor's Sparkle feed, else the Homebrew cask catalog | ✅ verified² | ✅ |
| Microsoft Office, Edge, Teams | Microsoft AutoUpdate (`msupdate`), only when you ask⁴ | ✅ | — |
| npm · pnpm (global) | `outdated --json` | ✅ | ✅ |
| pip | `pip list --outdated` (Homebrew Python included, rated MED) | ✅ | ✅ |
| uv tools | `uv tool list --outdated` | ✅ | ✅ |
| pipx applications | `pipx list --outdated` | ✅ | — |
| cargo-installed crates | crates.io index | ✅ | ✅ |
| RubyGems · Composer (global) | `gem outdated` · `composer global outdated` | ✅ | ✅ |
| Rust toolchains | `rustup check` | ✅ | — |
| Runtimes: Java, Python, Node, Go, Ruby, PHP, .NET… | Homebrew Cellar, `java_home`, pyenv, nvm, fnm, Volta, rbenv, SDKMAN, uv | inventory³ | — |
| CLI tools: git, gh, claude, docker, code, cmake, terraform… | `--version` + which installer owns the binary | via their owner | — |
| Docker | Desktop version, engine, images | inventory | — |

<sub>¹ you type your password at the normal `sudo` prompt; Upkeep never restarts the Mac, it tells you when to.
² `.pkg` installers go through Homebrew instead, with your password and without undo. Everything else is installed only if the download has the same bundle id, a valid signature **from the same developer (Team ID)** as the installed app, and passes Gatekeeper/notarization. The previous version is kept for rollback.
³ every installed version is listed separately (Java 17, 21 and 25 are three entries); none is ever removed.
⁴ press `m` in the app, or add `--microsoft`: with automatic updates on, just looking can make Microsoft AutoUpdate install them.</sub>

## Install

Requirements: macOS 13+ and a Rust toolchain. Built and tested on Apple Silicon.

```sh
brew install rustup && rustup default stable     # skip if you already have Rust
git clone https://github.com/Sero3105/upkeep.git
cd upkeep
./install.sh                                     # builds and installs to ~/.local/bin/upkeep
upkeep doctor                                    # checks the installation
```

`PREFIX=/usr/local/bin ./install.sh` installs elsewhere. `./install.sh --uninstall` removes it and keeps your data.

**Upkeep updates itself.** On launch it checks whether its source directory changed or the
git upstream has new commits (fetched at most every 6 hours). If so, it rebuilds, swaps the
binary atomically and re-runs your command. If the build fails it keeps the current version.
Turn it off in Settings → *Keep Upkeep itself up to date*, or update on demand with `upkeep self-update`.

## Usage

```sh
upkeep                 # the app
upkeep check           # what can be updated
upkeep update          # choose from a list, install
upkeep plan            # what an update would do: nothing changes
upkeep health          # problems with this Mac's software
upkeep history         # what was installed (--show ID, --undo ID, --failed)
upkeep list            # installed software and versions
upkeep doctor          # verify Upkeep itself
```

| Option | Effect |
| --- | --- |
| `-c, --category LIST` | `apps,homebrew,runtimes,packages,tools,docker,system` |
| `-o, --only LIST` | only these packages, e.g. `-o gh,node` |
| `--json` | machine-readable output for `check`, `list`, `plan`, `health`, `history` |
| `--no-refresh` | skip the `brew update` index refresh for this run |
| `--fresh` | ask every source again, even those checked a moment ago |
| `--microsoft` | also ask Microsoft AutoUpdate |
| `--plain` | `update`: one line per event instead of a live display |

`upkeep update` takes `routine`, `all` (without what may break your projects), names, or numbers
like `1,3-5`; a minus leaves something out: `all -3`.

<details>
<summary><b>Keyboard shortcuts</b></summary>

| Where | Keys |
| --- | --- |
| Everywhere | `1`–`4` / `Tab` switch screen · `r` check again · `?` help · `esc` back · `q` quit |
| Updates | `space` mark · `a` mark all but what may break projects, again for none · `enter` review · `/` search · `x` ignore, `u` bring back · `m` check Microsoft apps too |
| Review | `i` install · `esc` back |
| Installing | `s` skip this one · `esc` stop · `PgUp` `PgDn` output · afterwards `t` tries the failed ones again |
| History | `enter` read · `u` undo · `/` search · `f` only failed |
| Health | `enter` read |
| Settings | `space` turn on or off, or stop ignoring an update |

</details>

## How it works

```mermaid
flowchart LR
    P["Providers<br/>brew · mas · softwareupdate · apps<br/>npm · pip · uv · cargo · gem · …"] -->|parallel, read-only| E[Engine<br/>merge · dedupe · cache]
    E --> U[Updates]
    E --> H[System Health]
    U -->|your selection| PL[Planner<br/>dependencies · stages · risk]
    PL -->|explicit confirmation| X[Executor<br/>pre-check · run · verify]
    X --> HI[(History<br/>rollback info)]
```

1. **Scan.** Each provider runs in its own thread and only reads. A full scan of a real
   developer Mac takes about 4–5 s.
2. **Merge.** Duplicates between sources are removed: a Chrome installed by a cask is
   updated through the cask, not reported twice.
3. **Plan.**
   - What Homebrew would update anyway is added and marked *updated together with X*: outdated
     dependencies, and outdated packages that depend on X. If you ignored one of them, you are told.
   - Package managers are grouped into stages: `npm`, `pip` and `gem` run after the Homebrew
     formulae, because these may replace the runtime they use. They don't wait for apps.
   - Inside one manager: self-update first, then dependencies before dependents.
   - Each step starts as soon as what it depends on is done: it never waits for an
     unrelated step listed above it. Up to N run at once, where N comes from your CPU
     cores and current load (2–8; set `"jobs": N` in `config.json` to fix it).
   - Homebrew downloads (`brew fetch`) start right away, side by side, so the install
     itself mostly unpacks. Vendor app downloads run fully in parallel.
   - Homebrew formulae are upgraded by one `brew upgrade`, once all are downloaded: one at a
     time, brew would also upgrade the dependents of each, which are steps of their own.
   - Steps that share a tool (`brew`, `npm`, `pip`…) never overlap: those tools lock or
     share state. Steps known to need your password run alone, so the `sudo`
     prompt stays readable. If another one turns out to need it, what the others print waits.
4. **Risk.**
   - **High:** a minor/major jump of a language runtime. Needing your password or a restart is
     shown on its own: it is a cost, not a risk.
   - **Medium:** major version, 5 or more installed dependents, deprecated, a downgrade
     offered by the source, or versions that can't be compared.
   - **Low:** everything else.
5. **Run.** Before each step Upkeep skips it if the target version is already installed.
   Output is streamed live, with a timeout per step. After each step it re-reads the
   installed version and saves a history record, including the rollback command when one exists.
   - Stopping (`esc`, `q` or Ctrl-C) lets the running steps finish. Packages in the same
     `brew upgrade` finish together: they can be skipped only before it starts.
   - A step stopped with `s` gets SIGINT, which Homebrew handles safely, and is killed only
     if it is still there after 70 s.
   - Only one Upkeep installs at a time. If it crashes, the next launch reads the installed
     versions again and tells you what finished.
   - Nothing starts when the known downloads plus 1 GB don't fit on the disk.

### Architecture

```text
src/
├── main.rs            argument parsing, dispatch
├── cli.rs             non-interactive commands, `upkeep update`
├── ui.rs             words, columns and colours shared by the app and the command line
├── tui/               ratatui interface: state & input (mod.rs), rendering (view.rs)
├── engine.rs          parallel scan, merge, snapshot cache
├── planner.rs         dependency resolver, stages, risk analyzer
├── executor.rs        lanes, verification, skip/abort, rollback
├── health.rs          diagnostics
├── history.rs         append-only JSONL history
├── config.rs          settings, paths, logging
├── shell.rs           Runner trait: real processes (timeouts, streaming, setsid) and test mock
├── version.rs         version parsing and comparison
└── providers/         one module per source, all implementing `Provider`
```

**Adding a source** means implementing one trait and listing it in `providers::registry()`.
The engine, planner, executor and UI need no changes:

```rust
pub trait Provider: Send + Sync {
    fn id(&self) -> &'static str;
    fn name(&self) -> &'static str;
    fn category(&self) -> Category;
    fn after(&self) -> &'static [&'static str] { &[] }   // managers that must update first
    fn available(&self, ctx: &Ctx) -> bool;
    fn scan(&self, ctx: &Ctx) -> Result<ScanResult, String>;
    fn installed_version(&self, ctx: &Ctx, name: &str) -> Option<String> { None }
}
```

## Safety

- **No update without explicit confirmation.** There is no `--yes`. In the app you press `i`
  on a review that lists exactly what runs; `upkeep update` installs what you type, and asks again
  about anything it had to add, that needs your password or that may break your projects.
  Those last ones are never marked for you.
- **`sudo` only with your password, after your confirmation.** Steps that need it run in
  the normal terminal where you type the password as usual (the TUI pauses and resumes).
  Everything else runs without a controlling terminal, so nothing can prompt behind your back.
- **Nothing is deleted.** Old runtime versions, Docker images, volumes and containers
  stay. Cleanups such as `brew autoremove` or `docker image prune` are only suggested in Health.
- **Your projects are off-limits.** Project dependencies and virtual environments are
  never modified. pip is skipped entirely inside `VIRTUAL_ENV` / `CONDA_PREFIX`.
- **Official channels, verified.** Package managers, the App Store, Apple, Microsoft
  AutoUpdate, vendor HTTPS feeds and the Homebrew cask catalog (vendor URLs, sha256).
  Upkeep itself replaces an app only with a build signed by the same developer as the one you
  have. Updates that Homebrew installs, casks and `.pkg` installers, rely on its own checks.
- **Honest status.** "Up to date" is only said when every source answered. After a run each
  update is *updated* (verified), *not confirmed*, *failed*, *skipped* or *already up to date*. Every command that changes the system is logged.

## Performance

Measured on Apple Silicon, scanning a real developer machine (126 installed items,
15 providers):

| Metric | Value |
| --- | --- |
| Binary size | 1.3 MB (arm64, stripped, LTO) |
| Runtime dependencies | none (links only `libSystem`) |
| Peak memory of Upkeep | ~7 MB |
| Full scan | ~4–5 s, bounded by `brew update` and `softwareupdate`; ~0.6 s when both ran recently (15 min and 1 h). Microsoft AutoUpdate, when asked, adds ~11 s |

## Development

```sh
cargo test                       # mocked commands and temp dirs, nothing is installed
cargo clippy --all-targets -- -D warnings
cargo build --release
./scripts/screens.sh             # regenerate the README screenshots (demo data, real renderer)
```

Data lives in `~/.config/upkeep/` (`config.json`, `history.jsonl`, `last-scan.json`,
`slow-scan.json`, `upkeep.log`, and `run.lock`, `apps.lock` and `run.json` for the run in progress). Set `UPKEEP_HOME` to move it. `slow-scan.json` keeps the
macOS check, and the last Microsoft AutoUpdate answer, for an hour. `r` in the app, or `--fresh`,
checks macOS again; Microsoft only `m` or `--microsoft`.

## Limitations

- Homebrew, the App Store, macOS and rustup can't install older versions, so they have
  no undo. The review says so before anything runs.
- Electron apps updating through Squirrel keep their feed inside the app: they are marked
  *updates itself when opened*. Apps with no channel at all are *not verifiable*, never guessed.
- macOS may ask you to allow your terminal under **Privacy & Security → App Management**
  the first time Upkeep replaces an app.
- npm, gem and pip packages in a folder that belongs to the administrator are listed under *By hand*,
  and so is a second copy of the same app.
- Checking whether a Docker image has a newer tag would need a `docker pull`, so it isn't done.
- Download sizes appear only when the source reports them (macOS updates).

## License

[MIT](LICENSE)

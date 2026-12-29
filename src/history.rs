//! Persistent update history (JSON Lines, append-only) and rollback.

use crate::config;
use crate::model::Category;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Record {
    pub id: String,
    /// Unix seconds.
    pub date: u64,
    pub name: String,
    pub provider: String,
    pub category: Category,
    pub from: String,
    pub to: String,
    /// "update" | "rollback"
    pub operation: String,
    pub command: Vec<String>,
    /// Seconds the command took, for all the packages it installed (see `shared`).
    pub duration: f64,
    /// How many packages the command was for. 0 = one, or a record from before this was kept.
    pub shared: usize,
    /// Same for all records of one shared command: only the first is written with the output.
    pub batch: String,
    /// "success" | "unverified" | "already-current" | "failed" | "skipped"
    pub outcome: String,
    pub detail: Option<String>,
    /// argv that restores `from`, when supported.
    pub rollback: Option<Vec<String>>,
    pub output_tail: Vec<String>,
}

impl Record {
    pub fn failed(&self) -> bool {
        self.outcome == "failed"
    }
    /// "6.0s", or "6.0s for 11 together": how long each one took is not known.
    pub fn took(&self) -> String {
        let t = format!("{:.1}s", self.duration);
        if self.shared > 1 { format!("{t} for {} together", self.shared) } else { t }
    }
    /// The app backup this record's undo needs was replaced by a newer one or deleted.
    fn backup_gone(&self) -> bool {
        matches!(self.rollback.as_deref(), Some([_, op, backup, ..]) if op == "__app-restore" && !std::path::Path::new(backup).exists())
    }
}

pub struct History {
    path: PathBuf,
    /// Batches whose output is already written. Also keeps appends from interleaving.
    written: Mutex<HashSet<String>>,
}

#[derive(Default)]
pub struct Filter {
    pub category: Option<Category>,
    pub search: String,
    pub failed_only: bool,
}

impl History {
    pub fn open() -> Self {
        History { path: config::path(config::HISTORY), written: Mutex::default() }
    }

    #[cfg(test)]
    pub fn at(path: PathBuf) -> Self {
        History { path, written: Mutex::default() }
    }

    pub fn append(&self, r: &Record) -> Result<(), String> {
        let mut written = self.written.lock().unwrap();
        if let Some(d) = self.path.parent() {
            std::fs::create_dir_all(d).map_err(|e| e.to_string())?;
        }
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(&self.path).map_err(|e| format!("{}: {e}", self.path.display()))?;
        // One write per line keeps concurrent appends from interleaving.
        let mut r = r.clone();
        if written.contains(&r.batch) {
            r.output_tail.clear();
        }
        let line = serde_json::to_string(&r).unwrap() + "\n";
        f.write_all(line.as_bytes()).map_err(|e| e.to_string())?;
        if !r.batch.is_empty() {
            written.insert(r.batch);
        }
        Ok(())
    }

    /// Newest first. Corrupt lines are skipped and counted, never fatal. Every record gets its output
    /// back, and an undo that can't work any more is not offered.
    pub fn load(&self) -> (Vec<Record>, usize) {
        let text = std::fs::read_to_string(&self.path).unwrap_or_default();
        let mut bad = 0;
        let mut v: Vec<Record> = text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| serde_json::from_str(l).map_err(|_| bad += 1).ok())
            .collect();
        let tails: HashMap<String, Vec<String>> = v.iter().filter(|r| !r.batch.is_empty() && !r.output_tail.is_empty()).map(|r| (r.batch.clone(), r.output_tail.clone())).collect();
        for r in &mut v {
            if r.output_tail.is_empty() && let Some(t) = tails.get(&r.batch) {
                r.output_tail = t.clone();
            }
            if r.backup_gone() {
                r.rollback = None;
            }
        }
        v.reverse();
        (v, bad)
    }
}

pub fn filter<'a>(records: &'a [Record], f: &Filter) -> Vec<&'a Record> {
    let q = f.search.to_lowercase();
    records
        .iter()
        .filter(|r| f.category.is_none_or(|c| r.category == c))
        .filter(|r| !f.failed_only || r.failed())
        .filter(|r| q.is_empty() || r.name.to_lowercase().contains(&q) || r.provider.contains(&q))
        .collect()
}

pub fn new_id() -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    format!("{:x}{:02x}", t & 0xffff_ffff, N.fetch_add(1, Ordering::Relaxed) & 0xff)
}

/// Previous versions recorded for a package, newest first (for "consult previous versions").
pub fn previous_versions(records: &[Record], provider: &str, name: &str) -> Vec<String> {
    let mut v: Vec<String> = records
        .iter()
        .filter(|r| r.provider == provider && r.name == name && r.outcome == "success")
        .map(|r| r.from.clone())
        .collect();
    v.dedup();
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_load_filter_roundtrip() {
        let p = std::env::temp_dir().join(format!("upkeep-hist-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let h = History::at(p.clone());
        let mk = |name: &str, outcome: &str, cat| Record { id: new_id(), name: name.into(), provider: "npm".into(), category: cat, outcome: outcome.into(), from: "1.0".into(), ..Default::default() };
        h.append(&mk("typescript", "success", Category::Packages)).unwrap();
        h.append(&mk("gh", "failed", Category::Homebrew)).unwrap();
        std::fs::OpenOptions::new().append(true).open(&p).unwrap().write_all(b"{garbage\n").unwrap();
        let (recs, bad) = h.load();
        assert_eq!((recs.len(), bad), (2, 1));
        assert_eq!(recs[0].name, "gh", "newest first");
        assert_eq!(filter(&recs, &Filter { failed_only: true, ..Default::default() }).len(), 1);
        assert_eq!(filter(&recs, &Filter { search: "TYPE".into(), ..Default::default() }).len(), 1);
        assert_eq!(filter(&recs, &Filter { category: Some(Category::Packages), ..Default::default() }).len(), 1);
        assert_eq!(previous_versions(&recs, "npm", "typescript"), vec!["1.0"]);
        assert_ne!(new_id(), new_id());
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn shared_output_is_written_once_and_read_back_for_every_record() {
        let p = std::env::temp_dir().join(format!("upkeep-batch-{}.jsonl", std::process::id()));
        let h = History::at(p.clone());
        // As written before `shared` and `batch` existed.
        std::fs::write(&p, "{\"id\":\"old\",\"name\":\"gh\",\"duration\":6.0,\"output_tail\":[\"old line\"]}\n").unwrap();
        for name in ["lz4", "node"] {
            h.append(&Record { name: name.into(), duration: 6.0, shared: 2, batch: "b1".into(), output_tail: vec!["pouring".into()], ..Default::default() }).unwrap();
        }
        assert_eq!(std::fs::read_to_string(&p).unwrap().matches("pouring").count(), 1);
        let (recs, bad) = h.load();
        assert_eq!((recs.len(), bad), (3, 0));
        assert!(recs[..2].iter().all(|r| r.output_tail == ["pouring"] && r.took() == "6.0s for 2 together"));
        assert!(recs[2].output_tail == ["old line"] && recs[2].took() == "6.0s");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn undo_is_offered_only_while_the_backup_exists() {
        let p = std::env::temp_dir().join(format!("upkeep-undo-{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let h = History::at(p.clone());
        let undo = |cmd: &[&str]| h.append(&Record { rollback: Some(cmd.iter().map(|s| s.to_string()).collect()), ..Default::default() }).unwrap();
        undo(&["upkeep", "__app-restore", "/nonexistent/Foo-1.0.app", "/Applications/Foo.app"]);
        undo(&["upkeep", "__app-restore", p.to_str().unwrap(), "/Applications/Foo.app"]);
        undo(&["npm", "install", "-g", "typescript@5.4.0"]);
        let has: Vec<bool> = h.load().0.iter().rev().map(|r| r.rollback.is_some()).collect();
        assert_eq!(has, [false, true, true]);
        let _ = std::fs::remove_file(&p);
    }
}

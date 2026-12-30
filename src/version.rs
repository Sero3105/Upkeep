use std::cmp::Ordering;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Bump {
    None,
    Patch,
    Minor,
    Major,
    Unknown,
}

/// Numeric components: "v3.14.7_1" -> [3, 14, 7, 1].
pub fn parts(v: &str) -> Vec<u64> {
    v.split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .filter_map(|s| s[..s.len().min(18)].parse().ok())
        .collect()
}

/// Pre-release words, earliest stage first. Letters alone count only Python style, between digits
/// (`2.0b1`): `1.1.1a` (OpenSSL) and `27B50` (Apple build) are not pre-releases.
const STAGES: [&[&str]; 5] = [&["dev", "nightly", "canary", "snapshot", "next"], &["alpha", "a"], &["beta", "b"], &["pre", "preview", "prerelease"], &["rc"]];

/// The parts of a version in the order they decide, each only when those before it are equal.
struct Split<'a> {
    release: Vec<u64>,
    /// `STAGES.len()` = final.
    stage: usize,
    stage_no: Vec<u64>,
    /// A patch letter right after the last number: `3.6a`, `9e`. 0 = none.
    letter: u8,
    /// Homebrew's `_1`.
    revision: Vec<u64>,
    /// What follows the first `,` or `+`, with that sign: a build number, or a hash.
    tail: &'a str,
    /// Build number of `1.0 (100)`.
    build: Vec<u64>,
}

fn split(v: &str) -> Split<'_> {
    let (main, build) = v.split_once(" (").unwrap_or((v, ""));
    let (main, tail) = main.split_at(main.find(['+', ',']).unwrap_or(main.len()));
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let (main, revision) = main.rsplit_once('_').filter(|(m, r)| digits(r) && !parts(m).is_empty()).unwrap_or((main, ""));
    let done = |release, stage, stage_no, letter| Split { release, stage, stage_no, letter, revision: parts(revision), tail, build: parts(build) };
    let b = main.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let start = i;
        while i < b.len() && b[i].is_ascii_alphabetic() {
            i += 1;
        }
        if i == start {
            i += 1;
            continue;
        }
        let word = &main[start..i];
        let single = || {
            let before = main[..start].trim_end_matches(|c: char| c.is_ascii_digit());
            let after = main[i..].trim_start_matches(|c: char| c.is_ascii_digit());
            let edge = |c: Option<char>| !c.is_some_and(|c| c.is_ascii_alphanumeric());
            before.len() < start && after.len() < main.len() - i && edge(before.chars().next_back()) && edge(after.chars().next())
        };
        let stage = if word.len() == 1 { word.to_string() } else { word.to_ascii_lowercase() };
        if let Some(n) = STAGES.iter().position(|s| s.contains(&stage.as_str()))
            && b[..start].iter().any(u8::is_ascii_digit) && (word.len() > 1 || single()) {
                return done(parts(&main[..start]), n, parts(&main[i..]), 0);
            }
    }
    let letter = match b {
        [.., n, l] if n.is_ascii_digit() && l.is_ascii_alphabetic() => l.to_ascii_lowercase(),
        _ => 0,
    };
    done(parts(main), STAGES.len(), vec![], letter)
}

/// A build number has an order, a hash (`,3a5f`) has none.
fn numeric(tail: &str) -> bool {
    tail.bytes().skip(1).all(|b| b.is_ascii_digit() || b == b'.' || b == b',')
}

/// Equal for `compare`, but not the same version: only a hash differs (`1.2,abc` and `1.2,def`).
/// Metadata after `+` that only one side has says nothing.
pub fn other_hash(a: &str, b: &str) -> bool {
    let (ta, tb) = (split(a).tail, split(b).tail);
    let both = !ta.is_empty() && !tb.is_empty();
    ta != tb && !(numeric(ta) && numeric(tb)) && (both || ta.starts_with(',') || tb.starts_with(',')) && compare(a, b).is_eq()
}

/// Missing components are zeros: 2.0 = 2.0.0.
fn compare_parts(a: &[u64], b: &[u64]) -> Ordering {
    let at = |v: &[u64], i: usize| v.get(i).copied().unwrap_or(0);
    (0..a.len().max(b.len())).map(|i| at(a, i).cmp(&at(b, i))).find(|o| o.is_ne()).unwrap_or(Ordering::Equal)
}

/// An app's visible version and build number in one string `compare` understands: "1.0 (100)".
pub fn with_build(short: &str, build: &str) -> String {
    if build.is_empty() { short.to_string() } else { format!("{short} ({build})") }
}

/// `1.0-beta2` < `1.0-beta10` < `1.0-rc1` < `1.0` < `1.0_1` < `1.0a` < `1.0.1`, and `1.0,5` < `1.0,6` < `1.0.1,3`.
/// Apps (`with_build`): the visible version decides; the build settles a tie, or a version that
/// isn't plain numbers. Build first would refuse 2.0 (5) over 1.9 (1234). A build only one side
/// has says nothing.
pub fn compare(a: &str, b: &str) -> Ordering {
    let (x, y) = (split(a), split(b));
    if parts(a).is_empty() && parts(b).is_empty() {
        return a.cmp(b);
    }
    let mut shown = compare_parts(&x.release, &y.release).then(x.stage.cmp(&y.stage)).then(compare_parts(&x.stage_no, &y.stage_no)).then(x.letter.cmp(&y.letter)).then(compare_parts(&x.revision, &y.revision));
    if numeric(x.tail) && numeric(y.tail) {
        shown = shown.then(compare_parts(&parts(x.tail), &parts(y.tail)));
    }
    if x.build.is_empty() || y.build.is_empty() {
        return shown;
    }
    let plain = |v: &str| v.split(" (").next().is_some_and(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit() || b == b'.'));
    let build = compare_parts(&x.build, &y.build);
    if plain(a) && plain(b) { shown.then(build) } else { build }
}

pub fn is_newer(candidate: &str, than: &str) -> bool {
    compare(candidate, than) == Ordering::Greater
}

pub fn bump(from: &str, to: &str) -> Bump {
    let (a, b) = (split(from).release, split(to).release);
    if parts(from).is_empty() || parts(to).is_empty() {
        return if from == to { Bump::None } else { Bump::Unknown };
    }
    for i in 0..a.len().max(b.len()) {
        if a.get(i).unwrap_or(&0) != b.get(i).unwrap_or(&0) {
            return match i {
                0 => Bump::Major,
                1 => Bump::Minor,
                _ => Bump::Patch,
            };
        }
    }
    // Same release: only the pre-release stage or the build changes.
    if compare(from, to).is_eq() { Bump::None } else { Bump::Patch }
}

/// First dotted version in a `--version` line: "git version 2.50.1 (Apple Git-155)" -> "2.50.1".
pub fn extract(text: &str) -> Option<String> {
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        // Letters may prefix a version ("v1.2", "go1.22.0"); never start mid-number.
        if b[i].is_ascii_digit() && (i == 0 || !(b[i - 1].is_ascii_digit() || b[i - 1] == b'.')) {
            let start = i;
            while i < b.len() && (b[i].is_ascii_digit() || b[i] == b'.') {
                i += 1;
            }
            let tok = text[start..i].trim_end_matches('.');
            if tok.contains('.') {
                return Some(tok.to_string());
            }
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_numerically() {
        assert_eq!(compare("1.10.0", "1.9.9"), Ordering::Greater);
        assert_eq!(compare("78.3", "78.3_1"), Ordering::Less);
        assert_eq!(compare("2.0", "2.0.0"), Ordering::Equal);
        assert!(is_newer("157.0.8103.39", "150.0.7871.47"));
        assert!(!is_newer("1.0", "1.0"));
    }

    #[test]
    fn orders_pre_releases_before_the_release() {
        for w in [
            &["5.0.0-alpha", "5.0.0-beta.1", "5.0.0-beta.2", "5.0.0-rc.1", "5.0.0", "5.0.1-beta.1", "5.0.1"][..],
            &["1.0.dev3", "1.0a1", "1.0b2", "1.0beta10", "1.0rc1", "1.0", "1.0.post1"],
            &["10.0.0-preview.7", "10.0.0-RC.1", "10.0.0"],
            &["0.9", "1.0-SNAPSHOT", "1.0"],
            // Not pre-releases: letter patches, Apple builds, revisions, dates, build numbers.
            &["1.1.1", "1.1.1.1"],
            &["27A50", "27B51"],
            &["78.3", "78.3_1", "78.3_2"],
            &["2026-08-13", "2026-12-01"],
            &["1.0", "1.0-1", "1.0-2"],
            &["1.0.0+5", "1.0.0+6"],
            &["1.0 (100)", "1.0 (101)", "1.0.1 (1)"],
            // The release decides before revisions, patch letters and builds.
            &["8.0", "8.0_1", "8.0_2", "8.0.1", "8.0.1_1", "8.1"],
            &["1.2_3", "1.2.1"],
            &["3.5a", "3.6rc1", "3.6", "3.6_1", "3.6a", "3.6a_1", "3.6b", "3.6.1"],
            &["9e", "9f", "10"],
            &["2.0a1", "2.0b1", "2.0"],
            &["5.5,2256", "5.5,2257", "5.5.1,2273"],
            &["1.0+20", "1.0.1+3"],
        ] {
            for i in 0..w.len() {
                for j in 0..w.len() {
                    assert_eq!(compare(w[i], w[j]), i.cmp(&j), "{} vs {}", w[i], w[j]);
                    assert_eq!(bump(w[i], w[j]) == Bump::None, i == j, "{} to {}", w[i], w[j]);
                }
            }
        }
        assert_eq!(compare("1.1.1a", "1.1.1"), Ordering::Greater, "an OpenSSL patch letter is not an alpha");
        assert_eq!(compare("1.0.0+beta.0", "1.0.0"), Ordering::Equal);
        assert_eq!(bump("8.0_1", "8.0.1"), Bump::Patch);
        assert_eq!(bump("5.5,2257", "6.0,1"), Bump::Major);
    }

    #[test]
    fn hashes_have_no_order_but_are_not_the_same_version() {
        for (a, b) in [("4.1,3a5", "4.1,2b7"), ("1.2.3,abc123", "1.2.3,99"), ("1.2,45,abc", "1.2,44,def"), ("1.2,abc", "1.2"), ("1.0+ab1", "1.0+cd2")] {
            assert!(compare(a, b).is_eq() && compare(b, a).is_eq() && bump(a, b) == Bump::None, "{a} {b}");
            assert!(other_hash(a, b) && other_hash(b, a) && !other_hash(a, a), "{a} {b}");
        }
        assert!(is_newer("1.2.4,aaa", "1.2.3,fff") && !other_hash("1.2.4,aaa", "1.2.3,fff"), "the release decides");
        for (a, b) in [("1.0.0+beta.0", "1.0.0"), ("2.0", "2.0.0"), ("1.0,5", "1.0,5.0"), ("1.0,5", "1.0,6"), ("1.0 (1)", "1.0")] {
            assert!(!other_hash(a, b) && !other_hash(b, a), "{a} {b}");
        }
    }

    #[test]
    fn apps_compare_visible_version_then_build() {
        let n = |a: (&str, &str), b: (&str, &str)| is_newer(&with_build(a.0, a.1), &with_build(b.0, b.1));
        assert!(n(("1.0", "101"), ("1.0", "100")) && !n(("1.0", "100"), ("1.0", "100")) && !n(("1.0", "99"), ("1.0", "100")));
        assert!(n(("2.0", "5"), ("1.9", "1234")) && !n(("1.9", "1234"), ("2.0", "5")), "another build scheme");
        assert!(n(("1.0", "105"), ("1.0-beta2", "100")) && !n(("1.0-beta2", "100"), ("1.0", "105")), "not plain numbers");
        assert!(n(("1.1", ""), ("1.0", "7")) && !n(("1.0", ""), ("1.0", "7")) && !n(("1.0", "7"), ("1.0", "")));
    }

    #[test]
    fn classifies_bumps() {
        assert_eq!(bump("1.2.3", "2.0.0"), Bump::Major);
        assert_eq!(bump("3.12.1", "3.13.0"), Bump::Minor);
        assert_eq!(bump("1.4.7", "1.4.8"), Bump::Patch);
        assert_eq!(bump("78.3", "78.3_1"), Bump::Patch);
        assert_eq!(bump("5.0.0-beta.1", "5.0.0"), Bump::Patch);
        assert_eq!(bump("1.0 (100)", "1.0 (101)"), Bump::Patch);
        assert_eq!(bump("1.9-beta.1", "2.0"), Bump::Major);
        assert_eq!(bump("latest", "nightly"), Bump::Unknown);
        assert_eq!(bump("1.0", "1.0"), Bump::None);
    }

    #[test]
    fn extracts_versions() {
        assert_eq!(extract("git version 2.50.1 (Apple Git-155)").as_deref(), Some("2.50.1"));
        assert_eq!(extract("2.1.318 (Claude Code)").as_deref(), Some("2.1.318"));
        assert_eq!(extract("Terraform v1.9.0").as_deref(), Some("1.9.0"));
        assert_eq!(extract("OpenSSL 3.6.0 1 Oct 2025").as_deref(), Some("3.6.0"));
        assert_eq!(extract("x86_64 build"), None);
        assert_eq!(extract("go1.22.0").as_deref(), Some("1.22.0"));
        assert_eq!(extract("cpython 3.14.7 macos").as_deref(), Some("3.14.7"));
    }
}

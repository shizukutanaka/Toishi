//! Event-driven staleness and expiry rules (spec §3).
//!
//! Code-pattern staleness is driven primarily by discrete repository events
//! (major-version dependency bumps in `Cargo.toml`, `package.json`, `go.mod`,
//! `pyproject.toml`) paired with a slow, deterministic time component measured
//! against the repository's newest commit timestamp (never wall-clock time).

use crate::{date_from_unix, DiffLine};
use std::collections::{BTreeMap, BTreeSet};

/// Default inactivity threshold in days (measured relative to the newest
/// commit in the mined repository history, never wall-clock time).
pub const DEFAULT_STALE_DAYS: u64 = 365;

/// Confidence multiplier applied when a breaking dependency bump invalidates a skill.
pub const DEP_BUMP_DECAY: f64 = 0.5;

/// Confidence multiplier applied when a skill exceeds the inactivity threshold.
pub const INACTIVITY_DECAY: f64 = 0.75;

/// Floor for decayed confidence scores.
pub const MIN_CONFIDENCE: f64 = 0.1;

/// Git pathspecs for dependency manifest files.
pub const MANIFEST_PATHSPECS: [&str; 4] = [
    ":(glob)**/Cargo.toml",
    ":(glob)**/package.json",
    ":(glob)**/go.mod",
    ":(glob)**/pyproject.toml",
];

/// A commit's diff restricted to dependency manifest files.
#[derive(Debug, Clone)]
pub struct ManifestCommit {
    pub hash: String,
    pub timestamp: i64,
    pub lines: Vec<DiffLine>,
}

/// A detected breaking (major or 0.x minor) dependency version bump.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DepBump {
    pub commit_hash: String,
    pub timestamp: i64,
    pub date: String,
    pub manifest_path: String,
    pub dependency: String,
    pub from_version: String,
    pub to_version: String,
}

/// Result of evaluating staleness for a single skill.
#[derive(Debug, Clone, PartialEq)]
pub struct StalenessStatus {
    pub stale: bool,
    pub reason: Option<String>,
    pub adjusted_confidence: f64,
}

/// Parsed (major, minor) version pair with original string.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedVersion {
    major: u64,
    minor: u64,
    raw: String,
}

fn parse_version(raw: &str) -> Option<ParsedVersion> {
    let trimmed = raw
        .trim()
        .trim_matches(|c| matches!(c, '"' | '\'' | ',' | ';'));
    let cleaned = trimmed
        .trim_start_matches(['^', '~', '>', '<', '=', ' ', 'v', 'V'])
        .trim();
    if cleaned.is_empty() {
        return None;
    }
    let mut parts = cleaned.split('.');
    let major_str = parts.next()?;
    let major_digits: String = major_str
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if major_digits.is_empty() {
        return None;
    }
    let major: u64 = major_digits.parse().ok()?;
    let minor: u64 = parts
        .next()
        .map(|s| {
            let d: String = s.chars().take_while(|c| c.is_ascii_digit()).collect();
            d.parse::<u64>().unwrap_or(0)
        })
        .unwrap_or(0);
    Some(ParsedVersion {
        major,
        minor,
        raw: trimmed.to_string(),
    })
}

/// Whether upgrading from `old` to `new` is a breaking SemVer bump:
/// - major version increased (e.g. 1.x -> 2.x), or
/// - 0.x minor version increased (e.g. 0.8 -> 0.9, breaking in SemVer/Cargo).
fn is_breaking_bump(old: &ParsedVersion, new: &ParsedVersion) -> bool {
    new.major > old.major || (old.major == 0 && new.major == 0 && new.minor > old.minor)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ManifestKind {
    CargoToml,
    PackageJson,
    GoMod,
    PyprojectToml,
}

fn manifest_kind(path: &str) -> Option<ManifestKind> {
    let file = path.rsplit('/').next().unwrap_or(path);
    match file {
        "Cargo.toml" => Some(ManifestKind::CargoToml),
        "package.json" => Some(ManifestKind::PackageJson),
        "go.mod" => Some(ManifestKind::GoMod),
        "pyproject.toml" => Some(ManifestKind::PyprojectToml),
        _ => None,
    }
}

fn extract_quoted(s: &str) -> Option<&str> {
    let start = s.find(['"', '\''])?;
    let quote = s.as_bytes()[start] as char;
    let rest = &s[start + 1..];
    let end = rest.find(quote)?;
    Some(&rest[..end])
}

/// Extract `(dependency_name, version)` from one diff line of a manifest file.
fn parse_manifest_line(kind: ManifestKind, text: &str) -> Option<(String, ParsedVersion)> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("//") {
        return None;
    }
    match kind {
        ManifestKind::CargoToml => {
            let (lhs, rhs) = trimmed.split_once('=')?;
            let dep = lhs.trim().trim_matches(['"', '\'']);
            if dep.is_empty()
                || matches!(
                    dep,
                    "version" | "edition" | "rust-version" | "resolver" | "msrv"
                )
                || !dep
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
            {
                return None;
            }
            let rhs = rhs.trim();
            let ver_str = if rhs.starts_with('{') {
                let idx = rhs.find("version")?;
                let after = &rhs[idx + "version".len()..];
                let (_, vpart) = after.split_once('=')?;
                extract_quoted(vpart)?
            } else {
                extract_quoted(rhs)?
            };
            let ver = parse_version(ver_str)?;
            Some((dep.to_string(), ver))
        }
        ManifestKind::PackageJson => {
            let (lhs, rhs) = trimmed.split_once(':')?;
            let dep = extract_quoted(lhs)?;
            if dep.is_empty()
                || matches!(
                    dep,
                    "version" | "lockfileVersion" | "node" | "npm" | "pnpm" | "yarn"
                )
            {
                return None;
            }
            let ver_str = extract_quoted(rhs)?;
            let ver = parse_version(ver_str)?;
            Some((dep.to_string(), ver))
        }
        ManifestKind::GoMod => {
            let rest = trimmed.strip_prefix("require").map_or(trimmed, str::trim);
            let mut parts = rest.split_whitespace();
            let dep = parts.next()?;
            let ver_str = parts.next()?;
            if matches!(dep, "go" | "toolchain" | "module") || !ver_str.starts_with('v') {
                return None;
            }
            let ver = parse_version(ver_str)?;
            Some((dep.to_string(), ver))
        }
        ManifestKind::PyprojectToml => {
            // Form 1: PEP 621 list item like `"requests>=2.0.0",`
            if trimmed.starts_with('"') || trimmed.starts_with('\'') {
                let spec = extract_quoted(trimmed)?;
                let op_idx = spec.find(['>', '<', '=', '~', '^'])?;
                let dep = spec[..op_idx].trim();
                let dep = dep.split('[').next().unwrap_or(dep).trim();
                if dep.is_empty() {
                    return None;
                }
                let ver_part = spec[op_idx..].split(',').next().unwrap_or("");
                let ver = parse_version(ver_part)?;
                return Some((dep.to_string(), ver));
            }
            // Form 2: Poetry-style `requests = "^2.0.0"`
            let (lhs, rhs) = trimmed.split_once('=')?;
            let dep = lhs.trim().trim_matches(['"', '\'']);
            if dep.is_empty() || matches!(dep, "version" | "requires-python" | "python") {
                return None;
            }
            let ver_str = extract_quoted(rhs)?;
            let ver = parse_version(ver_str)?;
            Some((dep.to_string(), ver))
        }
    }
}

/// Detect all breaking dependency bumps from collected manifest commits.
/// Output is sorted deterministically by `(timestamp, manifest_path, dependency, commit_hash)`.
pub fn detect_dep_bumps(commits: &[ManifestCommit]) -> Vec<DepBump> {
    let mut bumps = Vec::new();
    for commit in commits {
        // Group removed and added versions by (manifest_path, dependency).
        // A manifest can declare the same dependency in several tables
        // ([dependencies], [dev-dependencies], target tables, ...), so one
        // commit can carry several -/+ lines for the same key. Keep every
        // version in diff order and pair the i-th removed line with the
        // i-th added line: collapsing to a single version would silently
        // drop the other tables' bumps, and which one survived would
        // depend on the tables' order in the file.
        let mut removed: BTreeMap<(&str, String), Vec<ParsedVersion>> = BTreeMap::new();
        let mut added: BTreeMap<(&str, String), Vec<ParsedVersion>> = BTreeMap::new();

        for dl in &commit.lines {
            let Some(kind) = manifest_kind(&dl.path) else {
                continue;
            };
            let Some((dep, ver)) = parse_manifest_line(kind, &dl.text) else {
                continue;
            };
            match dl.sign {
                '-' => {
                    removed
                        .entry((dl.path.as_str(), dep))
                        .or_default()
                        .push(ver);
                }
                '+' => {
                    added.entry((dl.path.as_str(), dep)).or_default().push(ver);
                }
                _ => {}
            }
        }

        for ((path, dep), old_vers) in removed {
            if let Some(new_vers) = added.get(&(path, dep.clone())) {
                for (old_ver, new_ver) in old_vers.iter().zip(new_vers.iter()) {
                    if is_breaking_bump(old_ver, new_ver) {
                        bumps.push(DepBump {
                            commit_hash: commit.hash.clone(),
                            timestamp: commit.timestamp,
                            date: date_from_unix(commit.timestamp),
                            manifest_path: path.to_string(),
                            dependency: dep.clone(),
                            from_version: old_ver.raw.clone(),
                            to_version: new_ver.raw.clone(),
                        });
                    }
                }
            }
        }
    }

    bumps.sort_by(|a, b| {
        a.timestamp
            .cmp(&b.timestamp)
            .then_with(|| a.manifest_path.cmp(&b.manifest_path))
            .then_with(|| a.dependency.cmp(&b.dependency))
            .then_with(|| a.commit_hash.cmp(&b.commit_hash))
    });
    bumps
}

/// Whether `manifest_path` covers at least one file in `skill_paths`.
/// A manifest at the repository root covers every path; a manifest in a
/// subdirectory `sub/Cargo.toml` covers paths under `sub/`.
fn manifest_covers_paths(manifest_path: &str, skill_paths: &BTreeSet<String>) -> bool {
    match manifest_path.rfind('/') {
        None => true,
        Some(idx) => {
            let prefix = &manifest_path[..=idx];
            skill_paths.iter().any(|p| p.starts_with(prefix))
        }
    }
}

/// Evaluate staleness for a skill against breaking dependency bumps and
/// repository-relative inactivity.
pub fn evaluate_staleness(
    base_confidence: f64,
    skill_last_ts: i64,
    skill_paths: &BTreeSet<String>,
    dep_bumps: &[DepBump],
    repo_head_ts: i64,
    stale_days: u64,
) -> StalenessStatus {
    // 1. Event-driven invalidation: newest breaking dependency bump after skill_last_ts
    //    whose manifest covers the skill's paths.
    let newest_bump = dep_bumps
        .iter()
        .filter(|b| {
            b.timestamp > skill_last_ts && manifest_covers_paths(&b.manifest_path, skill_paths)
        })
        .max_by(|a, b| {
            a.timestamp
                .cmp(&b.timestamp)
                .then_with(|| a.dependency.cmp(&b.dependency))
                .then_with(|| a.commit_hash.cmp(&b.commit_hash))
        });

    if let Some(bump) = newest_bump {
        let adjusted = (base_confidence * DEP_BUMP_DECAY).max(MIN_CONFIDENCE);
        return StalenessStatus {
            stale: true,
            reason: Some(format!(
                "dependency major bump: {} {} -> {} ({})",
                bump.dependency, bump.from_version, bump.to_version, bump.date
            )),
            adjusted_confidence: adjusted,
        };
    }

    // 2. Slow time component: measured strictly against repo_head_ts (deterministic).
    if stale_days > 0 && repo_head_ts > skill_last_ts {
        let inactive_days = ((repo_head_ts - skill_last_ts) / 86_400) as u64;
        if inactive_days >= stale_days {
            let adjusted = (base_confidence * INACTIVITY_DECAY).max(MIN_CONFIDENCE);
            return StalenessStatus {
                stale: true,
                reason: Some(format!(
                    "inactive for {inactive_days} days in repository history (threshold: {stale_days})"
                )),
                adjusted_confidence: adjusted,
            };
        }
    }

    StalenessStatus {
        stale: false,
        reason: None,
        adjusted_confidence: base_confidence,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diff_line(sign: char, path: &str, text: &str) -> DiffLine {
        DiffLine {
            sign,
            path: path.to_string(),
            text: text.to_string(),
        }
    }

    #[test]
    fn parse_version_minor_defaults_and_overflow_pinned() {
        // Pinned by the numeric-field probe (2026-12-10): the minor
        // component defaults to 0 when absent ("1", "1.", "v2") and also
        // when its digits overflow u64 — an unreadable minor is treated
        // the same as a missing one. An overflowing major makes the
        // whole version unparseable, so the line is not a version line.
        assert_eq!(parse_version("1").map(|v| (v.major, v.minor)), Some((1, 0)));
        assert_eq!(
            parse_version("1.").map(|v| (v.major, v.minor)),
            Some((1, 0))
        );
        assert_eq!(
            parse_version("v2").map(|v| (v.major, v.minor)),
            Some((2, 0))
        );
        assert_eq!(
            parse_version("1.99999999999999999999999999").map(|v| (v.major, v.minor)),
            Some((1, 0))
        );
        assert_eq!(parse_version("99999999999999999999999999.1"), None);
    }

    #[test]
    fn detects_cargo_and_npm_major_bumps() {
        let commits = vec![
            ManifestCommit {
                hash: "11111111".to_string(),
                timestamp: 1_770_000_000,
                lines: vec![
                    diff_line('-', "Cargo.toml", r#"serde = "1.0.200""#),
                    diff_line('+', "Cargo.toml", r#"serde = "2.0.0""#),
                    // Patch bump should not trigger.
                    diff_line('-', "Cargo.toml", r#"anyhow = "1.0.80""#),
                    diff_line('+', "Cargo.toml", r#"anyhow = "1.0.86""#),
                    // 0.x minor bump IS breaking in SemVer/Cargo.
                    diff_line(
                        '-',
                        "Cargo.toml",
                        r#"axum = { version = "0.7.5", features = ["json"] }"#,
                    ),
                    diff_line(
                        '+',
                        "Cargo.toml",
                        r#"axum = { version = "0.8.0", features = ["json"] }"#,
                    ),
                ],
            },
            ManifestCommit {
                hash: "22222222".to_string(),
                timestamp: 1_770_100_000,
                lines: vec![
                    diff_line('-', "web/package.json", r#"  "react": "^18.2.0","#),
                    diff_line('+', "web/package.json", r#"  "react": "^19.0.0","#),
                ],
            },
        ];

        let bumps = detect_dep_bumps(&commits);
        assert_eq!(bumps.len(), 3);
        assert_eq!(bumps[0].dependency, "axum");
        assert_eq!(bumps[1].dependency, "serde");
        assert_eq!(bumps[2].dependency, "react");
        assert_eq!(bumps[2].manifest_path, "web/package.json");
    }

    #[test]
    fn detect_dep_bumps_pairs_duplicate_dep_lines_in_diff_order() {
        // The same dependency can be declared in several tables of one
        // manifest ([dependencies] and [dev-dependencies], say) and a
        // single commit can bump both. The -/+ lines pair in diff order,
        // so each table's bump is judged on its own versions: collapsing
        // to the last line seen used to drop the [dependencies] breaking
        // bump whenever the dev table's lines came later in the file.
        let mk = |lines: Vec<DiffLine>| {
            vec![ManifestCommit {
                hash: "99999999".to_string(),
                timestamp: 1_770_300_000,
                lines,
            }]
        };
        // [dependencies] 1.0 -> 2.0 (breaking), [dev-dependencies]
        // 1.0 -> 1.5 (not breaking), dependencies first in the file.
        let deps_first = mk(vec![
            diff_line('-', "Cargo.toml", r#"serde = "1.0""#),
            diff_line('+', "Cargo.toml", r#"serde = "2.0""#),
            diff_line('-', "Cargo.toml", r#"serde = "1.0""#),
            diff_line('+', "Cargo.toml", r#"serde = "1.5""#),
        ]);
        let bumps = detect_dep_bumps(&deps_first);
        assert_eq!(bumps.len(), 1);
        assert_eq!(bumps[0].from_version, "1.0");
        assert_eq!(bumps[0].to_version, "2.0");
        // Same bumps with the dev table first in the file.
        let dev_first = mk(vec![
            diff_line('-', "Cargo.toml", r#"serde = "1.0""#),
            diff_line('+', "Cargo.toml", r#"serde = "1.5""#),
            diff_line('-', "Cargo.toml", r#"serde = "1.0""#),
            diff_line('+', "Cargo.toml", r#"serde = "2.0""#),
        ]);
        let bumps = detect_dep_bumps(&dev_first);
        assert_eq!(bumps.len(), 1);
        assert_eq!(bumps[0].from_version, "1.0");
        assert_eq!(bumps[0].to_version, "2.0");
        // Distinct versions per table: both breaking bumps are reported,
        // each with its own from/to pair.
        let distinct = mk(vec![
            diff_line('-', "Cargo.toml", r#"serde = "1.0""#),
            diff_line('+', "Cargo.toml", r#"serde = "2.0""#),
            diff_line('-', "Cargo.toml", r#"serde = "0.9""#),
            diff_line('+', "Cargo.toml", r#"serde = "1.5""#),
        ]);
        let bumps = detect_dep_bumps(&distinct);
        assert_eq!(bumps.len(), 2);
        assert_eq!(bumps[0].from_version, "1.0");
        assert_eq!(bumps[0].to_version, "2.0");
        assert_eq!(bumps[1].from_version, "0.9");
        assert_eq!(bumps[1].to_version, "1.5");
        // Two non-breaking bumps of the same dep stay unreported.
        let calm = mk(vec![
            diff_line('-', "Cargo.toml", r#"serde = "1.0""#),
            diff_line('+', "Cargo.toml", r#"serde = "1.5""#),
            diff_line('-', "Cargo.toml", r#"serde = "1.0""#),
            diff_line('+', "Cargo.toml", r#"serde = "1.6""#),
        ]);
        assert!(detect_dep_bumps(&calm).is_empty());
    }

    #[test]
    fn detects_go_and_pyproject_major_bumps() {
        let commits = vec![ManifestCommit {
            hash: "33333333".to_string(),
            timestamp: 1_770_200_000,
            lines: vec![
                diff_line('-', "go.mod", "\tgithub.com/gin-gonic/gin v1.9.1"),
                diff_line('+', "go.mod", "\tgithub.com/gin-gonic/gin v2.0.0"),
                diff_line('-', "pyproject.toml", r#"  "pydantic>=1.10.0","#),
                diff_line('+', "pyproject.toml", r#"  "pydantic>=2.0.0","#),
            ],
        }];

        let bumps = detect_dep_bumps(&commits);
        assert_eq!(bumps.len(), 2);
        assert_eq!(bumps[0].dependency, "github.com/gin-gonic/gin");
        assert_eq!(bumps[1].dependency, "pydantic");
    }

    #[test]
    fn scope_matching_respects_subdirectories() {
        let bump = DepBump {
            commit_hash: "aaaa".to_string(),
            timestamp: 200,
            date: "2026-02-01".to_string(),
            manifest_path: "web/package.json".to_string(),
            dependency: "react".to_string(),
            from_version: "^18.0.0".to_string(),
            to_version: "^19.0.0".to_string(),
        };

        let backend_paths: BTreeSet<String> = ["api/main.rs".to_string()].into_iter().collect();
        let frontend_paths: BTreeSet<String> = ["web/App.tsx".to_string()].into_iter().collect();

        let backend = evaluate_staleness(
            0.6,
            100,
            &backend_paths,
            std::slice::from_ref(&bump),
            200,
            365,
        );
        assert!(!backend.stale);
        assert!((backend.adjusted_confidence - 0.6).abs() < 1e-9);

        let frontend = evaluate_staleness(0.6, 100, &frontend_paths, &[bump], 200, 365);
        assert!(frontend.stale);
        assert!((frontend.adjusted_confidence - 0.3).abs() < 1e-9);
        assert!(frontend.reason.unwrap().contains("react"));
    }

    #[test]
    fn inactivity_decay_uses_repo_head_timestamp() {
        let paths: BTreeSet<String> = ["src/lib.rs".to_string()].into_iter().collect();
        let day = 86_400;
        let fresh = evaluate_staleness(0.6, 1_000, &paths, &[], 1_000 + 100 * day, 365);
        assert!(!fresh.stale);

        let stale = evaluate_staleness(0.6, 1_000, &paths, &[], 1_000 + 400 * day, 365);
        assert!(stale.stale);
        assert!((stale.adjusted_confidence - 0.45).abs() < 1e-9);
        assert!(stale.reason.unwrap().contains("inactive for 400 days"));

        // Disabled when stale_days == 0.
        let disabled = evaluate_staleness(0.6, 1_000, &paths, &[], 1_000 + 400 * day, 0);
        assert!(!disabled.stale);
    }
}

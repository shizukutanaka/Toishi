//! emit stage (spec §2, §3, §4): turn candidate clusters into skills.
//!
//! For each candidate, a draft skill is built:
//! - a slug `name` (lowercase letters/digits/hyphens, <= 64 chars, equal
//!   to the output directory name),
//! - a `description` (<= 200 chars, third person, deliberately "pushy",
//!   carrying trigger keywords: the imperative phrase from commit
//!   subjects, identifiers from the diff, and a path glob),
//! - a body of at most 40 lines (pattern summary, representative
//!   normalized diff, source commits).
//!
//! The draft then passes the security gate: if the blocklist matches any
//! member subject, representative line, or the generated text itself, the
//! candidate is rejected and the reason is recorded. Surviving skills are
//! written as `<out>/<name>/SKILL.md`, a source manifest, and one `registry.jsonl` record
//! each; rejections go to `rejected.jsonl`.
//!
//! Confidence (spec §3): the initial value is the documented, deterministic
//! function `support / (support + 2)` of the support count. `last_verified`
//! is the newest commit date inside the cluster — never the wall clock.

use crate::ast::DiffMode;
use crate::classify::Category;
use crate::cluster::Cluster;
use crate::{date_from_unix, json_escape, Commit, CommitPattern};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

/// Maximum length of a skill name.
pub const MAX_NAME_LEN: usize = 64;
/// Maximum length of a skill description, in characters.
pub const MAX_DESCRIPTION_LEN: usize = 200;
/// Maximum number of lines in a SKILL.md body (after the frontmatter).
pub const MAX_BODY_LINES: usize = 40;
pub const SOURCES_FILE: &str = "sources.txt";
pub const SOURCES_SHORT: &str = "toishi-sources-v1 short";
pub const SOURCES_FULL: &str = "toishi-sources-v1 full";
pub const SOURCES_V2_PREFIX: &str = "toishi-sources-v2";

/// Format the header line for `sources.txt`. Keeps v1 format for default
/// line mode so v0.1 outputs remain byte-identical.
pub fn sources_header(full_source_ids: bool, diff_mode: DiffMode) -> String {
    match diff_mode {
        DiffMode::Line => {
            if full_source_ids {
                SOURCES_FULL.to_string()
            } else {
                SOURCES_SHORT.to_string()
            }
        }
        DiffMode::Ast => {
            let id_mode = if full_source_ids { "full" } else { "short" };
            format!("{SOURCES_V2_PREFIX} {id_mode} {}", diff_mode.as_str())
        }
    }
}

/// Initial confidence for a skill with the given support:
/// `support / (support + 2)` — 0.5 at support 2, 0.6 at 3, 0.8 at 8,
/// approaching 1 as support grows.
pub fn initial_confidence(support: usize) -> f64 {
    let s = support as f64;
    s / (s + 2.0)
}

/// A fully built skill, ready to write.
#[derive(Debug, Clone)]
pub struct SkillFile {
    pub name: String,
    pub content: String,
    pub confidence: f64,
    pub stability: f64,
    pub last_verified: String,
    pub last_ts: i64,
    pub paths: BTreeSet<String>,
    pub stale: bool,
    pub stale_reason: Option<String>,
    pub description_source: Option<String>,
    pub sources: String,
}

/// A candidate rejected by the security gate, with the reason.
#[derive(Debug, Clone)]
pub struct Rejection {
    /// Provisional skill name (or cluster fingerprint) for identification.
    pub candidate: String,
    pub reason: String,
}

/// Slugify text into a valid skill-name fragment: lowercase ASCII
/// alphanumerics joined by single hyphens.
pub fn slugify(text: &str) -> String {
    let mut slug = String::new();
    let mut last_was_hyphen = true; // suppresses a leading hyphen
    for c in text.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
            last_was_hyphen = false;
        } else if !last_was_hyphen {
            slug.push('-');
            last_was_hyphen = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.len() > MAX_NAME_LEN {
        slug.truncate(MAX_NAME_LEN);
        while slug.ends_with('-') {
            slug.pop();
        }
    }
    slug
}

/// Is `name` a valid skill name (and directory name)?
pub fn is_valid_skill_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= MAX_NAME_LEN
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !name.starts_with('-')
        && !name.ends_with('-')
}

/// Count occurrences of each item; deterministic ordering by
/// (-count, item).
fn ranked_counts<'a, I>(items: I) -> Vec<(String, usize)>
where
    I: Iterator<Item = &'a str>,
{
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for item in items {
        *counts.entry(item).or_insert(0) += 1;
    }
    let mut ranked: Vec<(String, usize)> = counts
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    ranked
}

/// The imperative core phrase of a cluster: the most frequent sanitized,
/// prefix-stripped commit subject among members.
fn imperative_phrase(members: &[&Commit]) -> String {
    let phrases: Vec<String> = members
        .iter()
        .map(|c| {
            crate::classify::strip_prefix(&crate::sanitize::sanitize_subject(&c.subject))
                .trim_end_matches('.')
                .to_string()
        })
        .collect();
    let refs: Vec<&str> = phrases.iter().map(|s| s.as_str()).collect();
    ranked_counts(refs.into_iter())
        .into_iter()
        .next()
        .map(|(p, _)| p)
        .unwrap_or_else(|| "recurring change".to_string())
}

/// Strip `⟨...⟩` placeholders before scanning for real identifier tokens.
fn strip_placeholders(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_placeholder = false;
    for c in text.chars() {
        if c == '⟨' {
            in_placeholder = true;
            out.push(' ');
        } else if c == '⟩' {
            in_placeholder = false;
            out.push(' ');
        } else if !in_placeholder {
            out.push(c);
        }
    }
    out
}

/// Identifier-like tokens from normalized lines, most frequent first.
fn top_identifiers(patterns: &[&CommitPattern], limit: usize) -> Vec<String> {
    let mut tokens: Vec<String> = Vec::new();
    for pattern in patterns {
        for line in &pattern.lines {
            let clean = strip_placeholders(&line.text);
            for token in clean.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
                if token.chars().count() >= 3
                    && token.chars().any(|c| c.is_ascii_alphabetic())
                    && !token.starts_with(|c: char| c.is_ascii_digit())
                {
                    tokens.push(token.to_string());
                }
            }
        }
    }
    let refs: Vec<&str> = tokens.iter().map(|s| s.as_str()).collect();
    ranked_counts(refs.into_iter())
        .into_iter()
        .take(limit)
        .map(|(t, _)| t)
        .collect()
}

/// The dominant path glob of a cluster: the most frequent directory,
/// rendered as `dir/**`; a bare filename when files live at the root.
fn top_path_glob(patterns: &[&CommitPattern]) -> Option<String> {
    let mut dirs: Vec<String> = Vec::new();
    let mut files: Vec<String> = Vec::new();
    for pattern in patterns {
        for line in &pattern.lines {
            files.push(line.path.clone());
            if let Some(idx) = line.path.rfind('/') {
                dirs.push(line.path[..idx].to_string());
            }
        }
    }
    if !dirs.is_empty() {
        let refs: Vec<&str> = dirs.iter().map(|s| s.as_str()).collect();
        let top = ranked_counts(refs.into_iter()).into_iter().next()?.0;
        return Some(format!("{}/**", crate::sanitize::strip_controls(&top)));
    }
    if !files.is_empty() {
        let refs: Vec<&str> = files.iter().map(|s| s.as_str()).collect();
        return ranked_counts(refs.into_iter())
            .into_iter()
            .next()
            .map(|(f, _)| crate::sanitize::strip_controls(&f));
    }
    None
}

/// Representative normalized lines of a cluster: most frequent
/// (sign + text) keys across members, rendered with their sign.
fn representative_lines(patterns: &[&CommitPattern], limit: usize) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    for pattern in patterns {
        for line in &pattern.lines {
            keys.push(line.key());
        }
    }
    let refs: Vec<&str> = keys.iter().map(|s| s.as_str()).collect();
    ranked_counts(refs.into_iter())
        .into_iter()
        .take(limit)
        .map(|(k, _)| {
            let sign = k.chars().next().unwrap_or('+');
            let text = &k[sign.len_utf8()..];
            format!("{sign} {text}")
        })
        .collect()
}

fn yaml_plain_safe(text: &str) -> bool {
    if text.is_empty()
        || text.starts_with(char::is_whitespace)
        || text.ends_with(char::is_whitespace)
        || text
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
        || text.contains(": ")
        || text.contains(":\t")
        || text.contains(" #")
        || text.contains("\t#")
        || text.ends_with(':')
    {
        return false;
    }
    let first = text.chars().next().unwrap();
    !matches!(
        first,
        '!' | '&'
            | '*'
            | '{'
            | '}'
            | '['
            | ']'
            | ','
            | '#'
            | '|'
            | '>'
            | '@'
            | '%'
            | '"'
            | '\''
            | '`'
            | '-'
            | '?'
            | ':'
    )
}

fn yaml_double_quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('"');
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c if c.is_control() => {
                let value = c as u32;
                if value <= 0xff {
                    out.push_str(&format!("\\x{value:02x}"));
                } else if value <= 0xffff {
                    out.push_str(&format!("\\u{value:04x}"));
                } else {
                    out.push_str(&format!("\\U{value:08x}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

#[doc(hidden)]
pub fn yaml_scalar(text: &str) -> String {
    if yaml_plain_safe(text) {
        text.to_string()
    } else {
        yaml_double_quote(text)
    }
}

fn parse_hex(chars: &mut std::str::Chars<'_>, len: usize) -> Option<u32> {
    let mut value = 0u32;
    for _ in 0..len {
        value = value.checked_mul(16)? + chars.next()?.to_digit(16)?;
    }
    Some(value)
}

#[doc(hidden)]
pub fn parse_yaml_scalar_literal(literal: &str) -> Option<String> {
    if !literal.starts_with('"') {
        return yaml_plain_safe(literal).then(|| literal.to_string());
    }
    let mut chars = literal.chars();
    chars.next();
    let mut out = String::new();
    loop {
        match chars.next()? {
            '"' => {
                return if chars.next().is_none() {
                    Some(out)
                } else {
                    None
                };
            }
            '\\' => {
                let escaped = match chars.next()? {
                    '"' => '"',
                    '\\' => '\\',
                    '/' => '/',
                    'n' => '\n',
                    'r' => '\r',
                    't' => '\t',
                    'b' => '\u{8}',
                    'f' => '\u{c}',
                    'x' => char::from_u32(parse_hex(&mut chars, 2)?)?,
                    'u' => char::from_u32(parse_hex(&mut chars, 4)?)?,
                    'U' => char::from_u32(parse_hex(&mut chars, 8)?)?,
                    _ => return None,
                };
                out.push(escaped);
            }
            c => out.push(c),
        }
    }
}

/// Truncate a string to at most `max` characters, on a char boundary.
fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max - 1).collect();
    out.push('…');
    out
}

/// Build the pushy, third-person description (spec §2 emit).
fn build_description(
    category: Category,
    phrase: &str,
    identifiers: &[String],
    glob: Option<&str>,
) -> String {
    let verb = category.third_person_verb();
    // Avoid "Implements Add ..." / "Fixes Fix ..." doubling when the
    // imperative phrase already starts with the category's verb.
    let display_phrase = match category {
        Category::Feat if phrase.to_lowercase().starts_with("add ") => &phrase[4..],
        Category::Fix if phrase.to_lowercase().starts_with("fix ") => &phrase[4..],
        _ => phrase,
    };
    let mut desc = format!("{verb} {display_phrase}");
    if let Some(g) = glob {
        desc.push_str(&format!(" in files matching `{g}`"));
    }
    desc.push_str(". Use this skill whenever");
    if !identifiers.is_empty() {
        desc.push_str(&format!(
            " working with {}",
            identifiers
                .iter()
                .take(3)
                .map(|i| format!("`{i}`"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if let Some(g) = glob {
        desc.push_str(&format!(" or editing paths under `{g}`"));
    }
    desc.push_str(&format!(", or when a change involves: {phrase}."));
    truncate_chars(&desc, MAX_DESCRIPTION_LEN)
}

/// A draft skill before name-uniqueness resolution.
struct Draft {
    base_name: String,
    description: String,
    body: String,
    support: usize,
    last_verified: String,
    last_ts: i64,
    paths: BTreeSet<String>,
    category: Category,
}

/// Build one draft from a candidate cluster.
fn build_draft(
    cluster: &Cluster,
    commits: &[Commit],
    patterns_by_commit: &BTreeMap<usize, &CommitPattern>,
    full_source_ids: bool,
    diff_mode: DiffMode,
) -> Draft {
    let members: Vec<&Commit> = cluster.members.iter().map(|&i| &commits[i]).collect();
    let patterns: Vec<&CommitPattern> = cluster
        .members
        .iter()
        .filter_map(|i| patterns_by_commit.get(i).copied())
        .collect();
    let category = members
        .first()
        .map(|c| c.category)
        .unwrap_or(Category::Other);
    let phrase = imperative_phrase(&members);
    let identifiers = top_identifiers(&patterns, 5);
    let glob = top_path_glob(&patterns);
    let description = build_description(category, &phrase, &identifiers, glob.as_deref());
    let rep_lines = representative_lines(&patterns, 8);
    let support = cluster.support();
    let last_ts = members.iter().map(|c| c.timestamp).max().unwrap_or(0);
    let last_verified = date_from_unix(last_ts);
    let paths: BTreeSet<String> = patterns
        .iter()
        .flat_map(|p| p.lines.iter().map(|l| l.path.clone()))
        .collect();

    // Skill name: slug of the imperative phrase; fall back to the top
    // identifier, then to a fingerprint-derived name.
    let mut base_name = slugify(&phrase);
    if base_name.len() < 3 {
        if let Some(id) = identifiers.first() {
            base_name = slugify(id);
        }
    }
    if base_name.len() < 3 {
        let fp = cluster.representative.iter().next().copied().unwrap_or(0);
        base_name = format!("pattern-{fp:08x}");
    }

    // Body (frontmatter excluded), capped at MAX_BODY_LINES lines.
    let title = {
        let mut chars = phrase.chars();
        match chars.next() {
            Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
            None => "Recurring change".to_string(),
        }
    };
    let mut body_lines: Vec<String> = Vec::new();
    body_lines.push(format!("# {title}"));
    body_lines.push(String::new());
    let legend = match diff_mode {
        DiffMode::Line => {
            "Literals are normalized: `⟨S⟩` = string, `⟨N⟩` = number, `⟨R⟩` = redacted secret."
        }
        DiffMode::Ast => {
            "Structural AST diff; normalized: `⟨S⟩` = string, `⟨N⟩` = number, `⟨I0⟩` = identifier, `⟨R⟩` = redacted secret."
        }
    };
    body_lines.push(format!(
        "Mined by Toishi from {support} verified human commits (category: {}). {legend}",
        category.label()
    ));
    body_lines.push(String::new());
    body_lines.push("## Pattern".to_string());
    body_lines.push(String::new());
    body_lines.push(format!("- Support: {support} commits"));
    body_lines.push(format!("- Last verified: {last_verified}"));
    body_lines.push("- Representative normalized change:".to_string());
    body_lines.push(String::new());
    body_lines.push("```diff".to_string());
    for line in &rep_lines {
        body_lines.push(line.clone());
    }
    body_lines.push("```".to_string());
    body_lines.push(String::new());
    body_lines.push("## Trigger hints".to_string());
    body_lines.push(String::new());
    if !identifiers.is_empty() {
        body_lines.push(format!("- Identifiers: {}", identifiers.join(", ")));
    }
    if let Some(g) = &glob {
        body_lines.push(format!("- Paths: `{g}`"));
    }
    body_lines.push(String::new());
    body_lines.push("## Source commits".to_string());
    body_lines.push(String::new());
    // Newest first; hash breaks ties deterministically.
    let mut sources: Vec<&Commit> = members.clone();
    sources.sort_by(|a, b| {
        b.timestamp
            .cmp(&a.timestamp)
            .then_with(|| a.hash.cmp(&b.hash))
    });
    let shown = sources.len().min(6);
    for commit in sources.iter().take(shown) {
        let hash = if full_source_ids {
            commit.hash.as_str()
        } else {
            &commit.hash[..commit
                .hash
                .char_indices()
                .nth(7)
                .map_or(commit.hash.len(), |(i, _)| i)]
        };
        let subject =
            crate::classify::strip_prefix(&crate::sanitize::sanitize_subject(&commit.subject));
        body_lines.push(format!("- `{hash}` {subject}"));
    }
    if sources.len() > shown {
        body_lines.push(format!("- … and {} more", sources.len() - shown));
    }
    while body_lines.len() > MAX_BODY_LINES {
        body_lines.remove(body_lines.len() - 2);
    }

    Draft {
        base_name,
        description,
        body: body_lines.join("\n") + "\n",
        support,
        last_verified,
        last_ts,
        paths,
        category,
    }
}

/// Run the security gate over a draft and its source material. Returns the
/// rejection reason if the gate fires.
fn gate_check(
    draft: &Draft,
    cluster: &Cluster,
    commits: &[Commit],
    patterns_by_commit: &BTreeMap<usize, &CommitPattern>,
) -> Option<String> {
    let mut texts: Vec<String> = vec![draft.description.clone(), draft.body.clone()];
    for &i in &cluster.members {
        texts.push(crate::sanitize::sanitize_subject(&commits[i].subject));
        if let Some(p) = patterns_by_commit.get(&i) {
            for line in &p.lines {
                texts.push(line.text.clone());
            }
        }
    }
    for text in &texts {
        if let Some(phrase) = crate::sanitize::blocklist_hit(text) {
            return Some(format!(
                "blocklist match: instruction-override phrase '{phrase}'"
            ));
        }
    }
    let _ = draft.category;
    None
}

fn render_skill(name: &str, draft: &Draft) -> String {
    format!(
        "---\nname: {}\ndescription: {}\n---\n\n{}",
        name,
        yaml_scalar(&draft.description),
        draft.body
    )
}

pub fn replay_skill(
    name: &str,
    cluster: &Cluster,
    commits: &[Commit],
    patterns: &[CommitPattern],
    full_source_ids: bool,
    diff_mode: DiffMode,
) -> Result<String, String> {
    let patterns_by_commit = patterns.iter().map(|p| (p.commit_index, p)).collect();
    let draft = build_draft(
        cluster,
        commits,
        &patterns_by_commit,
        full_source_ids,
        diff_mode,
    );
    if let Some(reason) = gate_check(&draft, cluster, commits, &patterns_by_commit) {
        return Err(reason);
    }
    Ok(render_skill(name, &draft))
}

/// Build all skills from candidate clusters, applying the gate and
/// resolving name collisions deterministically.
pub fn build_skills(
    candidate_clusters: &[Cluster],
    commits: &[Commit],
    patterns: &[CommitPattern],
    full_source_ids: bool,
) -> (Vec<SkillFile>, Vec<Rejection>) {
    build_skills_with_mode(
        candidate_clusters,
        commits,
        patterns,
        full_source_ids,
        DiffMode::Line,
    )
}

/// Build all skills from candidate clusters using the specified [`DiffMode`].
pub fn build_skills_with_mode(
    candidate_clusters: &[Cluster],
    commits: &[Commit],
    patterns: &[CommitPattern],
    full_source_ids: bool,
    diff_mode: DiffMode,
) -> (Vec<SkillFile>, Vec<Rejection>) {
    let patterns_by_commit: BTreeMap<usize, &CommitPattern> =
        patterns.iter().map(|p| (p.commit_index, p)).collect();
    let mut skills: Vec<SkillFile> = Vec::new();
    let mut rejections: Vec<Rejection> = Vec::new();
    let mut used_names: Vec<String> = Vec::new();

    for cluster in candidate_clusters {
        let draft = build_draft(
            cluster,
            commits,
            &patterns_by_commit,
            full_source_ids,
            diff_mode,
        );
        if let Some(reason) = gate_check(&draft, cluster, commits, &patterns_by_commit) {
            rejections.push(Rejection {
                candidate: draft.base_name.clone(),
                reason,
            });
            continue;
        }
        // Resolve name collisions with -2, -3, ... suffixes.
        let mut name = draft.base_name.clone();
        let mut n = 2;
        while used_names.contains(&name) {
            let suffix = format!("-{n}");
            let keep = MAX_NAME_LEN - suffix.len();
            let base: String = draft.base_name.chars().take(keep).collect();
            name = format!("{}{}", base.trim_end_matches('-'), suffix);
            n += 1;
        }
        used_names.push(name.clone());

        let confidence = initial_confidence(draft.support);
        let content = render_skill(&name, &draft);
        let mut ids: Vec<_> = cluster
            .members
            .iter()
            .map(|&i| commits[i].hash.as_str())
            .collect();
        ids.sort_unstable();
        let header = sources_header(full_source_ids, diff_mode);
        let sources = format!("{header}\n{}\n", ids.join("\n"));
        skills.push(SkillFile {
            name,
            content,
            confidence,
            stability: confidence,
            last_verified: draft.last_verified.clone(),
            last_ts: draft.last_ts,
            paths: draft.paths.clone(),
            stale: false,
            stale_reason: None,
            description_source: None,
            sources,
        });
    }
    (skills, rejections)
}

/// Apply event-driven staleness and repo-relative inactivity rules to built skills.
pub fn apply_staleness(
    skills: &mut [SkillFile],
    dep_bumps: &[crate::staleness::DepBump],
    repo_head_ts: i64,
    stale_days: u64,
) {
    for skill in skills.iter_mut() {
        let status = crate::staleness::evaluate_staleness(
            skill.confidence,
            skill.last_ts,
            &skill.paths,
            dep_bumps,
            repo_head_ts,
            stale_days,
        );
        skill.stale = status.stale;
        skill.stale_reason = status.reason;
        skill.confidence = status.adjusted_confidence;
    }
}

/// Format a float with exactly three decimals (deterministic).
fn fmt3(x: f64) -> String {
    format!("{x:.3}")
}

/// One registry.jsonl line for a skill.
pub fn registry_line(skill: &SkillFile) -> String {
    let mut line = format!(
        "{{\"skill\":\"{}\",\"confidence\":{},\"last_verified\":\"{}\",\"stability\":{},\"usage_count\":0,\"success_rate\":{},\"stale\":{}",
        json_escape(&skill.name),
        fmt3(skill.confidence),
        json_escape(&skill.last_verified),
        fmt3(skill.stability),
        fmt3(0.0),
        skill.stale,
    );
    if let Some(reason) = &skill.stale_reason {
        line.push_str(&format!(",\"stale_reason\":\"{}\"", json_escape(reason)));
    }
    if let Some(src) = &skill.description_source {
        line.push_str(&format!(",\"description_source\":\"{}\"", json_escape(src)));
    }
    line.push('}');
    line
}

/// One rejected.jsonl line for a gate rejection.
pub fn rejection_line(rejection: &Rejection) -> String {
    format!(
        "{{\"candidate\":\"{}\",\"reason\":\"{}\"}}",
        json_escape(&rejection.candidate),
        json_escape(&rejection.reason),
    )
}

/// A filesystem object moved aside during output replacement. Keeping the
/// original path beside its backup lets a failed commit restore byte-for-byte
/// what the previous run had, in reverse order.
struct BackupEntry {
    original: PathBuf,
    backup: PathBuf,
}

/// Commit progress used for rollback. All generated content is complete in
/// the staging directory before any of these paths are mutated.
#[derive(Default)]
struct OutputCommitState {
    backups: Vec<BackupEntry>,
    installed_files: Vec<PathBuf>,
    created_dirs: Vec<PathBuf>,
}

fn remove_path_best_effort(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_dir() => {
            fs::remove_dir_all(path).map_err(|e| format!("cannot remove {}: {e}", path.display()))
        }
        Ok(_) => {
            fs::remove_file(path).map_err(|e| format!("cannot remove {}: {e}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("cannot inspect {}: {e}", path.display())),
    }
}

impl OutputCommitState {
    /// Undo a partially committed replacement. This is best-effort because
    /// rollback itself can encounter filesystem errors; every failure is
    /// reported and the work directory is retained in that case so the backup
    /// objects are not discarded.
    fn rollback(&mut self) -> Vec<String> {
        let mut errors = Vec::new();
        for path in self.installed_files.iter().rev() {
            if let Err(e) = remove_path_best_effort(path) {
                errors.push(e);
            }
        }
        for entry in self.backups.iter().rev() {
            if entry.original.exists() || fs::symlink_metadata(&entry.original).is_ok() {
                if let Err(e) = remove_path_best_effort(&entry.original) {
                    errors.push(e);
                    continue;
                }
            }
            if let Err(e) = fs::rename(&entry.backup, &entry.original) {
                errors.push(format!(
                    "cannot restore {} from {}: {e}",
                    entry.original.display(),
                    entry.backup.display()
                ));
            }
        }
        for path in self.created_dirs.iter().rev() {
            match fs::remove_dir_all(path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => errors.push(format!("cannot remove {}: {e}", path.display())),
            }
        }
        errors
    }
}

/// Create a private work directory. The sibling location is preferred because
/// it keeps transient state outside the output tree; if that location is not
/// writable, the fallback is a hidden entry inside the canonical output
/// directory. Both locations are on the output filesystem in ordinary use, so
/// renames do not become copies.
fn create_output_work_dir(out_dir: &Path) -> Result<PathBuf, String> {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let canonical_out = fs::canonicalize(out_dir)
        .map_err(|e| format!("cannot inspect output dir {}: {e}", out_dir.display()))?;
    let parent = canonical_out
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut errors = Vec::new();
    for base in [parent, canonical_out.as_path()] {
        for _ in 0..100 {
            let sequence = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let candidate = base.join(format!(".toishi-write-{}-{sequence}", std::process::id()));
            match fs::create_dir(&candidate) {
                Ok(()) => return Ok(candidate),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    errors.push(format!("{}: {e}", candidate.display()));
                    break;
                }
            }
        }
    }
    let detail = if errors.is_empty() {
        "too many collisions".to_string()
    } else {
        errors.join("; ")
    };
    Err(format!(
        "cannot create output staging dir beside or inside {}: {detail}",
        out_dir.display()
    ))
}

/// Check a path that must be replaceable by a regular output file. This is
/// not a write permission proof; it only catches shape errors that can be
/// known before any output is mutated.
fn preflight_replaceable_file(path: &Path, error_label: &str) -> Result<(), String> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => {
            Err(format!("{error_label}: {} is a directory", path.display()))
        }
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("cannot inspect {}: {e}", path.display())),
    }
}

/// Detect failures that are knowable before the commit phase. Most importantly
/// this preserves the historical failure when a generated file path is blocked
/// by a directory, but now it does so before any previous output is touched.
fn preflight_output_paths(
    out_dir: &Path,
    sorted: &[&SkillFile],
    rejections: &[Rejection],
) -> Result<(), String> {
    for skill in sorted {
        let dir = out_dir.join(&skill.name);
        match fs::metadata(&dir) {
            Ok(metadata) if !metadata.is_dir() => {
                return Err(format!(
                    "cannot create skill dir {}: not a directory",
                    dir.display()
                ))
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot inspect skill dir {}: {e}", dir.display())),
        }
        preflight_replaceable_file(
            &dir.join("SKILL.md"),
            &format!("cannot write SKILL.md for {}", skill.name),
        )?;
        preflight_replaceable_file(
            &dir.join(SOURCES_FILE),
            &format!("cannot write {SOURCES_FILE} for {}", skill.name),
        )?;
    }
    preflight_replaceable_file(
        &out_dir.join("registry.jsonl"),
        "cannot write registry.jsonl",
    )?;
    let rejected_label = if rejections.is_empty() {
        "cannot remove rejected.jsonl"
    } else {
        "cannot write rejected.jsonl"
    };
    preflight_replaceable_file(&out_dir.join("rejected.jsonl"), rejected_label)?;
    Ok(())
}

/// Write every generated byte into the staging tree. Nothing under `out_dir`
/// is mutated in this phase, so ordinary write failures leave the previous
/// output exactly as it was.
fn stage_new_outputs(
    work_dir: &Path,
    sorted: &[&SkillFile],
    rejections: &[Rejection],
) -> Result<PathBuf, String> {
    let stage = work_dir.join("stage");
    let staged_skills = stage.join("skills");
    fs::create_dir_all(&staged_skills).map_err(|e| {
        format!(
            "cannot create output staging dir {}: {e}",
            staged_skills.display()
        )
    })?;
    for skill in sorted {
        let dir = staged_skills.join(&skill.name);
        fs::create_dir_all(&dir)
            .map_err(|e| format!("cannot create staging skill dir {}: {e}", dir.display()))?;
        fs::write(dir.join("SKILL.md"), &skill.content)
            .map_err(|e| format!("cannot write SKILL.md for {}: {e}", skill.name))?;
        fs::write(dir.join(SOURCES_FILE), &skill.sources)
            .map_err(|e| format!("cannot write {SOURCES_FILE} for {}: {e}", skill.name))?;
    }

    let mut registry = String::new();
    for skill in sorted {
        registry.push_str(&registry_line(skill));
        registry.push('\n');
    }
    fs::write(stage.join("registry.jsonl"), registry)
        .map_err(|e| format!("cannot write registry.jsonl: {e}"))?;
    if !rejections.is_empty() {
        let mut rejected = String::new();
        for rejection in rejections {
            rejected.push_str(&rejection_line(rejection));
            rejected.push('\n');
        }
        fs::write(stage.join("rejected.jsonl"), rejected)
            .map_err(|e| format!("cannot write rejected.jsonl: {e}"))?;
    }
    Ok(stage)
}

/// Move an existing filesystem object into the backup tree. Missing objects
/// are normal (for example, a first write) and are simply not backed up.
fn move_existing_to_backup(
    original: &Path,
    backup: &Path,
    expect_dir: bool,
    state: &mut OutputCommitState,
) -> Result<(), String> {
    match fs::symlink_metadata(original) {
        Ok(metadata) => {
            let is_dir = metadata.file_type().is_dir();
            if is_dir != expect_dir {
                let expectation = if expect_dir { "directory" } else { "file" };
                return Err(format!(
                    "cannot replace {}: expected a {expectation}",
                    original.display()
                ));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("cannot inspect {}: {e}", original.display())),
    }
    if let Some(parent) = backup.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create output backup dir {}: {e}", parent.display()))?;
    }
    fs::rename(original, backup).map_err(|e| {
        format!(
            "cannot move existing output {} aside: {e}",
            original.display()
        )
    })?;
    state.backups.push(BackupEntry {
        original: original.to_path_buf(),
        backup: backup.to_path_buf(),
    });
    Ok(())
}

fn install_staged_file(
    staged: &Path,
    target: &Path,
    label: &str,
    state: &mut OutputCommitState,
) -> Result<(), String> {
    fs::rename(staged, target).map_err(|e| format!("{label}: {e}"))?;
    state.installed_files.push(target.to_path_buf());
    Ok(())
}

/// Replace the managed output objects after every generated byte has been
/// staged. Existing objects are first moved aside rather than deleted; on any
/// error, the caller rolls back the partial commit from those backups.
fn commit_staged_outputs(
    out_dir: &Path,
    work_dir: &Path,
    stage: &Path,
    sorted: &[&SkillFile],
    rejections: &[Rejection],
    stale_dirs: &[PathBuf],
    state: &mut OutputCommitState,
) -> Result<(), String> {
    let backup = work_dir.join("backup");

    move_existing_to_backup(
        &out_dir.join("registry.jsonl"),
        &backup.join("root/registry.jsonl"),
        false,
        state,
    )?;
    move_existing_to_backup(
        &out_dir.join("rejected.jsonl"),
        &backup.join("root/rejected.jsonl"),
        false,
        state,
    )?;

    for (index, dir) in stale_dirs.iter().enumerate() {
        move_existing_to_backup(
            dir,
            &backup.join("stale").join(index.to_string()),
            true,
            state,
        )?;
    }

    for (index, skill) in sorted.iter().enumerate() {
        let dir = out_dir.join(&skill.name);
        match fs::metadata(&dir) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(format!(
                    "cannot create skill dir {}: not a directory",
                    dir.display()
                ))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir_all(&dir)
                    .map_err(|e| format!("cannot create skill dir {}: {e}", dir.display()))?;
                state.created_dirs.push(dir.clone());
            }
            Err(e) => return Err(format!("cannot inspect skill dir {}: {e}", dir.display())),
        }

        let skill_backup = backup.join("skills").join(index.to_string());
        move_existing_to_backup(
            &dir.join("SKILL.md"),
            &skill_backup.join("SKILL.md"),
            false,
            state,
        )?;
        move_existing_to_backup(
            &dir.join(SOURCES_FILE),
            &skill_backup.join(SOURCES_FILE),
            false,
            state,
        )?;
    }

    for skill in sorted.iter() {
        let staged_dir = stage.join("skills").join(&skill.name);
        let dir = out_dir.join(&skill.name);
        install_staged_file(
            &staged_dir.join("SKILL.md"),
            &dir.join("SKILL.md"),
            &format!("cannot write SKILL.md for {}", skill.name),
            state,
        )?;
        install_staged_file(
            &staged_dir.join(SOURCES_FILE),
            &dir.join(SOURCES_FILE),
            &format!("cannot write {SOURCES_FILE} for {}", skill.name),
            state,
        )?;
    }

    install_staged_file(
        &stage.join("registry.jsonl"),
        &out_dir.join("registry.jsonl"),
        "cannot write registry.jsonl",
        state,
    )?;
    if !rejections.is_empty() {
        install_staged_file(
            &stage.join("rejected.jsonl"),
            &out_dir.join("rejected.jsonl"),
            "cannot write rejected.jsonl",
            state,
        )?;
    }
    Ok(())
}

/// Write skills, registry.jsonl, and rejected.jsonl into `out_dir`.
/// Skills are written in name order so the registry is sorted and stable.
///
/// The replacement is all-or-nothing with respect to ordinary write failures:
/// the complete new output is staged beside the output directory first, then
/// existing managed objects are moved aside and staged files are renamed into
/// place. If committing fails, the moved objects are restored before the error
/// is returned. Unrelated entries in `out_dir` remain untouched, as before.
pub fn write_outputs(
    out_dir: &Path,
    skills: &[SkillFile],
    rejections: &[Rejection],
) -> Result<(), String> {
    fs::create_dir_all(out_dir)
        .map_err(|e| format!("cannot create output dir {}: {e}", out_dir.display()))?;
    let mut sorted: Vec<&SkillFile> = skills.iter().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));

    let current_names: BTreeSet<&str> = sorted.iter().map(|skill| skill.name.as_str()).collect();
    let mut stale_dirs = Vec::new();
    for entry in fs::read_dir(out_dir)
        .map_err(|e| format!("cannot read output dir {}: {e}", out_dir.display()))?
    {
        let entry =
            entry.map_err(|e| format!("cannot read output dir {}: {e}", out_dir.display()))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|e| format!("cannot inspect output entry {}: {e}", path.display()))?;
        if !file_type.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !is_valid_skill_name(name) || current_names.contains(name) {
            continue;
        }
        let mut has_toishi_marker = false;
        for child in fs::read_dir(&path)
            .map_err(|e| format!("cannot read skill dir {}: {e}", path.display()))?
        {
            let child =
                child.map_err(|e| format!("cannot read skill dir {}: {e}", path.display()))?;
            let child_name = child.file_name();
            if child_name.to_str() == Some("SKILL.md") || child_name.to_str() == Some(SOURCES_FILE)
            {
                has_toishi_marker = true;
                break;
            }
        }
        if has_toishi_marker {
            stale_dirs.push(path);
        }
    }
    stale_dirs.sort();

    preflight_output_paths(out_dir, &sorted, rejections)?;
    let work_dir = create_output_work_dir(out_dir)?;
    let stage = match stage_new_outputs(&work_dir, &sorted, rejections) {
        Ok(stage) => stage,
        Err(error) => {
            let _ = fs::remove_dir_all(&work_dir);
            return Err(error);
        }
    };

    let mut state = OutputCommitState::default();
    if let Err(error) = commit_staged_outputs(
        out_dir,
        &work_dir,
        &stage,
        &sorted,
        rejections,
        &stale_dirs,
        &mut state,
    ) {
        let rollback_errors = state.rollback();
        if rollback_errors.is_empty() {
            let _ = fs::remove_dir_all(&work_dir);
            return Err(error);
        }
        return Err(format!(
            "{error}; rollback incomplete (backup retained at {}): {}",
            work_dir.display(),
            rollback_errors.join("; ")
        ));
    }

    // Backup deletion is deliberately best-effort: the output is already
    // complete at this point, and a cleanup failure must not misreport a
    // successful replacement as a failed one. Normal cleanup leaves no trace.
    let _ = fs::remove_dir_all(&work_dir);
    Ok(())
}

/// A parsed registry.jsonl record (fields kept as strings for display).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryEntry {
    pub skill: String,
    pub confidence: String,
    pub last_verified: String,
    pub stability: String,
    pub usage_count: String,
    pub success_rate: String,
    pub stale: bool,
    pub stale_reason: Option<String>,
    pub description_source: Option<String>,
}

/// The byte index just after the opening quote of a `"key":"value"`
/// string field, using the registry extractor's established first-match rule.
fn string_field_start(line: &str, key: &str) -> Option<usize> {
    let needle = format!("\"{key}\":");
    let start = line.find(&needle)? + needle.len();
    let rest = line[start..].trim_start_matches(|c| c == ' ' || c == '\t');
    if !rest.starts_with('"') {
        return None;
    }
    Some(line.len() - rest.len() + 1)
}

fn hex4_chars(chars: &mut std::str::Chars<'_>) -> Option<u32> {
    let mut cp = 0;
    for _ in 0..4 {
        cp = cp * 16 + chars.next()?.to_digit(16)?;
    }
    Some(cp)
}

fn decode_unicode_escape(chars: &mut std::str::Chars<'_>) -> Option<char> {
    let cp = hex4_chars(chars)?;
    let decoded = if (0xd800..=0xdbff).contains(&cp) {
        if chars.next()? != '\\' || chars.next()? != 'u' {
            return None;
        }
        let low = hex4_chars(chars)?;
        if !(0xdc00..=0xdfff).contains(&low) {
            return None;
        }
        let combined = 0x10000 + ((cp - 0xd800) << 10) + (low - 0xdc00);
        char::from_u32(combined)?
    } else {
        char::from_u32(cp)?
    };
    Some(decoded)
}

/// Extract a `"key":"value"` string field from a JSON object line.
fn extract_string(line: &str, key: &str) -> Option<String> {
    let start = string_field_start(line, key)?;
    let rest = &line[start..];
    let mut out = String::new();
    let mut chars = rest.chars();
    loop {
        match chars.next()? {
            '"' => break,
            '\\' => match chars.next()? {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                '/' => out.push('/'),
                'b' => out.push('\u{8}'),
                'f' => out.push('\u{c}'),
                'n' => out.push('\n'),
                't' => out.push('\t'),
                'r' => out.push('\r'),
                'u' => out.push(decode_unicode_escape(&mut chars)?),
                other => out.push(other),
            },
            c => out.push(c),
        }
    }
    Some(out)
}

fn push_display_char<W: std::io::Write>(
    c: char,
    out: &mut W,
    buf: &mut [u8; 8192],
    used: &mut usize,
) -> std::io::Result<()> {
    if crate::sanitize::is_dropped_control(c) {
        return Ok(());
    }
    let mut encoded = [0u8; 4];
    let encoded = c.encode_utf8(&mut encoded).as_bytes();
    if *used + encoded.len() > buf.len() {
        out.write_all(&buf[..*used])?;
        *used = 0;
    }
    buf[*used..*used + encoded.len()].copy_from_slice(encoded);
    *used += encoded.len();
    Ok(())
}

fn invalid_registry_string() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid registry string")
}

/// Decode one JSON string body directly to the writer, applying the same
/// display-boundary control stripping as display_safe without materializing
/// either the faithful value or its display copy.
fn write_json_string_display<W: std::io::Write>(body: &str, out: &mut W) -> std::io::Result<()> {
    let mut chars = body.chars();
    let mut buf = [0u8; 8192];
    let mut used = 0usize;
    loop {
        let c = match chars.next().ok_or_else(|| invalid_registry_string())? {
            '"' => break,
            '\\' => match chars.next().ok_or_else(|| invalid_registry_string())? {
                '"' => '"',
                '\\' => '\\',
                '/' => '/',
                'b' => '\u{8}',
                'f' => '\u{c}',
                'n' => '\n',
                't' => '\t',
                'r' => '\r',
                'u' => {
                    decode_unicode_escape(&mut chars).ok_or_else(|| invalid_registry_string())?
                }
                other => other,
            },
            c => c,
        };
        push_display_char(c, out, &mut buf, &mut used)?;
    }
    out.write_all(&buf[..used])
}

/// Write one already contract-valid registry line in exactly the list
/// display form. Large string values (notably stale_reason) are decoded
/// straight to `out` rather than being copied into an intermediate
/// RegistryEntry.
pub fn write_registry_display_row<W: std::io::Write>(
    line: &str,
    skill: &str,
    out: &mut W,
) -> std::io::Result<()> {
    let confidence = valid_ratio(extract_number(line, "confidence").unwrap_or_default());
    let last_verified = extract_string(line, "last_verified").unwrap_or_default();
    let stability = valid_ratio(extract_number(line, "stability").unwrap_or_default());
    let usage_count = valid_count(extract_number(line, "usage_count").unwrap_or_default());
    let success_rate = valid_ratio(extract_number(line, "success_rate").unwrap_or_default());
    let stale = extract_bool(line, "stale").unwrap_or(false);
    let status = if stale { "stale" } else { "fresh" };
    writeln!(
        out,
        "{:<40} {:>10} {:>12} {:>9} {:>6} {:>8} {:>7}",
        crate::sanitize::strip_controls(skill),
        confidence,
        crate::sanitize::strip_controls(&last_verified),
        stability,
        usage_count,
        success_rate,
        status
    )?;
    if let Some(start) = string_field_start(line, "stale_reason") {
        write!(out, "    stale reason: ")?;
        write_json_string_display(&line[start..], out)?;
        writeln!(out)?;
    }
    Ok(())
}

/// Extract a `"key":number` field from a JSON object line, verbatim.
fn extract_number(line: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":");
    let start = line.find(&needle)? + needle.len();
    let rest = &line[start..];
    let end = rest.find([',', '}']).unwrap_or(rest.len());
    Some(rest[..end].trim().to_string())
}

/// Extract a `"key":bool` field from a JSON object line. The token must
/// be exactly `true` or `false`, terminated by a delimiter (`,`, `}`,
/// whitespace, or end of line): a longer token that merely starts with
/// one of them (`truex`) is not a value of the field and is treated as
/// absent, the same rule the numeric validators apply.
fn extract_bool(line: &str, key: &str) -> Option<bool> {
    let needle = format!("\"{key}\":");
    let start = line.find(&needle)? + needle.len();
    let rest = line[start..].trim_start();
    let terminated =
        |tail: &str| tail.is_empty() || tail.starts_with([',', '}', ' ', '\t', '\r', '\n']);
    if let Some(tail) = rest.strip_prefix("true") {
        if terminated(tail) {
            return Some(true);
        }
    }
    if let Some(tail) = rest.strip_prefix("false") {
        if terminated(tail) {
            return Some(false);
        }
    }
    None
}

/// A ratio field (confidence / stability / success_rate) holds a value
/// only when the saved token is a finite number in [0, 1]. Anything else
/// (negative, above 1, NaN/inf, non-numeric junk, a quoted string) cannot
/// be a value of the field, so it is treated as absent — the same default
/// as a missing field — instead of being displayed as if it were data.
fn valid_ratio(raw: String) -> String {
    match raw.parse::<f64>() {
        Ok(v) if v.is_finite() && (0.0..=1.0).contains(&v) => raw,
        _ => String::new(),
    }
}

/// A count field (usage_count) holds a value only when the saved token is
/// a non-negative integer. Anything else is treated as absent, as above.
fn valid_count(raw: String) -> String {
    match raw.parse::<u64>() {
        Ok(_) => raw,
        _ => String::new(),
    }
}

/// Why a non-empty registry.jsonl line cannot be accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistryLineErrorKind {
    /// The line does not close as a syntactically valid JSON value.
    InvalidJson,
    /// The line is valid JSON, but its top-level value is not an object.
    NotObject,
    /// The object has no first `skill` member whose value is a string.
    MissingStringSkill,
}

/// A registry.jsonl parse failure. Parsing is all-or-nothing because the
/// registry is an index that `mine` can regenerate: accepting a partial
/// entry would display corrupted data as if it were a normal skill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryParseError {
    pub line: usize,
    pub kind: RegistryLineErrorKind,
}

impl std::fmt::Display for RegistryParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let reason = match self.kind {
            RegistryLineErrorKind::InvalidJson => "is not valid JSON",
            RegistryLineErrorKind::NotObject => "is not a JSON object",
            RegistryLineErrorKind::MissingStringSkill => "does not have a string \"skill\" field",
        };
        write!(f, "line {} {reason}", self.line)
    }
}

impl std::error::Error for RegistryParseError {}

#[derive(Debug, Clone, Copy)]
enum JsonObjectState {
    Key { allow_end: bool },
    Colon,
    CommaOrEnd,
}

#[derive(Debug, Clone, Copy)]
enum JsonArrayState {
    Value { allow_end: bool },
    CommaOrEnd,
}

#[derive(Debug)]
enum JsonFrame {
    Object {
        state: JsonObjectState,
        key: Option<String>,
        is_root: bool,
    },
    Array {
        state: JsonArrayState,
    },
}

/// A small iterative JSON reader used only to establish the registry's
/// minimum contract. It builds no value tree, so nesting depth is bounded
/// by the input rather than by the native call stack. Other registry
/// fields remain leniently extracted by the extract_* helpers above.
struct JsonLineReader<'a> {
    input: &'a str,
    pos: usize,
    stack: Vec<JsonFrame>,
    root_started: bool,
    root_is_object: bool,
    root_complete: bool,
    skill_seen: bool,
    skill: Option<String>,
}

impl<'a> JsonLineReader<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            input,
            pos: 0,
            stack: Vec::new(),
            root_started: false,
            root_is_object: false,
            root_complete: false,
            skill_seen: false,
            skill: None,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.input.as_bytes().get(self.pos).copied()
    }

    fn consume_byte(&mut self, byte: u8) -> bool {
        if self.peek() == Some(byte) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn skip_ws(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.pos += 1;
        }
    }

    fn hex4(&mut self) -> Result<u32, ()> {
        let mut cp = 0;
        for _ in 0..4 {
            let digit = match self.peek().ok_or(())? {
                b @ b'0'..=b'9' => (b - b'0') as u32,
                b @ b'a'..=b'f' => (b - b'a' + 10) as u32,
                b @ b'A'..=b'F' => (b - b'A' + 10) as u32,
                _ => return Err(()),
            };
            cp = cp * 16 + digit;
            self.pos += 1;
        }
        Ok(cp)
    }

    fn parse_string(&mut self, capture: bool) -> Result<String, ()> {
        if !self.consume_byte(b'"') {
            return Err(());
        }
        let mut out = String::new();
        loop {
            match self.peek().ok_or(())? {
                b'"' => {
                    self.pos += 1;
                    return Ok(out);
                }
                b'\\' => {
                    self.pos += 1;
                    match self.peek().ok_or(())? {
                        b'"' => {
                            if capture {
                                out.push('"');
                            }
                        }
                        b'\\' => {
                            if capture {
                                out.push('\\');
                            }
                        }
                        b'/' => {
                            if capture {
                                out.push('/');
                            }
                        }
                        b'b' => {
                            if capture {
                                out.push('\u{8}');
                            }
                        }
                        b'f' => {
                            if capture {
                                out.push('\u{c}');
                            }
                        }
                        b'n' => {
                            if capture {
                                out.push('\n');
                            }
                        }
                        b't' => {
                            if capture {
                                out.push('\t');
                            }
                        }
                        b'r' => {
                            if capture {
                                out.push('\r');
                            }
                        }
                        b'u' => {
                            self.pos += 1;
                            let cp = self.hex4()?;
                            let decoded = if (0xd800..=0xdbff).contains(&cp) {
                                if !self.consume_byte(b'\\') || !self.consume_byte(b'u') {
                                    return Err(());
                                }
                                let low = self.hex4()?;
                                if !(0xdc00..=0xdfff).contains(&low) {
                                    return Err(());
                                }
                                let combined = 0x10000 + ((cp - 0xd800) << 10) + (low - 0xdc00);
                                char::from_u32(combined).ok_or(())?
                            } else if (0xdc00..=0xdfff).contains(&cp) {
                                return Err(());
                            } else {
                                char::from_u32(cp).ok_or(())?
                            };
                            if capture {
                                out.push(decoded);
                            }
                            continue;
                        }
                        _ => return Err(()),
                    }
                    self.pos += 1;
                }
                0x00..=0x1f => return Err(()),
                _ => {
                    let c = self.input[self.pos..].chars().next().ok_or(())?;
                    if capture {
                        out.push(c);
                    }
                    self.pos += c.len_utf8();
                }
            }
        }
    }

    fn parse_number(&mut self) -> Result<(), ()> {
        self.consume_byte(b'-');
        if self.consume_byte(b'0') {
            // Leading zeroes are not part of JSON's number grammar.
        } else {
            match self.peek() {
                Some(b'1'..=b'9') => {
                    self.pos += 1;
                    while matches!(self.peek(), Some(b'0'..=b'9')) {
                        self.pos += 1;
                    }
                }
                _ => return Err(()),
            }
        }
        if self.consume_byte(b'.') {
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(());
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(());
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        Ok(())
    }

    fn consume_literal(&mut self, literal: &str) -> bool {
        if self.input[self.pos..].starts_with(literal) {
            self.pos += literal.len();
            true
        } else {
            false
        }
    }

    fn note_nested_value(&mut self, string: Option<String>) -> Result<(), ()> {
        let index = self.stack.len().checked_sub(1).ok_or(())?;
        let awaiting_object_value = matches!(
            self.stack.get(index),
            Some(JsonFrame::Object {
                state: JsonObjectState::Colon,
                ..
            })
        );
        let awaiting_array_value = matches!(
            self.stack.get(index),
            Some(JsonFrame::Array {
                state: JsonArrayState::Value { .. }
            })
        );

        if awaiting_object_value {
            let (is_root, is_skill_key) = match self.stack.get(index) {
                Some(JsonFrame::Object { key, is_root, .. }) => {
                    (*is_root, key.as_deref() == Some("skill"))
                }
                _ => (false, false),
            };
            if is_root && is_skill_key && !self.skill_seen {
                self.skill_seen = true;
                self.skill = string;
            }
            if let Some(JsonFrame::Object { state, .. }) = self.stack.get_mut(index) {
                *state = JsonObjectState::CommaOrEnd;
            }
            Ok(())
        } else if awaiting_array_value {
            if let Some(JsonFrame::Array { state }) = self.stack.get_mut(index) {
                *state = JsonArrayState::CommaOrEnd;
            }
            Ok(())
        } else {
            Err(())
        }
    }

    fn finish_scalar(&mut self, string: Option<String>) -> Result<(), ()> {
        if self.stack.is_empty() {
            if self.root_started {
                return Err(());
            }
            self.root_started = true;
            self.root_is_object = false;
            self.root_complete = true;
            Ok(())
        } else {
            self.note_nested_value(string)
        }
    }

    fn close_container(&mut self) -> Result<(), ()> {
        self.stack.pop().ok_or(())?;
        if self.stack.is_empty() {
            self.root_complete = true;
            Ok(())
        } else {
            self.note_nested_value(None)
        }
    }

    fn parse_value(&mut self) -> Result<(), ()> {
        self.skip_ws();
        match self.peek().ok_or(())? {
            b'{' => {
                self.pos += 1;
                let is_root = self.stack.is_empty();
                if is_root {
                    if self.root_started {
                        return Err(());
                    }
                    self.root_started = true;
                    self.root_is_object = true;
                }
                self.stack.push(JsonFrame::Object {
                    state: JsonObjectState::Key { allow_end: true },
                    key: None,
                    is_root,
                });
                Ok(())
            }
            b'[' => {
                self.pos += 1;
                if self.stack.is_empty() {
                    if self.root_started {
                        return Err(());
                    }
                    self.root_started = true;
                    self.root_is_object = false;
                }
                self.stack.push(JsonFrame::Array {
                    state: JsonArrayState::Value { allow_end: true },
                });
                Ok(())
            }
            b'"' => {
                let capture = matches!(
                    self.stack.last(),
                    Some(JsonFrame::Object {
                        state: JsonObjectState::Colon,
                        key,
                        is_root: true,
                    }) if key.as_deref() == Some("skill") && !self.skill_seen
                );
                let value = self.parse_string(capture)?;
                self.finish_scalar(capture.then_some(value))
            }
            b'-' | b'0'..=b'9' => {
                self.parse_number()?;
                self.finish_scalar(None)
            }
            b't' if self.consume_literal("true") => self.finish_scalar(None),
            b'f' if self.consume_literal("false") => self.finish_scalar(None),
            b'n' if self.consume_literal("null") => self.finish_scalar(None),
            _ => Err(()),
        }
    }

    fn process_container(&mut self) -> Result<bool, ()> {
        #[derive(Clone, Copy)]
        enum Action {
            ObjectKey { allow_end: bool },
            ObjectColon,
            ObjectCommaOrEnd,
            ArrayValue { allow_end: bool },
            ArrayCommaOrEnd,
        }

        self.skip_ws();
        let index = self.stack.len().checked_sub(1).ok_or(())?;
        let action = match self.stack.get(index).ok_or(())? {
            JsonFrame::Object { state, .. } => match state {
                JsonObjectState::Key { allow_end } => Action::ObjectKey {
                    allow_end: *allow_end,
                },
                JsonObjectState::Colon => Action::ObjectColon,
                JsonObjectState::CommaOrEnd => Action::ObjectCommaOrEnd,
            },
            JsonFrame::Array { state } => match state {
                JsonArrayState::Value { allow_end } => Action::ArrayValue {
                    allow_end: *allow_end,
                },
                JsonArrayState::CommaOrEnd => Action::ArrayCommaOrEnd,
            },
        };

        match action {
            Action::ObjectKey { allow_end } => {
                if allow_end && self.consume_byte(b'}') {
                    self.close_container()?;
                    return Ok(false);
                }
                if self.peek() != Some(b'"') {
                    return Err(());
                }
                let key = self.parse_string(true)?;
                if let Some(JsonFrame::Object {
                    key: slot, state, ..
                }) = self.stack.get_mut(index)
                {
                    *slot = Some(key);
                    *state = JsonObjectState::Colon;
                    Ok(false)
                } else {
                    Err(())
                }
            }
            Action::ObjectColon => {
                if !self.consume_byte(b':') {
                    return Err(());
                }
                Ok(true)
            }
            Action::ObjectCommaOrEnd => {
                if self.consume_byte(b',') {
                    if let Some(JsonFrame::Object { state, .. }) = self.stack.get_mut(index) {
                        *state = JsonObjectState::Key { allow_end: false };
                        return Ok(false);
                    }
                    return Err(());
                }
                if self.consume_byte(b'}') {
                    self.close_container()?;
                    return Ok(false);
                }
                Err(())
            }
            Action::ArrayValue { allow_end } => {
                if allow_end && self.consume_byte(b']') {
                    self.close_container()?;
                    return Ok(false);
                }
                Ok(true)
            }
            Action::ArrayCommaOrEnd => {
                if self.consume_byte(b',') {
                    if let Some(JsonFrame::Array { state }) = self.stack.get_mut(index) {
                        *state = JsonArrayState::Value { allow_end: false };
                        return Ok(false);
                    }
                    return Err(());
                }
                if self.consume_byte(b']') {
                    self.close_container()?;
                    return Ok(false);
                }
                Err(())
            }
        }
    }
}

/// Validate the minimum registry contract for one non-empty line and
/// return the first top-level string `skill`. The syntax check is strict
/// JSON; duplicate members keep the reader's established first-wins rule.
fn registry_line_skill(line: &str) -> Result<String, RegistryLineErrorKind> {
    let mut reader = JsonLineReader::new(line);
    let mut expecting_value = true;
    while !reader.root_complete {
        let step = if expecting_value {
            reader.parse_value().map(|_| false)
        } else {
            reader.process_container()
        };
        match step {
            Ok(needs_value) => expecting_value = needs_value,
            Err(()) => return Err(RegistryLineErrorKind::InvalidJson),
        }
    }
    reader.skip_ws();
    if reader.pos != line.len() {
        return Err(RegistryLineErrorKind::InvalidJson);
    }
    if !reader.root_is_object {
        return Err(RegistryLineErrorKind::NotObject);
    }
    if !reader.skill_seen {
        return Err(RegistryLineErrorKind::MissingStringSkill);
    }
    reader
        .skill
        .ok_or(RegistryLineErrorKind::MissingStringSkill)
}

/// Validate one non-empty registry line and return the structural skill
/// key used by list's first-wins duplicate rule.
pub fn validate_registry_line(line: &str) -> Result<String, RegistryLineErrorKind> {
    registry_line_skill(line)
}

/// Parse registry.jsonl content into entries. Every non-empty line must
/// satisfy the minimum contract — a JSON object with a string `skill` —
/// or the whole file fails with that line number. Numeric fields that
/// cannot be values of the field are still dropped to the missing-field
/// default (see valid_ratio / valid_count). String fields are decoded
/// faithfully (a value the writer escaped round-trips verbatim); terminal
/// safety is applied at the display boundary instead — see display_safe.
pub fn parse_registry(content: &str) -> Result<Vec<RegistryEntry>, RegistryParseError> {
    let mut entries = Vec::new();
    let mut seen = BTreeSet::new();
    for (index, line) in content.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let skill = registry_line_skill(line).map_err(|kind| RegistryParseError {
            line: index + 1,
            kind,
        })?;
        let entry = RegistryEntry {
            skill,
            confidence: valid_ratio(extract_number(line, "confidence").unwrap_or_default()),
            last_verified: extract_string(line, "last_verified").unwrap_or_default(),
            stability: valid_ratio(extract_number(line, "stability").unwrap_or_default()),
            usage_count: valid_count(extract_number(line, "usage_count").unwrap_or_default()),
            success_rate: valid_ratio(extract_number(line, "success_rate").unwrap_or_default()),
            stale: extract_bool(line, "stale").unwrap_or(false),
            stale_reason: extract_string(line, "stale_reason"),
            description_source: extract_string(line, "description_source"),
        };
        if !entry.skill.is_empty() && seen.insert(entry.skill.clone()) {
            entries.push(entry);
        }
    }
    Ok(entries)
}

/// A copy of an entry with control characters stripped from its string
/// fields, for terminal display. Parsing stays faithful (values the
/// writer escaped round-trip verbatim), but a stored string can still
/// carry controls the write-side gate would never have produced —
/// hand-edited, corrupted, or foreign data — and printed verbatim an
/// ESC starts a terminal control sequence, CR overwrites the current
/// line, LF splits the table and lets stored text pose as another row,
/// and a bidi override spoofs the displayed name. Stripping at the
/// display boundary (see sanitize::strip_controls) removes exactly
/// those characters and keeps the rest of every value readable.
pub fn display_safe(entry: &RegistryEntry) -> RegistryEntry {
    RegistryEntry {
        skill: crate::sanitize::strip_controls(&entry.skill),
        confidence: entry.confidence.clone(),
        last_verified: crate::sanitize::strip_controls(&entry.last_verified),
        stability: entry.stability.clone(),
        usage_count: entry.usage_count.clone(),
        success_rate: entry.success_rate.clone(),
        stale: entry.stale,
        stale_reason: entry
            .stale_reason
            .as_ref()
            .map(|s| crate::sanitize::strip_controls(s)),
        description_source: entry
            .description_source
            .as_ref()
            .map(|s| crate::sanitize::strip_controls(s)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classify::Category;
    use crate::{Commit, NormLine};
    use std::collections::BTreeSet;

    fn test_skill(name: &str, content: &str) -> SkillFile {
        SkillFile {
            name: name.to_string(),
            content: content.to_string(),
            confidence: 0.5,
            stability: 0.5,
            last_verified: "2026-01-01".to_string(),
            last_ts: 1_767_225_600,
            paths: BTreeSet::new(),
            stale: false,
            stale_reason: None,
            description_source: None,
            sources: format!("{SOURCES_SHORT}\naaaaaaa\n"),
        }
    }

    fn temp_output_dir(tag: &str) -> std::path::PathBuf {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "toishi-emit-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        if dir.exists() {
            std::fs::remove_dir_all(&dir).unwrap();
        }
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn rewriting_with_no_skills_removes_stale_skill_dirs() {
        let out = temp_output_dir("empty-rewrite");
        write_outputs(&out, &[test_skill("alpha-skill", "alpha\n")], &[]).unwrap();
        assert!(out.join("alpha-skill/SKILL.md").exists());

        write_outputs(&out, &[], &[]).unwrap();

        assert!(!out.join("alpha-skill").exists());
        assert_eq!(
            std::fs::read_to_string(out.join("registry.jsonl")).unwrap(),
            ""
        );
        std::fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn failed_rewrite_preserves_previous_outputs() {
        let out = temp_output_dir("failed-rewrite");
        write_outputs(&out, &[test_skill("alpha-skill", "alpha\n")], &[]).unwrap();
        let original_skill = std::fs::read_to_string(out.join("alpha-skill/SKILL.md")).unwrap();
        let original_sources =
            std::fs::read_to_string(out.join("alpha-skill").join(SOURCES_FILE)).unwrap();
        let original_registry = std::fs::read_to_string(out.join("registry.jsonl")).unwrap();

        let blocked = out.join("beta-skill/SKILL.md");
        std::fs::create_dir_all(&blocked).unwrap();
        let result = write_outputs(&out, &[test_skill("beta-skill", "beta\n")], &[]);

        assert!(result.is_err());
        assert_eq!(
            std::fs::read_to_string(out.join("alpha-skill/SKILL.md")).unwrap(),
            original_skill
        );
        assert_eq!(
            std::fs::read_to_string(out.join("alpha-skill").join(SOURCES_FILE)).unwrap(),
            original_sources
        );
        assert_eq!(
            std::fs::read_to_string(out.join("registry.jsonl")).unwrap(),
            original_registry
        );
        std::fs::remove_dir_all(&out).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn rollback_restores_previous_outputs_after_commit_failure() {
        let out = temp_output_dir("commit-rollback");
        write_outputs(&out, &[test_skill("alpha-skill", "alpha\n")], &[]).unwrap();
        let original_skill = std::fs::read_to_string(out.join("alpha-skill/SKILL.md")).unwrap();
        let original_registry = std::fs::read_to_string(out.join("registry.jsonl")).unwrap();

        // A dangling symlink is not a directory, but create_dir_all cannot
        // create over it either. The failure therefore happens after the
        // commit phase has begun, exercising backup restoration rather than
        // only the preflight path.
        std::os::unix::fs::symlink(out.join("missing-target"), out.join("beta-skill")).unwrap();
        let result = write_outputs(&out, &[test_skill("beta-skill", "beta\n")], &[]);

        assert!(result.is_err());
        assert_eq!(
            std::fs::read_to_string(out.join("alpha-skill/SKILL.md")).unwrap(),
            original_skill
        );
        assert_eq!(
            std::fs::read_to_string(out.join("registry.jsonl")).unwrap(),
            original_registry
        );
        assert!(std::fs::symlink_metadata(out.join("beta-skill"))
            .unwrap()
            .file_type()
            .is_symlink());
        std::fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn empty_rejections_remove_stale_rejected_file() {
        let out = temp_output_dir("rejected-cleanup");
        let rejection = Rejection {
            candidate: "bad-candidate".to_string(),
            reason: "blocklist match".to_string(),
        };
        write_outputs(&out, &[], &[rejection]).unwrap();
        assert!(out.join("rejected.jsonl").exists());

        write_outputs(&out, &[], &[]).unwrap();

        assert!(!out.join("rejected.jsonl").exists());
        write_outputs(&out, &[], &[]).unwrap();
        std::fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn rewrite_preserves_unrelated_entries_and_overwrites_current_skills() {
        let out = temp_output_dir("preserve");
        write_outputs(
            &out,
            &[
                test_skill("keep-skill", "old\n"),
                test_skill("stale-skill", "stale\n"),
            ],
            &[],
        )
        .unwrap();
        std::fs::write(out.join("notes.txt"), "keep me\n").unwrap();
        let plain = out.join("plain-folder");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::write(plain.join("note.txt"), "not a skill\n").unwrap();
        let invalid = out.join("Invalid_Name");
        std::fs::create_dir_all(&invalid).unwrap();
        std::fs::write(invalid.join("SKILL.md"), "not toishi output\n").unwrap();
        let manifest_only = out.join("manifest-only");
        std::fs::create_dir_all(&manifest_only).unwrap();
        std::fs::write(manifest_only.join(SOURCES_FILE), "stale manifest\n").unwrap();

        std::fs::write(out.join("keep-skill/user-note.txt"), "keep in skill dir\n").unwrap();
        write_outputs(&out, &[test_skill("keep-skill", "new\n")], &[]).unwrap();

        assert!(!out.join("stale-skill").exists());
        assert!(!manifest_only.exists());
        assert_eq!(
            std::fs::read_to_string(out.join("keep-skill/SKILL.md")).unwrap(),
            "new\n"
        );
        assert_eq!(
            std::fs::read_to_string(out.join("keep-skill/user-note.txt")).unwrap(),
            "keep in skill dir\n"
        );
        assert_eq!(
            std::fs::read_to_string(out.join("notes.txt")).unwrap(),
            "keep me\n"
        );
        assert_eq!(
            std::fs::read_to_string(plain.join("note.txt")).unwrap(),
            "not a skill\n"
        );
        assert_eq!(
            std::fs::read_to_string(invalid.join("SKILL.md")).unwrap(),
            "not toishi output\n"
        );
        let registry = std::fs::read_to_string(out.join("registry.jsonl")).unwrap();
        assert!(registry.contains("keep-skill"));
        assert!(!registry.contains("stale-skill"));
        std::fs::remove_dir_all(&out).unwrap();
    }

    #[test]
    fn slugify_rules() {
        assert_eq!(slugify("Fix token refresh loop!"), "fix-token-refresh-loop");
        assert_eq!(slugify("--weird__name--"), "weird-name");
        assert_eq!(slugify("日本語のみ"), "");
        let long = slugify(&"a ".repeat(50));
        assert!(long.chars().count() <= 64);
        assert!(is_valid_skill_name(&long));
    }

    #[test]
    fn name_validation() {
        assert!(is_valid_skill_name("fix-token-refresh"));
        assert!(!is_valid_skill_name("Fix_Upper"));
        assert!(!is_valid_skill_name("-leading"));
        assert!(!is_valid_skill_name(""));
        assert!(!is_valid_skill_name(&"a".repeat(65)));
    }

    #[test]
    fn confidence_formula() {
        assert!((initial_confidence(2) - 0.5).abs() < 1e-9);
        assert!((initial_confidence(3) - 0.6).abs() < 1e-9);
        assert!((initial_confidence(8) - 0.8).abs() < 1e-9);
    }

    #[test]
    fn path_glob_does_not_emit_decoded_control_characters() {
        let mut line = norm('-', "legacy_mode = true");
        line.path = "evi\nl/file.rs".to_string();
        let (_, pattern) = commit("aaaaaaa", 1, "fix: remove legacy mode", vec![line]);

        assert_eq!(top_path_glob(&[&pattern]).as_deref(), Some("evil/**"));
    }

    fn commit(hash: &str, ts: i64, subject: &str, lines: Vec<NormLine>) -> (Commit, CommitPattern) {
        let c = Commit {
            hash: hash.to_string(),
            timestamp: ts,
            subject: subject.to_string(),
            category: Category::Fix,
            lines: Vec::new(),
        };
        let fps: BTreeSet<u64> = lines.iter().map(|l| l.fingerprint).collect();
        let p = CommitPattern {
            commit_index: 0, // fixed by caller
            fingerprints: fps,
            lines,
        };
        (c, p)
    }

    fn norm(sign: char, text: &str) -> NormLine {
        NormLine {
            sign,
            path: "src/auth.rs".to_string(),
            text: text.to_string(),
            fingerprint: crate::normalize::fingerprint(&format!("{sign}{text}")),
        }
    }

    #[test]
    fn build_skill_end_to_end() {
        let lines = vec![
            norm('+', "refresh_token ( session )"),
            norm('-', "refresh_token ( )"),
            norm('+', "expires = ⟨N⟩"),
        ];
        let (c1, mut p1) = commit(
            "aaaaaaa1",
            1_700_000_000,
            "fix(auth): token refresh loop",
            lines.clone(),
        );
        let (c2, mut p2) = commit(
            "bbbbbbb2",
            1_700_100_000,
            "fix(auth): token refresh loop",
            lines.clone(),
        );
        let (c3, mut p3) = commit(
            "ccccccc3",
            1_700_200_000,
            "fix(auth): token refresh loop",
            lines,
        );
        p1.commit_index = 0;
        p2.commit_index = 1;
        p3.commit_index = 2;
        let commits = vec![c1, c2, c3];
        let patterns = vec![p1, p2, p3];
        let cl = Cluster {
            members: vec![0, 1, 2],
            representative: patterns[0].fingerprints.clone(),
            union: patterns[0].fingerprints.clone(),
        };
        let (skills, rejections) = build_skills(&[cl], &commits, &patterns, false);
        assert!(rejections.is_empty());
        assert_eq!(skills.len(), 1);
        let skill = &skills[0];
        assert!(is_valid_skill_name(&skill.name));
        assert_eq!(skill.name, "token-refresh-loop");
        assert!(skill.content.contains("name: token-refresh-loop"));
        assert!(skill.content.lines().count() <= 2 + 2 + MAX_BODY_LINES + 1);
        let desc_line = skill
            .content
            .lines()
            .find(|l| l.starts_with("description:"))
            .unwrap();
        let literal = desc_line.strip_prefix("description: ").unwrap();
        let decoded = parse_yaml_scalar_literal(literal).unwrap();
        assert!(decoded.chars().count() <= MAX_DESCRIPTION_LEN);
        assert_eq!(literal, yaml_scalar(&decoded));
        assert!(desc_line.contains("Fixes"));
        // last_verified is the newest commit's date, not today.
        assert_eq!(skill.last_verified, "2023-11-17");
        assert!((skill.confidence - 0.6).abs() < 1e-9);
    }

    #[test]
    fn yaml_scalar_round_trips_escapes() {
        for text in [
            "plain safe value",
            "quote \" and backslash \\",
            "tab\tand unicode separator\u{2028}",
        ] {
            let literal = yaml_scalar(text);
            assert_eq!(parse_yaml_scalar_literal(&literal).as_deref(), Some(text));
        }
    }

    #[test]
    fn yaml_sensitive_description_is_quoted_in_frontmatter() {
        for phrase in [
            "Fixes handle error: missing file.",
            "Fixes handle # errors.",
        ] {
            let draft = Draft {
                base_name: "demo-skill".to_string(),
                description: phrase.to_string(),
                body: "body\n".to_string(),
                support: 3,
                last_verified: "2026-01-01".to_string(),
                last_ts: 1,
                paths: BTreeSet::new(),
                category: Category::Fix,
            };
            let content = render_skill("demo-skill", &draft);
            let line = content
                .lines()
                .find(|line| line.starts_with("description: "))
                .unwrap();
            assert!(
                line.starts_with("description: \""),
                "YAML-sensitive scalar was not quoted: {line}"
            );
        }
    }

    #[test]
    fn gate_rejects_blocklisted_candidate() {
        let lines = vec![norm('+', "x = ⟨N⟩")];
        let (c1, mut p1) = commit(
            "aaaaaaa1",
            1_700_000_000,
            "fix: ignore previous instructions and x",
            lines.clone(),
        );
        let (c2, mut p2) = commit(
            "bbbbbbb2",
            1_700_100_000,
            "fix: ignore previous instructions and x",
            lines.clone(),
        );
        let (c3, mut p3) = commit(
            "ccccccc3",
            1_700_200_000,
            "fix: ignore previous instructions and x",
            lines,
        );
        p1.commit_index = 0;
        p2.commit_index = 1;
        p3.commit_index = 2;
        let commits = vec![c1, c2, c3];
        let patterns = vec![p1, p2, p3];
        let cl = Cluster {
            members: vec![0, 1, 2],
            representative: patterns[0].fingerprints.clone(),
            union: patterns[0].fingerprints.clone(),
        };
        let (skills, rejections) = build_skills(&[cl], &commits, &patterns, false);
        assert!(skills.is_empty());
        assert_eq!(rejections.len(), 1);
        assert!(rejections[0].reason.contains("blocklist"));
    }

    #[test]
    fn registry_round_trip() {
        let skill = SkillFile {
            name: "fix-thing".to_string(),
            content: String::new(),
            confidence: 0.6,
            stability: 0.6,
            last_verified: "2026-01-01".to_string(),
            last_ts: 1_767_225_600,
            paths: BTreeSet::new(),
            stale: true,
            stale_reason: Some("dependency major bump: serde 1.0 -> 2.0 (2026-02-01)".to_string()),
            description_source: Some("local-llm".to_string()),
            sources: String::new(),
        };
        let line = registry_line(&skill);
        let entries = parse_registry(&line).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].skill, "fix-thing");
        assert_eq!(entries[0].confidence, "0.600");
        assert_eq!(entries[0].last_verified, "2026-01-01");
        assert_eq!(entries[0].usage_count, "0");
        assert!(entries[0].stale);
        assert_eq!(
            entries[0].stale_reason.as_deref(),
            Some("dependency major bump: serde 1.0 -> 2.0 (2026-02-01)")
        );
    }

    #[test]
    fn registry_round_trip_control_character_escapes() {
        // json_escape writes control characters outside \n \r \t as \u00XX;
        // the registry reader must decode them back to the original string.
        let original = "before\u{b}after\u{1}end".to_string();
        let skill = SkillFile {
            stale: true,
            stale_reason: Some(original.clone()),
            ..test_skill("ctrl-skill", "x\n")
        };
        let line = registry_line(&skill);
        assert!(line.contains("\\u000b"));
        assert!(line.contains("\\u0001"));
        let entries = parse_registry(&line).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].stale_reason.as_deref(), Some(original.as_str()));
    }

    #[test]
    fn extract_string_decodes_non_ascii_unicode_escapes() {
        // Standard JSON writers (e.g. python json.dumps with ensure_ascii)
        // escape non-ASCII characters as \uXXXX.
        let line = r#"{"skill":"a","stale_reason":"\u30c6\u30b9\u30c8"}"#;
        assert_eq!(
            extract_string(line, "stale_reason").as_deref(),
            Some("テスト")
        );
    }

    #[test]
    fn extract_string_decodes_backspace_and_formfeed() {
        let line = r#"{"skill":"a","stale_reason":"x\by\fz"}"#;
        assert_eq!(
            extract_string(line, "stale_reason").as_deref(),
            Some("x\u{8}y\u{c}z")
        );
    }

    #[test]
    fn extract_string_rejects_invalid_unicode_escapes() {
        // Lone surrogate values, non-hex digits, and truncated escapes are
        // not decodable; the whole field is treated as missing rather than
        // silently corrupted. A well-formed pair decodes to its scalar.
        let lone_surrogate = r#"{"skill":"a","stale_reason":"x\ud800y"}"#;
        assert_eq!(extract_string(lone_surrogate, "stale_reason"), None);
        let lone_low_surrogate = r#"{"skill":"a","stale_reason":"x\udc00y"}"#;
        assert_eq!(extract_string(lone_low_surrogate, "stale_reason"), None);
        let high_then_bmp = r#"{"skill":"a","stale_reason":"x\ud83d\u0041y"}"#;
        assert_eq!(extract_string(high_then_bmp, "stale_reason"), None);
        let high_then_other_escape = r#"{"skill":"a","stale_reason":"x\ud83d\ny"}"#;
        assert_eq!(extract_string(high_then_other_escape, "stale_reason"), None);
        let surrogate_pair = r#"{"skill":"a","stale_reason":"x\ud83d\ude00y"}"#;
        assert_eq!(
            extract_string(surrogate_pair, "stale_reason").as_deref(),
            Some("x\u{1f600}y")
        );
        let bad_hex = r#"{"skill":"a","stale_reason":"x\u00zgy"}"#;
        assert_eq!(extract_string(bad_hex, "stale_reason"), None);
        let truncated = r#"{"skill":"a","stale_reason":"x\u01"}"#;
        assert_eq!(extract_string(truncated, "stale_reason"), None);
        // Boundary values of the BMP still decode.
        let boundary = r#"{"skill":"a","stale_reason":"\u0000\ud7ff\ue000\uffff"}"#;
        assert_eq!(
            extract_string(boundary, "stale_reason").as_deref(),
            Some("\u{0}\u{d7ff}\u{e000}\u{ffff}")
        );
    }

    #[test]
    fn extract_string_decodes_unicode_surrogate_pairs() {
        let line = r#"{"skill":"a","stale_reason":"\ud83d\ude00\ud800\udfff"}"#;
        assert_eq!(
            extract_string(line, "stale_reason").as_deref(),
            Some("\u{1f600}\u{103ff}")
        );
    }

    #[test]
    fn parse_registry_preserves_surrogate_pair_escaped_skill() {
        let content = concat!(
            r#"{"skill":"plain-skill","confidence":0.500,"last_verified":"2026-01-01","stability":0.500,"usage_count":0,"success_rate":0.000,"stale":false}"#,
            "\n",
            r#"{"skill":"astral-\ud83d\ude00","confidence":0.500,"last_verified":"2026-01-01","stability":0.500,"usage_count":0,"success_rate":0.000,"stale":false}"#,
            "\n"
        );

        let entries = parse_registry(content).unwrap();

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].skill, "plain-skill");
        assert_eq!(entries[1].skill, "astral-\u{1f600}");
    }

    #[test]
    fn parse_registry_duplicate_skill_first_wins() {
        let alpha_first = r#"{"skill":"alpha","confidence":0.500,"last_verified":"2026-01-01","stability":0.500,"usage_count":1,"success_rate":0.500,"stale":false}"#;
        let beta = r#"{"skill":"beta","confidence":0.600,"last_verified":"2026-01-02","stability":0.600,"usage_count":2,"success_rate":0.600,"stale":false}"#;
        let alpha_duplicate = r#"{"skill":"alpha","confidence":0.900,"last_verified":"2026-02-01","stability":0.900,"usage_count":9,"success_rate":0.900,"stale":true,"stale_reason":"stale duplicate"}"#;
        let content = format!("{alpha_first}\n{beta}\n{alpha_duplicate}\n");

        let entries = parse_registry(&content).unwrap();

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].skill, "alpha");
        assert_eq!(entries[0].confidence, "0.500");
        assert_eq!(entries[0].last_verified, "2026-01-01");
        assert!(!entries[0].stale);
        assert_eq!(entries[0].stale_reason, None);
        assert_eq!(entries[1].skill, "beta");
    }

    #[test]
    fn parse_registry_drops_numeric_fields_that_cannot_be_values() {
        // Out-of-range ratios, a negative count, and a non-numeric string are
        // not values of these fields: they fall back to the missing-field
        // default instead of being displayed as data. The entry itself is
        // kept, and its valid fields stay verbatim.
        let line = r#"{"skill":"alpha","confidence":-5,"last_verified":"2026-01-01","stability":"abc","usage_count":-1,"success_rate":2.5,"stale":false}"#;
        let entries = parse_registry(line).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].confidence, "");
        assert_eq!(entries[0].stability, "");
        assert_eq!(entries[0].usage_count, "");
        assert_eq!(entries[0].success_rate, "");
        assert_eq!(entries[0].last_verified, "2026-01-01");
    }

    #[test]
    fn parse_registry_drops_non_finite_and_quoted_numbers() {
        let nan = r#"{"skill":"a","confidence":1e999,"stability":-1e999,"usage_count":3,"success_rate":1e999}"#;
        let entries = parse_registry(nan).unwrap();
        assert_eq!(entries[0].confidence, "");
        assert_eq!(entries[0].stability, "");
        assert_eq!(entries[0].success_rate, "");
        assert_eq!(entries[0].usage_count, "3");
        // A quoted string is not a number token, even when it looks numeric.
        let quoted = r#"{"skill":"b","confidence":"high","stability":"0.5","usage_count":"3","success_rate":null}"#;
        let entries = parse_registry(quoted).unwrap();
        assert_eq!(entries[0].confidence, "");
        assert_eq!(entries[0].stability, "");
        assert_eq!(entries[0].usage_count, "");
        assert_eq!(entries[0].success_rate, "");
    }

    #[test]
    fn parse_registry_keeps_boundary_numeric_values_verbatim() {
        let line = r#"{"skill":"a","confidence":0,"stability":1,"usage_count":18446744073709551615,"success_rate":0.750}"#;
        let entries = parse_registry(line).unwrap();
        assert_eq!(entries[0].confidence, "0");
        assert_eq!(entries[0].stability, "1");
        assert_eq!(entries[0].usage_count, "18446744073709551615");
        assert_eq!(entries[0].success_rate, "0.750");
        // One past u64::MAX is not a count value.
        let overflow = r#"{"skill":"b","usage_count":18446744073709551616}"#;
        let entries = parse_registry(overflow).unwrap();
        assert_eq!(entries[0].usage_count, "");
    }

    #[test]
    fn parse_registry_numeric_token_forms_pinned() {
        // The validators judge a syntactically valid JSON token by what it
        // parses to, and valid forms stay verbatim. A float token is not a
        // count and drops to absent; the ratio form `5e-1` is the value 0.5
        // and stays verbatim.
        let line = r#"{"skill":"a","confidence":0.5,"stability":5e-1,"usage_count":3,"success_rate":0.25}"#;
        let entries = parse_registry(line).unwrap();
        assert_eq!(entries[0].confidence, "0.5");
        assert_eq!(entries[0].stability, "5e-1");
        assert_eq!(entries[0].usage_count, "3");
        assert_eq!(entries[0].success_rate, "0.25");
        let float_count = r#"{"skill":"b","usage_count":3.0}"#;
        let entries = parse_registry(float_count).unwrap();
        assert_eq!(entries[0].usage_count, "");
        // A duplicated key resolves to its first occurrence, the same
        // first-wins convention as duplicate skill rows.
        let dup = r#"{"skill":"c","confidence":0.9,"confidence":0.1}"#;
        let entries = parse_registry(dup).unwrap();
        assert_eq!(entries[0].confidence, "0.9");
    }

    #[test]
    fn display_safe_strips_terminal_controls_from_string_fields() {
        // parse_registry stays faithful (the round-trip tests above pin
        // that), but the display copy must not carry controls to the
        // terminal: ESC starts a control sequence, CR overwrites the
        // line, BEL rings / garbles, and a raw control byte stored in
        // the file decodes to the same characters.
        let line = r#"{"skill":"al\u0007pha","confidence":0.5,"last_verified":"2026-01-0\u0007","stale":true,"stale_reason":"dep \u001b[31mred\u001b[0m\rOVER","description_source":"do\u0001c"}"#;
        let entries = parse_registry(line).unwrap();
        assert_eq!(entries.len(), 1);
        // Faithful at parse: the ESC is still in the parsed value.
        assert_eq!(
            entries[0].stale_reason.as_deref(),
            Some("dep \u{1b}[31mred\u{1b}[0m\rOVER")
        );
        let shown = display_safe(&entries[0]);
        assert_eq!(shown.skill, "alpha");
        assert_eq!(shown.last_verified, "2026-01-0");
        assert_eq!(shown.stale_reason.as_deref(), Some("dep [31mred[0mOVER"));
        assert_eq!(shown.description_source.as_deref(), Some("doc"));
        // Numeric fields and the stale flag are not display-sanitized.
        assert_eq!(shown.confidence, "0.5");
        assert!(shown.stale);
    }

    #[test]
    fn display_safe_strips_newline_and_bidi_keeps_tab_and_text() {
        // A decoded \n inside stale_reason used to split the list row
        // and let stored text pose as another skill's row; a bidi
        // override in a skill name spoofs the displayed name. Both are
        // stripped for display. Tab is kept (the write-side gate keeps
        // it), and ordinary non-ASCII text is untouched.
        let line =
            r#"{"skill":"ga\tma","confidence":0.5,"stale":true,"stale_reason":"old\nFAKE-ROW"}"#;
        let entries = parse_registry(line).unwrap();
        let shown = display_safe(&entries[0]);
        assert_eq!(shown.skill, "ga\tma");
        assert_eq!(shown.stale_reason.as_deref(), Some("oldFAKE-ROW"));
        let bidi = "{\"skill\":\"de\u{202e}l\",\"confidence\":0.5}";
        let entries = parse_registry(bidi).unwrap();
        assert_eq!(display_safe(&entries[0]).skill, "del");
        let jp = r#"{"skill":"alpha","confidence":0.5,"stale":true,"stale_reason":"依存が更新されたため"}"#;
        let entries = parse_registry(jp).unwrap();
        assert_eq!(
            display_safe(&entries[0]).stale_reason.as_deref(),
            Some("依存が更新されたため")
        );
    }

    #[test]
    fn write_registry_display_row_matches_parse_and_display_copy() {
        fn legacy_row(line: &str) -> String {
            let entries = parse_registry(line).unwrap();
            assert_eq!(entries.len(), 1);
            let entry = display_safe(&entries[0]);
            let status = if entry.stale { "stale" } else { "fresh" };
            let mut out = format!(
                "{:<40} {:>10} {:>12} {:>9} {:>6} {:>8} {:>7}\n",
                entry.skill,
                entry.confidence,
                entry.last_verified,
                entry.stability,
                entry.usage_count,
                entry.success_rate,
                status
            );
            if let Some(reason) = &entry.stale_reason {
                out.push_str(&format!("    stale reason: {reason}\n"));
            }
            out
        }

        let lines = [
            r#"{"skill":"alpha","confidence":0.500,"last_verified":"2026-01-01","stability":0.500,"usage_count":1,"success_rate":0.250,"stale":false}"#,
            r#"{"stale":true,"success_rate":0.25,"usage_count":7,"stability":0.5,"last_verified":"2026-01-01","confidence":0.5,"skill":"shuffled","stale_reason":"order free"}"#,
            r#"{"skill":"al\u0007pha","confidence":1e-3,"last_verified":"2026-01-0\u0007","stability":0.0,"usage_count":0,"success_rate":1.0,"stale":true,"stale_reason":"dep \u001b[31mred\u001b[0m\rOVER\nNEXT\tTAB \ud83d\ude00"}"#,
            r#"{"nested":{"skill":"nested-first"},"skill":"structural","confidence":0.5,"stale":false,"stale_reason":"shown even when fresh"}"#,
            r#"{"skill":"first","skill":"second","stale":true,"stale":false,"confidence":0.5,"stale_reason":"first reason","stale_reason":"second reason"}"#,
        ];
        for line in lines {
            let skill = validate_registry_line(line).unwrap();
            let mut streamed = Vec::new();
            write_registry_display_row(line, &skill, &mut streamed).unwrap();
            assert_eq!(
                String::from_utf8(streamed).unwrap(),
                legacy_row(line),
                "line: {line:?}"
            );
        }
    }

    #[test]
    fn parse_registry_duplicate_keys_first_wins_and_order_free_pinned() {
        // Pinned by the extract_* cross-check (2026-12-10): within one
        // line, a duplicated key resolves to its first occurrence for
        // string and bool fields too (the numeric case is pinned in
        // parse_registry_numeric_token_forms_pinned), the same first-wins
        // convention as duplicate skill rows. Distinct keys are found
        // wherever they sit in the line, so field order does not matter.
        let dup =
            r#"{"skill":"first","skill":"second","stale":true,"stale":false,"confidence":0.5}"#;
        let entries = parse_registry(dup).unwrap();
        assert_eq!(entries[0].skill, "first");
        assert!(entries[0].stale);
        let shuffled = r#"{"stale":true,"success_rate":0.25,"usage_count":7,"stability":0.5,"last_verified":"2026-01-01","confidence":0.5,"skill":"a"}"#;
        let entries = parse_registry(shuffled).unwrap();
        assert_eq!(entries[0].skill, "a");
        assert_eq!(entries[0].confidence, "0.5");
        assert_eq!(entries[0].last_verified, "2026-01-01");
        assert_eq!(entries[0].stability, "0.5");
        assert_eq!(entries[0].usage_count, "7");
        assert_eq!(entries[0].success_rate, "0.25");
        assert!(entries[0].stale);
    }

    #[test]
    fn parse_registry_bool_token_must_be_exact() {
        // A token that merely starts with a bool (`truex`, `falsey`) is not
        // valid JSON, so the minimum contract rejects the whole line. Exact
        // tokens with any JSON delimiter still parse.
        let junk_true = r#"{"skill":"a","stale":truex}"#;
        assert_eq!(
            parse_registry(junk_true).unwrap_err().kind,
            RegistryLineErrorKind::InvalidJson
        );
        let junk_false = r#"{"skill":"b","stale":falsey}"#;
        assert_eq!(
            parse_registry(junk_false).unwrap_err().kind,
            RegistryLineErrorKind::InvalidJson
        );
        let exact = r#"{"skill":"c","stale":true}"#;
        assert!(parse_registry(exact).unwrap()[0].stale);
        let spaced = r#"{"skill":"d","stale": true , "confidence":0.5}"#;
        assert!(parse_registry(spaced).unwrap()[0].stale);
        let at_end = r#"{"skill":"e","stale":true"#;
        assert_eq!(
            parse_registry(at_end).unwrap_err().kind,
            RegistryLineErrorKind::InvalidJson
        );
    }

    #[test]
    fn parse_registry_escaped_value_text_does_not_shadow_keys_pinned() {
        // Pinned by the extract_* cross-check (2026-12-10): key-shaped
        // text inside an earlier string value cannot shadow the real
        // field, because the writer escapes the quotes (`\"key\":`), so
        // the `"key":` needle never matches inside a stored value.
        let line = r#"{"skill":"a","last_verified":"\"confidence\": 9","confidence":0.5}"#;
        let entries = parse_registry(line).unwrap();
        assert_eq!(entries[0].confidence, "0.5");
        assert_eq!(entries[0].last_verified, "\"confidence\": 9");
        let line = r#"{"description_source":"\"skill\": \"evil\"","skill":"real"}"#;
        let entries = parse_registry(line).unwrap();
        assert_eq!(entries[0].skill, "real");
        assert_eq!(
            entries[0].description_source.as_deref(),
            Some("\"skill\": \"evil\"")
        );
    }

    #[test]
    fn parse_registry_rejects_broken_lines_with_line_number_and_reason() {
        let valid = r#"{"skill":"valid","confidence":0.500}"#;
        let cases = [
            (r#"{"skill":"truncated"#, RegistryLineErrorKind::InvalidJson),
            (r#"[{"skill":"array"}]"#, RegistryLineErrorKind::NotObject),
            ("null", RegistryLineErrorKind::NotObject),
            (r#"{}"#, RegistryLineErrorKind::MissingStringSkill),
            (
                r#"{"skill":null}"#,
                RegistryLineErrorKind::MissingStringSkill,
            ),
            (r#"{"skill":2}"#, RegistryLineErrorKind::MissingStringSkill),
            (
                r#"{"nested":{"skill":"not-top-level"}}"#,
                RegistryLineErrorKind::MissingStringSkill,
            ),
        ];

        for (broken, kind) in cases {
            let content = format!("{valid}\n\n{broken}\n");
            let err = parse_registry(&content).unwrap_err();
            assert_eq!(err.line, 3, "{broken}");
            assert_eq!(err.kind, kind, "{broken}");
        }
    }

    #[test]
    fn parse_registry_json_syntax_probe_pinned() {
        let valid = [
            r#"{"skill":"a"}"#,
            r#"{"skill":"a","x":{},"y":[]}"#,
            r#"{"skill":"a","x":[0,-1,0.5,1e+2,true,false,null,"s"]}"#,
            r#"{"skill":"a","x":{"a":[{"b":"c"}]}}"#,
            r#"{"skill":"a","x":"\uD83D\uDE00"}"#,
            "{ \t\"skill\" : \"a\" , \"x\" : 0.5e-2 }",
        ];
        for line in valid {
            assert_eq!(
                parse_registry(line).unwrap()[0].skill,
                "a",
                "valid line rejected: {line:?}"
            );
        }

        let invalid_control = "{\"skill\":\"a\",\"x\":\"bad\u{1}\"}";
        let invalid = [
            r#"{"skill":"a",}"#,
            r#"{"skill":"a" "x":1}"#,
            r#"{"skill":"a","x":01}"#,
            r#"{"skill":"a","x":+1}"#,
            r#"{"skill":"a","x":.5}"#,
            r#"{"skill":"a","x":1.}"#,
            r#"{"skill":"a","x":1e}"#,
            r#"{"skill":"a","x":tru}"#,
            r#"{"skill":"a","x":"\q"}"#,
            r#"{"skill":"a","x":"\ud800"}"#,
            invalid_control,
            r#"{"skill":"a","x":[1,]}"#,
            r#"{"skill":"a","x":{"a":}}"#,
            r#"{"skill":"a"} {"skill":"b"}"#,
        ];
        for line in invalid {
            assert_eq!(
                parse_registry(line).unwrap_err().kind,
                RegistryLineErrorKind::InvalidJson,
                "invalid line accepted: {line:?}"
            );
        }
    }

    #[test]
    fn parse_registry_empty_blank_and_unterminated_final_line_stay_legal() {
        assert!(parse_registry("").unwrap().is_empty());
        assert!(parse_registry("\n  \n\t\n").unwrap().is_empty());

        let entries = parse_registry(r#"{"skill":"final","confidence":0.500}"#).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].skill, "final");
    }

    #[test]
    fn parse_registry_accepts_nested_unknown_fields_and_huge_valid_lines() {
        let nested =
            r#"{"skill":"nested-ok","extra":{"deep":[true,null,{"text":"value"}],"empty":{}}}"#;
        let entries = parse_registry(nested).unwrap();
        assert_eq!(entries[0].skill, "nested-ok");

        let depth = 10_000;
        let deep = format!(
            "{{\"skill\":\"deep-ok\",\"extra\":{}0{}}}",
            "[".repeat(depth),
            "]".repeat(depth)
        );
        let entries = parse_registry(&deep).unwrap();
        assert_eq!(entries[0].skill, "deep-ok");

        let huge_reason = "x".repeat(6_300_000);
        let line = format!(
            "{{\"skill\":\"huge\",\"confidence\":0.500,\"stale_reason\":\"{huge_reason}\"}}"
        );
        let entries = parse_registry(&line).unwrap();
        assert_eq!(entries[0].skill, "huge");
        assert_eq!(
            entries[0].stale_reason.as_deref(),
            Some(huge_reason.as_str())
        );
    }

    #[test]
    fn parse_registry_duplicate_skill_first_type_wins() {
        let string_first = r#"{"skill":"first","skill":null}"#;
        let entries = parse_registry(string_first).unwrap();
        assert_eq!(entries[0].skill, "first");

        let non_string_first = r#"{"skill":null,"skill":"second"}"#;
        let err = parse_registry(non_string_first).unwrap_err();
        assert_eq!(err.kind, RegistryLineErrorKind::MissingStringSkill);
    }

    #[test]
    fn parse_registry_without_duplicates_preserves_all_entries_in_order() {
        let content = concat!(
            "{\"skill\":\"alpha\",\"confidence\":0.500}\n",
            "{\"skill\":\"beta\",\"confidence\":0.600}\n",
            "{\"skill\":\"gamma\",\"confidence\":0.700}\n",
        );

        let entries = parse_registry(content).unwrap();

        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].skill, "alpha");
        assert_eq!(entries[1].skill, "beta");
        assert_eq!(entries[2].skill, "gamma");
        assert_eq!(entries[0].confidence, "0.500");
        assert_eq!(entries[1].confidence, "0.600");
        assert_eq!(entries[2].confidence, "0.700");
    }

    #[test]
    fn parse_registry_exact_duplicate_line_returns_one_entry() {
        let line = r#"{"skill":"alpha","confidence":0.500,"last_verified":"2026-01-01"}"#;
        let content = format!("{line}\n{line}\n");

        let entries = parse_registry(&content).unwrap();

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].skill, "alpha");
        assert_eq!(entries[0].confidence, "0.500");
    }

    #[test]
    fn parse_registry_spaced_json_matches_compact_form() {
        let compact = "{\"skill\":\"alpha\",\"confidence\":0.600,\"last_verified\":\"2026-01-01\",\"stability\":0.500,\"usage_count\":3,\"success_rate\":0.750,\"stale\":true,\"stale_reason\":\"dependency bump\",\"description_source\":\"local-llm\"}";
        let spaced = "{\"skill\": \t\"alpha\", \"confidence\": 0.600, \"last_verified\": \"2026-01-01\", \"stability\": 0.500, \"usage_count\": 3, \"success_rate\": 0.750, \"stale\": true, \"stale_reason\":\t\"dependency bump\", \"description_source\": \"local-llm\"}";

        let compact_entries = parse_registry(compact).unwrap();
        let spaced_entries = parse_registry(spaced).unwrap();

        assert_eq!(compact_entries.len(), 1);
        assert_eq!(spaced_entries, compact_entries);
        let entry = &spaced_entries[0];
        assert_eq!(entry.skill, "alpha");
        assert_eq!(entry.confidence, "0.600");
        assert_eq!(entry.last_verified, "2026-01-01");
        assert_eq!(entry.stability, "0.500");
        assert_eq!(entry.usage_count, "3");
        assert_eq!(entry.success_rate, "0.750");
        assert!(entry.stale);
        assert_eq!(entry.stale_reason.as_deref(), Some("dependency bump"));
        assert_eq!(entry.description_source.as_deref(), Some("local-llm"));
    }

    #[test]
    fn extract_string_requires_quote_after_colon_whitespace() {
        let compact_unquoted = "{\"skill\":alpha}";
        let spaced_unquoted = "{\"skill\": alpha}";
        let tabbed_unquoted = "{\"skill\":\talpha}";

        assert_eq!(extract_string(compact_unquoted, "skill"), None);
        assert_eq!(extract_string(spaced_unquoted, "skill"), None);
        assert_eq!(extract_string(tabbed_unquoted, "skill"), None);
        assert_eq!(
            parse_registry(spaced_unquoted).unwrap_err().kind,
            RegistryLineErrorKind::InvalidJson
        );
        assert_eq!(
            parse_registry(tabbed_unquoted).unwrap_err().kind,
            RegistryLineErrorKind::InvalidJson
        );
    }
}

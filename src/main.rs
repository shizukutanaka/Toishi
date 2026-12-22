//! Toishi CLI.
//!
//! Subcommands:
//! - `toishi mine --repo <path> [--repo <path> ...] [--out <dir>] [--support <n>]`
//! - `toishi list [--out <dir>]`
//! - `toishi verify <skill> --repo <path> [--repo <path> ...] [--out <dir>]`
//!
//! Exit codes (spec §5):
//! - 0: success — including a zero-skill result, which is a first-class
//!   outcome reported with its reason (corpus size / threshold).
//! - 1: runtime error (repository unreadable, git failure, I/O failure).
//! - 2: usage error (unknown or malformed arguments).
//! - 3: candidates existed but the security gate rejected all of them.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, BufRead, BufReader, BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use toishi::ast::{self, DiffMode};
use toishi::classify::Category;
use toishi::cluster::{self, DEFAULT_SUPPORT};
use toishi::staleness::{self, DEFAULT_STALE_DAYS};
use toishi::{collect, emit, llm, normalize, sanitize, Commit, CommitPattern, NormLine};

mod verify;

const DEFAULT_OUT: &str = "toishi-out";

const USAGE: &str = "\
Toishi — mine verified human git commits into Agent Skills.

USAGE:
    toishi mine --repo <path> [--repo <path> ...] [--out <dir>] [--support <n>] [--diff-mode line|ast] [--stale-days <n>] [--llm-cmd <cmd>]
    toishi list [--out <dir>]
    toishi verify <skill> --repo <path> [--repo <path> ...] [--out <dir>]
    toishi --help

COMMANDS:
    mine    Mine local repositories and emit SKILL.md files + registry.jsonl.
    list    Show the skills recorded in <out>/registry.jsonl.
    verify  Rebuild a skill from its recorded source commits without writing files.

OPTIONS:
    --repo <path>          Local repository for mine or verify (required, repeatable).
    --out <dir>            Output directory (default: toishi-out).
    --support <n>          Minimum commits per pattern for mine (default: 3).
    --diff-mode <mode>     Diff normalization: 'line' (default) or 'ast' (structural).
    --stale-days <n>       Inactivity days (relative to repo HEAD) before marking stale (default: 365; 0 disables).
    --llm-cmd <cmd>        Optional local CLI command to refine descriptions (stdin -> stdout; explicitly labeled).

EXIT CODES:
    0  success (a zero-skill result is success, with the reason reported)
    1  runtime error
    2  usage error
    3  candidates existed but the security gate rejected all of them
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = run(&args);
    ExitCode::from(code)
}

fn run(args: &[String]) -> u8 {
    if args.is_empty() {
        eprintln!("{USAGE}");
        return 2;
    }
    match args[0].as_str() {
        "--help" | "-h" | "help" => {
            println!("{USAGE}");
            0
        }
        "mine" => cmd_mine(&args[1..]),
        "list" => cmd_list(&args[1..]),
        "verify" => verify::run(&args[1..]),
        other => {
            eprintln!("error: unknown command '{other}'\n\n{USAGE}");
            2
        }
    }
}

/// Parsed options shared by subcommands.
struct Options {
    repos: BTreeSet<PathBuf>,
    out: PathBuf,
    support: usize,
    diff_mode: DiffMode,
    stale_days: u64,
    llm_cmd: Option<String>,
}

fn parse_options(args: &[String], command: &str) -> Result<Options, String> {
    let mut opts = Options {
        repos: BTreeSet::new(),
        out: PathBuf::from(DEFAULT_OUT),
        support: DEFAULT_SUPPORT,
        diff_mode: DiffMode::Line,
        stale_days: DEFAULT_STALE_DAYS,
        llm_cmd: None,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--repo" => {
                i += 1;
                let value = args.get(i).ok_or("--repo requires a value")?;
                opts.repos.insert(PathBuf::from(value));
            }
            "--out" => {
                i += 1;
                let value = args.get(i).ok_or("--out requires a value")?;
                opts.out = PathBuf::from(value);
            }
            "--support" if command != "verify" => {
                i += 1;
                let value = args.get(i).ok_or("--support requires a value")?;
                let n: usize = value
                    .parse()
                    .map_err(|_| format!("--support must be a positive integer, got '{value}'"))?;
                if n == 0 {
                    return Err("--support must be at least 1".to_string());
                }
                opts.support = n;
            }
            "--diff-mode" if command == "mine" => {
                i += 1;
                let value = args.get(i).ok_or("--diff-mode requires a value")?;
                opts.diff_mode = DiffMode::parse(value)?;
            }
            "--stale-days" if command == "mine" => {
                i += 1;
                let value = args.get(i).ok_or("--stale-days requires a value")?;
                let n: u64 = value.parse().map_err(|_| {
                    format!("--stale-days must be a non-negative integer, got '{value}'")
                })?;
                opts.stale_days = n;
            }
            "--llm-cmd" if command == "mine" => {
                i += 1;
                let value = args.get(i).ok_or("--llm-cmd requires a value")?;
                if value.trim().is_empty() {
                    return Err("--llm-cmd must not be empty".to_string());
                }
                opts.llm_cmd = Some(value.clone());
            }
            other => return Err(format!("unknown option '{other}'")),
        }
        i += 1;
    }
    if command != "list" && opts.repos.is_empty() {
        return Err(format!("--repo is required for `{command}`"));
    }
    Ok(opts)
}

fn cmd_mine(args: &[String]) -> u8 {
    let opts = match parse_options(args, "mine") {
        Ok(o) => o,
        Err(e) => {
            eprintln!("error: {e}\n\n{USAGE}");
            return 2;
        }
    };
    match mine(
        &opts.repos,
        &opts.out,
        opts.support,
        opts.diff_mode,
        opts.stale_days,
        opts.llm_cmd.as_deref(),
    ) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

fn normalize_patterns(commits: &[Commit], diff_mode: DiffMode) -> (Vec<CommitPattern>, usize) {
    let mut order: Vec<usize> = commits
        .iter()
        .enumerate()
        .filter(|(_, c)| c.category.is_mineable())
        .map(|(i, _)| i)
        .collect();

    // sanitize -> normalize -> fingerprint, per mineable commit.
    // Commits are processed in ascending hash order so that clustering is
    // independent of git log's traversal order.
    order.sort_by(|&a, &b| commits[a].hash.cmp(&commits[b].hash));
    let mut patterns: Vec<CommitPattern> = Vec::new();
    let mut redacted_lines = 0usize;
    for &idx in &order {
        let commit = &commits[idx];
        let (lines, fps, redacted) = match diff_mode {
            DiffMode::Line => {
                let mut lines: Vec<NormLine> = Vec::new();
                let mut fps = BTreeSet::new();
                let mut redacted = 0usize;
                for dl in &commit.lines {
                    let (clean, was_redacted) = sanitize::sanitize_line(&dl.text);
                    if was_redacted {
                        redacted += 1;
                    }
                    if let Some(normalized) = normalize::normalize_line(&clean) {
                        let key = format!("{}{}", dl.sign, normalized);
                        let fp = normalize::fingerprint(&key);
                        fps.insert(fp);
                        lines.push(NormLine {
                            sign: dl.sign,
                            path: dl.path.clone(),
                            text: normalized,
                            fingerprint: fp,
                        });
                    }
                }
                (lines, fps, redacted)
            }
            DiffMode::Ast => ast::normalize_commit_ast(&commit.lines),
        };
        redacted_lines += redacted;
        patterns.push(CommitPattern {
            commit_index: idx,
            fingerprints: fps,
            lines,
        });
    }
    (patterns, redacted_lines)
}

/// The mining pipeline. Returns the process exit code.
fn mine(
    repos: &BTreeSet<PathBuf>,
    out: &Path,
    support: usize,
    diff_mode: DiffMode,
    stale_days: u64,
    llm_cmd: Option<&str>,
) -> Result<u8, String> {
    let mut unique = BTreeMap::<String, Commit>::new();
    let mut manifest_commits = BTreeMap::<String, staleness::ManifestCommit>::new();
    for repo in repos {
        let history = collect::collect(repo).map_err(|err| format!("{}: {err}", repo.display()))?;
        for commit in history {
            unique.entry(commit.hash.clone()).or_insert(commit);
        }
        let manifests = collect::collect_manifest_commits(repo)
            .map_err(|err| format!("{}: {err}", repo.display()))?;
        for mc in manifests {
            manifest_commits.entry(mc.hash.clone()).or_insert(mc);
        }
    }
    let commits: Vec<Commit> = unique.into_values().collect();
    let total = commits.len();
    let repo_head_ts = commits.iter().map(|c| c.timestamp).max().unwrap_or(0);
    let manifest_list: Vec<staleness::ManifestCommit> = manifest_commits.into_values().collect();
    let dep_bumps = staleness::detect_dep_bumps(&manifest_list);
    let (patterns, redacted_lines) = normalize_patterns(&commits, diff_mode);

    let clusters = cluster::cluster(&patterns);
    let cands = cluster::candidates(&clusters, support);
    let (mut skills, rejections) =
        emit::build_skills_with_mode(&cands, &commits, &patterns, repos.len() > 1, diff_mode);
    emit::apply_staleness(&mut skills, &dep_bumps, repo_head_ts, stale_days);
    if let Some(cmd) = llm_cmd {
        for warning in llm::refine_skills(&mut skills, cmd) {
            eprintln!("warning: {warning}");
        }
    }
    emit::write_outputs(out, &skills, &rejections)?;

    // Report. Everything printed is derived from the repository and the
    // configuration only — no wall clock, no randomness.
    let fix_count = commits
        .iter()
        .filter(|c| c.category == Category::Fix)
        .count();
    let feat_count = commits
        .iter()
        .filter(|c| c.category == Category::Feat)
        .count();
    if repos.len() > 1 {
        println!(
            "mined a combined history of {} local repositories",
            repos.len()
        );
    }
    println!(
        "scanned {total} commits ({fix_count} fix, {feat_count} feat, {} other)",
        total - fix_count - feat_count
    );
    println!(
        "found {} distinct change patterns; {} met support >= {support}",
        clusters.len(),
        cands.len()
    );
    if redacted_lines > 0 {
        println!("redacted secret-like tokens in {redacted_lines} diff lines");
    }
    for rejection in &rejections {
        println!(
            "gate rejected '{}': {}",
            rejection.candidate, rejection.reason
        );
    }

    if skills.is_empty() {
        if !cands.is_empty() {
            // Candidates existed; the gate rejected every one of them.
            println!(
                "0 skills emitted: all {} candidate(s) were rejected by the security gate \
                 (see rejected.jsonl)",
                cands.len()
            );
            return Ok(3);
        }
        // Zero skills is a first-class result: explain why.
        let largest = clusters.iter().map(|c| c.support()).max().unwrap_or(0);
        println!("0 skills emitted (not an error):");
        if patterns.is_empty() {
            println!(
                "  reason: no fix/feat commits were found in {total} commits; \
                 Toishi mines verified fix/feature changes only"
            );
        } else if largest == 0 {
            println!(
                "  reason: {} fix/feat commits had no parseable diff lines",
                patterns.len()
            );
        } else {
            println!(
                "  reason: the largest recurring pattern has support {largest}, \
                 below the threshold {support}; sparse recurrence is expected on \
                 small repositories — try --support {} or a larger history",
                support.saturating_sub(1).max(1)
            );
        }
        return Ok(0);
    }

    println!("emitted {} skill(s) to {}", skills.len(), out.display());
    let mut sorted_skills: Vec<&emit::SkillFile> = skills.iter().collect();
    sorted_skills.sort_by(|a, b| a.name.cmp(&b.name));
    for skill in sorted_skills {
        if let Some(reason) = &skill.stale_reason {
            println!("  - {} [stale: {reason}]", skill.name);
        } else {
            println!("  - {}", skill.name);
        }
    }
    Ok(0)
}

fn scan_registry_has_entries<R: BufRead>(
    reader: &mut R,
) -> io::Result<Result<bool, emit::RegistryParseError>> {
    let mut entries_exist = false;
    let mut line = String::new();
    let mut line_number = 0usize;
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        line_number += 1;
        if line.trim().is_empty() {
            continue;
        }
        let skill = match emit::validate_registry_line(&line) {
            Ok(skill) => skill,
            Err(kind) => {
                return Ok(Err(emit::RegistryParseError {
                    line: line_number,
                    kind,
                }));
            }
        };
        if !skill.is_empty() {
            entries_exist = true;
        }
    }
    Ok(Ok(entries_exist))
}

fn cmd_list(args: &[String]) -> u8 {
    let opts = match parse_options(args, "list") {
        Ok(o) => o,
        Err(e) => {
            eprintln!("error: {e}\n\n{USAGE}");
            return 2;
        }
    };
    let registry_path = opts.out.join("registry.jsonl");
    let mut file = match std::fs::File::open(&registry_path) {
        Ok(file) => file,
        Err(e) => {
            eprintln!(
                "error: cannot read {}: {e}\n(hint: run `toishi mine` first)",
                registry_path.display()
            );
            return 1;
        }
    };

    // Validate the whole registry before printing anything. The display pass
    // below streams rows, so this first pass is what preserves list's
    // all-or-nothing behavior for a malformed later line without retaining
    // either the file or the parsed entries.
    let entries_exist = {
        let mut reader = BufReader::new(&file);
        match scan_registry_has_entries(&mut reader) {
            Ok(Ok(exist)) => exist,
            Ok(Err(e)) => {
                eprintln!(
                    "error: invalid {}: {e}\n(hint: repair the file or regenerate it by running `toishi mine`)",
                    registry_path.display()
                );
                return 1;
            }
            Err(e) => {
                eprintln!(
                    "error: cannot read {}: {e}\n(hint: run `toishi mine` first)",
                    registry_path.display()
                );
                return 1;
            }
        }
    };
    if !entries_exist {
        println!("no skills recorded in {}", registry_path.display());
        return 0;
    }

    if let Err(e) = file.seek(SeekFrom::Start(0)) {
        eprintln!(
            "error: cannot read {}: {e}\n(hint: run `toishi mine` first)",
            registry_path.display()
        );
        return 1;
    }
    let write_result = (|| -> io::Result<()> {
        let mut reader = BufReader::new(&file);
        let stdout = io::stdout();
        let mut out = BufWriter::new(stdout.lock());
        writeln!(
            out,
            "{:<40} {:>10} {:>12} {:>9} {:>6} {:>8} {:>7}",
            "SKILL", "CONFIDENCE", "LAST VERIFIED", "STABILITY", "USED", "SUCCESS", "STATUS"
        )?;
        let mut rows = 0usize;
        let mut seen = BTreeSet::new();
        let mut line = String::new();
        loop {
            line.clear();
            if reader.read_line(&mut line)? == 0 {
                break;
            }
            if line.trim().is_empty() {
                continue;
            }
            let skill = emit::validate_registry_line(&line).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "registry changed while being listed",
                )
            })?;
            if skill.is_empty() || seen.contains(&skill) {
                continue;
            }
            emit::write_registry_display_row(&line, &skill, &mut out)?;
            seen.insert(skill);
            rows += 1;
        }
        writeln!(out, "{} skill(s)", rows)?;
        out.flush()
    })();
    if let Err(e) = write_result {
        eprintln!("error: cannot write list output: {e}");
        return 1;
    }
    0
}

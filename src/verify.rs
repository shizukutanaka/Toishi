use std::fs;

use toishi::ast::DiffMode;
use toishi::{cluster, collect, emit};

use super::{normalize_patterns, parse_options, Options};

pub(super) fn run(args: &[String]) -> u8 {
    let result = args
        .split_first()
        .filter(|(name, _)| emit::is_valid_skill_name(name))
        .ok_or_else(|| "verify requires a valid skill name".to_string())
        .and_then(|(name, rest)| parse_options(rest, "verify").map(|opts| (name, opts)));
    let (name, opts) = match result {
        Ok(parsed) => parsed,
        Err(err) => {
            eprintln!("error: {err}");
            return 2;
        }
    };
    match verify(name, &opts) {
        Ok((count, llm_labeled)) => {
            if llm_labeled {
                println!(
                    "verified {name}: reproduced deterministic pattern from {count} source commits \
                     (description is labeled local-llm)"
                );
            } else {
                println!("verified {name}: reproduced SKILL.md from {count} source commits");
            }
            0
        }
        Err(err) => {
            eprintln!("error: {err}");
            1
        }
    }
}

fn verify(name: &str, opts: &Options) -> Result<(usize, bool), String> {
    let dir = opts.out.join(name);
    let source_path = dir.join(emit::SOURCES_FILE);
    let source = fs::read_to_string(&source_path).map_err(|err| {
        let hint = if err.kind() == std::io::ErrorKind::NotFound {
            "; re-mine with a version of Toishi that records source commits"
        } else {
            ""
        };
        format!("cannot read {}: {err}{hint}", source_path.display())
    })?;
    let (full_source_ids, diff_mode, ids) = parse_sources(&source)?;
    let skill_path = dir.join("SKILL.md");
    let actual = fs::read(&skill_path)
        .map_err(|err| format!("cannot read {}: {err}", skill_path.display()))?;

    for repo in &opts.repos {
        collect::check_repository(repo).map_err(|err| format!("{}: {err}", repo.display()))?;
    }
    let mut commits = Vec::with_capacity(ids.len());
    for id in ids {
        let mut commit = None;
        for repo in &opts.repos {
            commit = collect::collect_source(repo, id)
                .map_err(|err| format!("{}: {err}", repo.display()))?;
            if commit.is_some() {
                break;
            }
        }
        commits.push(
            commit
                .ok_or_else(|| format!("source commit {id} not found in supplied repositories"))?,
        );
    }
    let (patterns, _) = normalize_patterns(&commits, diff_mode);
    let clusters = cluster::cluster(&patterns);
    let [matched] = clusters.as_slice() else {
        return Err("source commits do not form a single mined pattern".to_string());
    };
    if matched.support() != commits.len() {
        return Err("not every source commit contributes to the mined pattern".to_string());
    }
    let expected = emit::replay_skill(
        name,
        matched,
        &commits,
        &patterns,
        full_source_ids,
        diff_mode,
    )?;
    if expected.as_bytes() == actual {
        return Ok((commits.len(), false));
    }
    // If the on-disk skill explicitly labels its description as `local-llm`,
    // verify that the frontmatter `name:` and the entire deterministic body match,
    // and apply the write-side security gate to the labeled description.
    if let Ok(actual_str) = std::str::from_utf8(&actual) {
        match matches_with_local_llm_description(actual_str, &expected) {
            Ok(true) => return Ok((commits.len(), true)),
            Err(err) => return Err(err),
            Ok(false) => {}
        }
    }
    Err("SKILL.md does not match the replayed source commits".to_string())
}

fn split_frontmatter(doc: &str) -> Option<(&str, &str)> {
    let rest = doc.strip_prefix("---\n")?;
    let end = rest.find("\n---\n")?;
    Some((&rest[..end], &rest[end + 5..]))
}

fn matches_with_local_llm_description(actual: &str, expected: &str) -> Result<bool, String> {
    let (Some((actual_fm, actual_body)), Some((expected_fm, expected_body))) =
        (split_frontmatter(actual), split_frontmatter(expected))
    else {
        return Ok(false);
    };
    let label = format!("description_source: {}", toishi::llm::LOCAL_LLM_SOURCE);
    let actual_lines: Vec<&str> = actual_fm.lines().collect();
    let Some(expected_name) = expected_fm.lines().find(|l| l.starts_with("name: ")) else {
        return Ok(false);
    };
    // The nondeterministic exception is only the single description value.
    // Apart from that value, the writer's frontmatter shape is fixed; allowing
    // extra or duplicate keys would let an unchecked value shadow the checked
    // one in a downstream YAML consumer.
    if actual_lines.len() != 3
        || actual_lines[0] != expected_name
        || !actual_lines[1].starts_with("description: ")
        || actual_lines[2] != label
    {
        return Ok(false);
    }
    let description = actual_lines[1]
        .strip_prefix("description: ")
        .ok_or_else(|| "local-llm labeled SKILL.md has no description to check".to_string())?;
    let Some(description) = emit::parse_yaml_scalar_literal(description) else {
        return Ok(false);
    };
    let cleaned = toishi::llm::clean_llm_description(&description)
        .map_err(|err| format!("local-llm description failed security gate: {err}"))?;
    if cleaned != description
        || emit::yaml_scalar(&description) != actual_lines[1]["description: ".len()..]
    {
        return Ok(false);
    }
    if actual_body != expected_body {
        return Ok(false);
    }
    Ok(true)
}

fn parse_sources(source: &str) -> Result<(bool, DiffMode, Vec<&str>), String> {
    let mut lines = source.lines();
    let header = lines
        .next()
        .ok_or_else(|| "unsupported source manifest format".to_string())?;
    let (full_source_ids, diff_mode) = match header {
        emit::SOURCES_SHORT => (false, DiffMode::Line),
        emit::SOURCES_FULL => (true, DiffMode::Line),
        other => {
            let parts: Vec<&str> = other.split_whitespace().collect();
            if parts.len() != 3 || parts[0] != emit::SOURCES_V2_PREFIX {
                return Err("unsupported source manifest format".to_string());
            }
            let full = match parts[1] {
                "short" => false,
                "full" => true,
                _ => return Err("unsupported source manifest format".to_string()),
            };
            let mode = DiffMode::parse(parts[2])
                .map_err(|_| "unsupported source manifest format".to_string())?;
            (full, mode)
        }
    };
    let ids: Vec<_> = lines.collect();
    if ids.is_empty()
        || ids.iter().any(|id| {
            !matches!(id.len(), 40 | 64)
                || !id
                    .bytes()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        })
        || ids.windows(2).any(|pair| pair[0] >= pair[1])
    {
        return Err("invalid source manifest: expected sorted, unique full commit IDs".to_string());
    }
    Ok((full_source_ids, diff_mode, ids))
}

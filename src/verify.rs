use std::fs;
use std::io::{self, BufRead, BufReader, Read, Seek};
use std::path::Path;

use toishi::ast::DiffMode;
use toishi::{cluster, collect, emit};

use super::{normalize_patterns, parse_options, Options};

const MAX_SOURCE_HEADER_LEN: usize = 28;
const MAX_SOURCE_ID_LEN: usize = 64;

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

enum LimitedLine {
    End,
    TooLong,
    Line { bytes: Vec<u8>, terminated: bool },
}

fn read_limited_line(reader: &mut impl BufRead, max_len: usize) -> io::Result<LimitedLine> {
    let mut out = Vec::new();
    loop {
        let (available, terminated) = {
            let buf = reader.fill_buf()?;
            if buf.is_empty() {
                return Ok(if out.is_empty() {
                    LimitedLine::End
                } else {
                    LimitedLine::Line {
                        bytes: out,
                        terminated: false,
                    }
                });
            }
            let newline = buf.iter().position(|&b| b == b'\n');
            let take = newline.unwrap_or(buf.len());
            if out.len() + take > max_len {
                return Ok(LimitedLine::TooLong);
            }
            out.extend_from_slice(&buf[..take]);
            (newline.map_or(take, |pos| pos + 1), newline.is_some())
        };
        reader.consume(available);
        if terminated {
            return Ok(LimitedLine::Line {
                bytes: out,
                terminated: true,
            });
        }
    }
}

fn source_read_error(source_path: &Path, err: &io::Error) -> String {
    let hint = if err.kind() == io::ErrorKind::NotFound {
        "; re-mine with a version of Toishi that records source commits"
    } else {
        ""
    };
    format!("cannot read {}: {err}{hint}", source_path.display())
}

fn source_utf8_error(source_path: &Path) -> String {
    format!(
        "cannot read {}: stream did not contain valid UTF-8",
        source_path.display()
    )
}

fn decode_source_line<'a>(bytes: &'a [u8], source_path: &Path) -> Result<&'a str, String> {
    std::str::from_utf8(bytes).map_err(|_| source_utf8_error(source_path))
}

fn utf8_stream_is_valid(reader: &mut impl Read) -> io::Result<bool> {
    let mut pending = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let read = reader.read(&mut buf)?;
        if read == 0 {
            return Ok(pending.is_empty());
        }
        let mut chunk = Vec::with_capacity(pending.len() + read);
        chunk.extend_from_slice(&pending);
        chunk.extend_from_slice(&buf[..read]);
        match std::str::from_utf8(&chunk) {
            Ok(_) => pending.clear(),
            Err(err) if err.error_len().is_some() => return Ok(false),
            Err(err) => pending = chunk[err.valid_up_to()..].to_vec(),
        }
    }
}

fn strip_line_cr(bytes: &mut Vec<u8>, terminated: bool) {
    if terminated && bytes.last() == Some(&b'\r') {
        bytes.pop();
    }
}

fn parse_source_header(header: &str) -> Result<(bool, DiffMode), String> {
    match header {
        emit::SOURCES_SHORT => Ok((false, DiffMode::Line)),
        emit::SOURCES_FULL => Ok((true, DiffMode::Line)),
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
            Ok((full, mode))
        }
    }
}

fn invalid_source_manifest() -> String {
    "invalid source manifest: expected sorted, unique full commit IDs".to_string()
}

fn parse_source_manifest(
    reader: &mut impl BufRead,
    source_path: &Path,
    mut on_id: impl FnMut(&str) -> Result<(), String>,
) -> Result<(bool, DiffMode, usize), String> {
    let header = match read_limited_line(reader, MAX_SOURCE_HEADER_LEN + 1)
        .map_err(|err| source_read_error(source_path, &err))?
    {
        LimitedLine::Line {
            mut bytes,
            terminated,
        } => {
            strip_line_cr(&mut bytes, terminated);
            bytes
        }
        LimitedLine::End | LimitedLine::TooLong => {
            return Err("unsupported source manifest format".to_string());
        }
    };
    let header = decode_source_line(&header, source_path)?;
    let (full_source_ids, diff_mode) = parse_source_header(header)?;

    let mut count = 0usize;
    let mut previous: Option<String> = None;
    loop {
        let bytes = match read_limited_line(reader, MAX_SOURCE_ID_LEN + 1)
            .map_err(|err| source_read_error(source_path, &err))?
        {
            LimitedLine::End => break,
            LimitedLine::TooLong => return Err(invalid_source_manifest()),
            LimitedLine::Line {
                mut bytes,
                terminated,
            } => {
                strip_line_cr(&mut bytes, terminated);
                bytes
            }
        };
        let id = decode_source_line(&bytes, source_path)?;
        if !matches!(id.len(), 40 | 64)
            || !id
                .bytes()
                .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            || previous.as_deref().is_some_and(|prev| prev >= id)
        {
            return Err(invalid_source_manifest());
        }
        on_id(id)?;
        previous = Some(id.to_string());
        count += 1;
    }
    if count == 0 {
        return Err(invalid_source_manifest());
    }
    Ok((full_source_ids, diff_mode, count))
}

fn push_commit_fallible(
    commits: &mut Vec<toishi::Commit>,
    commit: toishi::Commit,
) -> Result<(), String> {
    if commits.len() == commits.capacity() {
        let additional = commits.len().max(16);
        commits
            .try_reserve(additional)
            .map_err(|_| "out of memory while collecting source commits".to_string())?;
    }
    commits.push(commit);
    Ok(())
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

fn verify(name: &str, opts: &Options) -> Result<(usize, bool), String> {
    let dir = opts.out.join(name);
    let source_path = dir.join(emit::SOURCES_FILE);
    let mut source_file =
        fs::File::open(&source_path).map_err(|err| source_read_error(&source_path, &err))?;
    if !utf8_stream_is_valid(&mut source_file)
        .map_err(|err| source_read_error(&source_path, &err))?
    {
        return Err(source_utf8_error(&source_path));
    }
    source_file
        .rewind()
        .map_err(|err| source_read_error(&source_path, &err))?;
    let (full_source_ids, diff_mode, id_count) = {
        let mut reader = BufReader::new(&mut source_file);
        parse_source_manifest(&mut reader, &source_path, |_| Ok(()))?
    };
    source_file
        .rewind()
        .map_err(|err| source_read_error(&source_path, &err))?;
    let skill_path = dir.join("SKILL.md");
    let actual = fs::read(&skill_path)
        .map_err(|err| format!("cannot read {}: {err}", skill_path.display()))?;

    for repo in &opts.repos {
        collect::check_repository(repo).map_err(|err| format!("{}: {err}", repo.display()))?;
    }
    let mut commits = Vec::new();
    let (second_full_source_ids, second_diff_mode, second_id_count) = {
        let mut reader = BufReader::new(&mut source_file);
        parse_source_manifest(&mut reader, &source_path, |id| {
            let mut commit = None;
            for repo in &opts.repos {
                commit = collect::collect_source(repo, id)
                    .map_err(|err| format!("{}: {err}", repo.display()))?;
                if commit.is_some() {
                    break;
                }
            }
            let commit = commit
                .ok_or_else(|| format!("source commit {id} not found in supplied repositories"))?;
            push_commit_fallible(&mut commits, commit)
        })?
    };
    if (second_full_source_ids, second_diff_mode, second_id_count)
        != (full_source_ids, diff_mode, id_count)
    {
        return Err(invalid_source_manifest());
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Read};

    struct TrackingReader<'a> {
        data: &'a [u8],
        position: usize,
    }

    impl<'a> Read for TrackingReader<'a> {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let available = self.data.len() - self.position;
            let take = available.min(out.len());
            out[..take].copy_from_slice(&self.data[self.position..self.position + take]);
            self.position += take;
            Ok(take)
        }
    }

    impl<'a> BufRead for TrackingReader<'a> {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            Ok(&self.data[self.position..])
        }

        fn consume(&mut self, amount: usize) {
            self.position += amount;
        }
    }

    #[test]
    fn utf8_stream_validation_accepts_split_multibyte_and_rejects_invalid() {
        let mut input = b"prefix".to_vec();
        input.extend_from_slice("日本語".as_bytes());
        input.extend_from_slice(&vec![b'x'; 9000]);
        input.extend_from_slice("終".as_bytes());
        let mut reader = Cursor::new(input.as_slice());
        assert!(utf8_stream_is_valid(&mut reader).unwrap());

        for invalid in [b"abc\xffdef".as_slice(), "ok😀".as_bytes()] {
            let truncated = if invalid.contains(&0xff) {
                invalid
            } else {
                &invalid[..invalid.len() - 1]
            };
            let mut reader = Cursor::new(truncated);
            assert!(!utf8_stream_is_valid(&mut reader).unwrap());
        }
    }

    #[test]
    fn source_manifest_stops_at_first_oversized_id_line() {
        let input = format!(
            "{}\n{}\n{}",
            emit::SOURCES_SHORT,
            "a".repeat(128),
            "0".repeat(1024 * 1024)
        );
        let mut reader = TrackingReader {
            data: input.as_bytes(),
            position: 0,
        };
        let err =
            parse_source_manifest(&mut reader, Path::new("sources.txt"), |_| Ok(())).unwrap_err();
        assert_eq!(err, invalid_source_manifest());
        assert_eq!(reader.position, emit::SOURCES_SHORT.len() + 1);
    }

    #[test]
    fn source_manifest_accepts_unterminated_final_id() {
        let input = format!("{}\n{}", emit::SOURCES_SHORT, "a".repeat(40));
        let mut seen = Vec::new();
        let mut reader = Cursor::new(input.as_bytes());
        let (full, mode, count) =
            parse_source_manifest(&mut reader, Path::new("sources.txt"), |id| {
                seen.push(id.to_string());
                Ok(())
            })
            .unwrap();
        assert!(!full);
        assert_eq!(mode, DiffMode::Line);
        assert_eq!(count, 1);
        assert_eq!(seen, vec!["a".repeat(40)]);
    }

    #[test]
    fn source_manifest_crlf_matches_str_lines_behavior() {
        let id = "a".repeat(40);
        let input = format!("{}\r\n{id}\r\n", emit::SOURCES_SHORT);
        let mut reader = Cursor::new(input.as_bytes());
        let (_, _, count) =
            parse_source_manifest(&mut reader, Path::new("sources.txt"), |_| Ok(())).unwrap();
        assert_eq!(count, 1);

        let input = format!("{}\r\n{id}\r", emit::SOURCES_SHORT);
        let mut reader = Cursor::new(input.as_bytes());
        let err =
            parse_source_manifest(&mut reader, Path::new("sources.txt"), |_| Ok(())).unwrap_err();
        assert_eq!(err, invalid_source_manifest());
    }
}

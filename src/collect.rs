//! collect stage: read commit history from a local repository by invoking
//! the system `git` binary as a subprocess.
//!
//! Determinism (spec §1 / §6): git's output depends on the user's gitconfig,
//! locale, and platform, so every invocation pins the environment:
//! `GIT_CONFIG_NOSYSTEM=1`, `LC_ALL=C`, and the `-c` flags
//! quoting, encoding, rename detection, diff algorithm/ordering, submodule,
//! root-commit, signature, prefix, attributes, and fsmonitor hook behavior.
//! No network I/O is performed: `git log` / `git show` operate purely on
//! the local object database.

use crate::{Commit, DiffLine};
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread::JoinHandle;

/// The `-c` configuration pins applied to every git invocation.
const CONFIG_PINS: [(&str, &str); 17] = [
    ("core.quotePath", "false"),
    ("core.autocrlf", "false"),
    ("core.attributesFile", "/dev/null"),
    ("core.fsmonitor", "false"),
    ("diff.algorithm", "myers"),
    ("diff.indentHeuristic", "true"),
    ("diff.renames", "true"),
    ("diff.renameLimit", "1000"),
    ("diff.orderFile", "/dev/null"),
    ("diff.relative", "false"),
    ("diff.submodule", "short"),
    ("diff.ignoreSubmodules", "none"),
    ("diff.mnemonicPrefix", "false"),
    ("diff.noprefix", "false"),
    ("log.showRoot", "true"),
    ("log.showSignature", "false"),
    ("i18n.logOutputEncoding", "UTF-8"),
];

/// Maximum bytes retained from each git output stream. Output past this cap
/// is still drained (so git cannot deadlock on a full pipe) but is discarded
/// instead of kept in memory. The value matches the existing local-LLM output
/// cap (`MAX_LLM_OUTPUT_BYTES` in `llm.rs`).
const MAX_GIT_OUTPUT_BYTES: usize = 1_048_576;

/// Bytes of stderr excerpt embedded in the error when git fails.
const STDERR_EXCERPT_BYTES: usize = 1024;

struct CappedOutput {
    bytes: Vec<u8>,
    exceeded: bool,
}

type CappedCapture = std::io::Result<CappedOutput>;

/// Build a `git` command with the pinned environment for `repo`.
fn git_command(repo: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("LC_ALL", "C")
        .env("GIT_PAGER", "cat")
        .env("PAGER", "cat");
    for (key, value) in CONFIG_PINS {
        cmd.arg("-c").arg(format!("{key}={value}"));
    }
    cmd.arg("-C").arg(repo);
    cmd
}

/// Drain a child pipe into a bounded buffer. The full stream is still read so
/// the child cannot block on a full pipe; `CappedOutput.exceeded` reports
/// whether bytes were discarded.
fn read_capped(mut reader: impl Read) -> CappedCapture {
    let mut output = Vec::new();
    let mut exceeded = false;
    let mut chunk = [0u8; 8192];
    loop {
        let n = reader.read(&mut chunk)?;
        if n == 0 {
            return Ok(CappedOutput {
                bytes: output,
                exceeded,
            });
        }
        let room = MAX_GIT_OUTPUT_BYTES.saturating_sub(output.len());
        let kept = n.min(room);
        output.extend_from_slice(&chunk[..kept]);
        exceeded |= kept < n;
    }
}

fn spawn_capped_reader(reader: impl Read + Send + 'static) -> JoinHandle<CappedCapture> {
    std::thread::spawn(move || read_capped(reader))
}

fn join_capped_reader(
    handle: JoinHandle<CappedCapture>,
    stream: &str,
) -> Result<CappedOutput, String> {
    handle
        .join()
        .map_err(|_| format!("git {stream} reader thread panicked"))?
        .map_err(|e| format!("failed reading git {stream}: {e}"))
}

/// Run git with `args` and return stdout as a String.
fn run_git(repo: &Path, args: &[&str]) -> Result<String, String> {
    let mut child = git_command(repo)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to execute git: {e}"))?;
    let stdout_handle = spawn_capped_reader(child.stdout.take().expect("stdout was piped"));
    let stderr_handle = spawn_capped_reader(child.stderr.take().expect("stderr was piped"));
    let status = child
        .wait()
        .map_err(|e| format!("failed waiting for git: {e}"))?;
    let stdout = join_capped_reader(stdout_handle, "stdout")?;
    let stderr = join_capped_reader(stderr_handle, "stderr")?;

    let command = args.first().copied().unwrap_or("");
    if !status.success() {
        let stderr_text = String::from_utf8_lossy(&stderr.bytes);
        let trimmed = stderr_text.trim();
        let (excerpt, excerpt_truncated) =
            crate::truncate_utf8_at_byte_limit(trimmed, STDERR_EXCERPT_BYTES);
        return Err(format!(
            "git {command} failed: {excerpt}{}",
            if excerpt_truncated || stderr.exceeded {
                "… [stderr truncated]"
            } else {
                ""
            }
        ));
    }
    for (stream, exceeded) in [("stdout", stdout.exceeded), ("stderr", stderr.exceeded)] {
        if exceeded {
            return Err(format!(
                "git {command} {stream} exceeded the {MAX_GIT_OUTPUT_BYTES} byte limit; refusing to use truncated output"
            ));
        }
    }
    // Diffs carry file content in whatever encoding the file used (Latin-1,
    // Shift_JIS, ...). Decode lossily (invalid bytes -> U+FFFD) so one legacy
    // file cannot abort mining the whole history; the mapping is deterministic.
    Ok(String::from_utf8_lossy(&stdout.bytes).into_owned())
}

/// Raw commit metadata before diff parsing.
struct CommitMeta {
    hash: String,
    timestamp: i64,
    subject: String,
}

/// List commit metadata, newest first (git log order).
fn list_commits(repo: &Path) -> Result<Vec<CommitMeta>, String> {
    // %x1f delimits the fixed hash/timestamp fields; the single-line subject
    // is trailing, so control characters in it cannot reshape the record.
    let out = run_git(repo, &["log", "--format=%H%x1f%ct%x1f%s"])?;
    Ok(parse_metadata(&out))
}

fn parse_metadata(out: &str) -> Vec<CommitMeta> {
    let mut metas = Vec::new();
    for record in out.split('\n') {
        if record.is_empty() {
            continue;
        }
        let mut fields = record.splitn(3, '\u{1f}');
        let hash = fields.next().unwrap_or("").trim().to_string();
        let ts_str = fields.next().unwrap_or("0").trim();
        let subject = fields.next().unwrap_or("").to_string();
        if hash.is_empty() {
            continue;
        }
        metas.push(CommitMeta {
            hash,
            timestamp: ts_str.parse::<i64>().unwrap_or(0),
            subject,
        });
    }
    metas
}

/// Parse the unified diff of a single commit (`git show -U0`).
fn commit_diff(repo: &Path, hash: &str) -> Result<Vec<DiffLine>, String> {
    let out = run_git(
        repo,
        &[
            "show",
            "--format=",
            "-U0",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            hash,
            "--",
        ],
    )?;
    Ok(parse_diff(&out))
}

fn commit_path_diff(repo: &Path, hash: &str, pathspecs: &[&str]) -> Result<Vec<DiffLine>, String> {
    let mut args = vec![
        "log",
        "--format=",
        "-p",
        "-U0",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "-1",
        hash,
        "--",
    ];
    args.extend_from_slice(pathspecs);
    let out = run_git(repo, &args)?;
    Ok(parse_diff(&out))
}

fn path_for_sign<'a>(old_path: &'a str, new_path: &'a str, sign: char) -> &'a str {
    let (primary, fallback) = if sign == '-' {
        (old_path, new_path)
    } else {
        (new_path, old_path)
    };
    if primary.is_empty() {
        fallback
    } else {
        primary
    }
}

/// Parse unified-diff text into added/removed lines with their file paths.
pub fn parse_diff(diff: &str) -> Vec<DiffLine> {
    let mut lines = Vec::new();
    let mut old_path = String::new();
    let mut new_path = String::new();
    let mut hunk: Option<HunkState> = None;
    for raw in diff.lines() {
        let mut hunk_line = false;
        if let Some(state) = hunk.as_mut() {
            match raw.as_bytes().first() {
                Some(b' ') if state.old_remaining > 0 && state.new_remaining > 0 => {
                    state.old_remaining -= 1;
                    state.new_remaining -= 1;
                    hunk_line = true;
                }
                Some(b'-') if state.old_remaining > 0 => {
                    state.old_remaining -= 1;
                    let path = path_for_sign(&old_path, &new_path, '-');
                    if !path.is_empty() {
                        lines.push(DiffLine {
                            sign: '-',
                            path: path.to_string(),
                            text: raw[1..].to_string(),
                        });
                    }
                    hunk_line = true;
                }
                Some(b'+') if state.new_remaining > 0 => {
                    state.new_remaining -= 1;
                    let path = path_for_sign(&old_path, &new_path, '+');
                    if !path.is_empty() {
                        lines.push(DiffLine {
                            sign: '+',
                            path: path.to_string(),
                            text: raw[1..].to_string(),
                        });
                    }
                    hunk_line = true;
                }
                Some(b'\\') => {
                    hunk_line = true;
                }
                _ => {}
            }
        }
        if hunk_line {
            continue;
        }
        if hunk.is_some() {
            hunk = None;
        }
        if let Some(state) = parse_hunk_header(raw) {
            hunk = Some(state);
            continue;
        }
        if raw.starts_with("diff --git ") {
            old_path.clear();
            new_path.clear();
            continue;
        }
        if let Some(rest) = raw.strip_prefix("--- ") {
            old_path = parse_diff_path(rest);
            continue;
        }
        if let Some(rest) = raw.strip_prefix("+++ ") {
            new_path = parse_diff_path(rest);
            continue;
        }
        if let Some(text) = raw.strip_prefix('+') {
            let path = path_for_sign(&old_path, &new_path, '+');
            if !path.is_empty() {
                lines.push(DiffLine {
                    sign: '+',
                    path: path.to_string(),
                    text: text.to_string(),
                });
            }
        } else if let Some(text) = raw.strip_prefix('-') {
            let path = path_for_sign(&old_path, &new_path, '-');
            if !path.is_empty() {
                lines.push(DiffLine {
                    sign: '-',
                    path: path.to_string(),
                    text: text.to_string(),
                });
            }
        }
    }
    lines
}

#[derive(Clone, Copy)]
struct HunkState {
    old_remaining: usize,
    new_remaining: usize,
}

fn parse_hunk_header(raw: &str) -> Option<HunkState> {
    let mut parts = raw.split_whitespace();
    if parts.next()? != "@@" {
        return None;
    }
    let old_remaining = parse_hunk_range(parts.next()?, '-')?;
    let new_remaining = parse_hunk_range(parts.next()?, '+')?;
    if parts.next()? != "@@" {
        return None;
    }
    Some(HunkState {
        old_remaining,
        new_remaining,
    })
}

fn parse_hunk_range(range: &str, sign: char) -> Option<usize> {
    let range = range.strip_prefix(sign)?;
    let mut fields = range.split(',');
    fields.next()?.parse::<usize>().ok()?;
    let count = match fields.next() {
        Some(count) => count.parse::<usize>().ok()?,
        None => 1,
    };
    if fields.next().is_some() {
        return None;
    }
    Some(count)
}

/// Decode git's C-style quoted path representation. Returns `None` when the
/// input is not exactly one well-formed quoted string; callers then retain
/// the undecoded text rather than inventing a different path.
fn unquote_git_path(path: &str) -> Option<String> {
    if path.len() < 2 || !path.starts_with('"') || !path.ends_with('"') {
        return None;
    }
    let bytes = &path.as_bytes()[1..path.len() - 1];
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        i += 1;
        let escaped = *bytes.get(i)?;
        let decoded = match escaped {
            b'a' => 0x07,
            b'b' => 0x08,
            b'f' => 0x0c,
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            b'v' => 0x0b,
            b'\\' => b'\\',
            b'"' => b'"',
            b'0'..=b'7' => {
                let mut value = (escaped - b'0') as u16;
                let mut digits = 1;
                while digits < 3 {
                    let Some(&digit @ b'0'..=b'7') = bytes.get(i + 1) else {
                        break;
                    };
                    value = value * 8 + (digit - b'0') as u16;
                    i += 1;
                    digits += 1;
                }
                if value > u8::MAX as u16 {
                    return None;
                }
                value as u8
            }
            _ => return None,
        };
        out.push(decoded);
        i += 1;
    }
    String::from_utf8(out).ok()
}

/// Decode one `---`/`+++` path and strip the `a/` or `b/` prefix git puts on
/// it. `/dev/null` maps to the empty string; the caller uses the opposite
/// side's real path when only one side exists (file creation or deletion).
fn parse_diff_path(p: &str) -> String {
    // When a header path contains a space, git terminates it with one tab
    // (after the closing quote when the path is quoted). That tab is a
    // delimiter, not part of the path; trailing spaces before it are
    // significant and must not be trimmed away.
    let p = p.strip_suffix('\t').unwrap_or(p);
    if p == "/dev/null" {
        return String::new();
    }
    let decoded = if p.starts_with('"') {
        unquote_git_path(p).unwrap_or_else(|| p.to_string())
    } else {
        p.to_string()
    };
    if decoded == "/dev/null" {
        return String::new();
    }
    if let Some(rest) = decoded.strip_prefix("b/") {
        rest.to_string()
    } else if let Some(rest) = decoded.strip_prefix("a/") {
        rest.to_string()
    } else {
        decoded
    }
}

/// Collect all commits of the repository at `repo`, each classified and with
/// its parsed diff.
pub fn collect(repo: &Path) -> Result<Vec<Commit>, String> {
    if !repo.is_dir() {
        return Err(format!(
            "repository path does not exist: {}",
            repo.display()
        ));
    }
    let metas = list_commits(repo)?;
    metas
        .into_iter()
        .map(|meta| read_commit(repo, meta))
        .collect()
}

fn read_commit(repo: &Path, meta: CommitMeta) -> Result<Commit, String> {
    let category = crate::classify::classify(&meta.subject);
    let lines = if category.is_mineable() {
        commit_diff(repo, &meta.hash)?
    } else {
        Vec::new()
    };
    Ok(Commit {
        hash: meta.hash,
        timestamp: meta.timestamp,
        subject: meta.subject,
        category,
        lines,
    })
}

pub fn check_repository(repo: &Path) -> Result<(), String> {
    run_git(repo, &["rev-parse", "--git-dir"]).map(|_| ())
}

/// Collect commits that modify dependency manifest files (`Cargo.toml`,
/// `package.json`, `go.mod`, `pyproject.toml`) along with their diffs.
pub fn collect_manifest_commits(
    repo: &Path,
) -> Result<Vec<crate::staleness::ManifestCommit>, String> {
    if !repo.is_dir() {
        return Err(format!(
            "repository path does not exist: {}",
            repo.display()
        ));
    }
    let mut args = vec!["log", "--format=%H%x1f%ct", "--"];
    args.extend_from_slice(&crate::staleness::MANIFEST_PATHSPECS);
    let out = run_git(repo, &args)?;
    let mut commits = Vec::new();
    for line in out.split('\n') {
        if line.is_empty() {
            continue;
        }
        let mut fields = line.splitn(2, '\u{1f}');
        let hash = fields.next().unwrap_or("").trim().to_string();
        let ts = fields
            .next()
            .unwrap_or("0")
            .trim()
            .parse::<i64>()
            .unwrap_or(0);
        if hash.is_empty() {
            continue;
        }
        let lines = commit_path_diff(repo, &hash, &crate::staleness::MANIFEST_PATHSPECS)?;
        if !lines.is_empty() {
            commits.push(crate::staleness::ManifestCommit {
                hash,
                timestamp: ts,
                lines,
            });
        }
    }
    Ok(commits)
}

pub fn collect_source(repo: &Path, id: &str) -> Result<Option<Commit>, String> {
    if !matches!(id.len(), 40 | 64) || !id.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err("invalid source commit ID".to_string());
    }
    let revision = format!("{id}^{{commit}}");
    let result = git_command(repo)
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            &revision,
        ])
        .output()
        .map_err(|e| format!("failed to execute git: {e}"))?;
    match result.status.code() {
        Some(1) => return Ok(None),
        Some(0) if result.stdout.strip_suffix(b"\n") == Some(id.as_bytes()) => {}
        Some(0) => return Ok(None),
        _ => return Err("git rev-parse failed while resolving a source commit".to_string()),
    }
    let output = run_git(repo, &["show", "-s", "--format=%H%x1f%ct%x1f%s", id, "--"])?;
    let meta = parse_metadata(&output)
        .into_iter()
        .find(|meta| meta.hash == id)
        .ok_or("git returned no metadata for a source commit")?;
    read_commit(repo, meta).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capped_reader_keeps_exact_cap_and_flags_only_overrun() {
        let exact = vec![b'x'; MAX_GIT_OUTPUT_BYTES];
        let captured = read_capped(exact.as_slice()).unwrap();
        assert_eq!(captured.bytes, exact);
        assert!(!captured.exceeded);

        let mut over = exact.clone();
        over.push(b'y');
        let captured = read_capped(over.as_slice()).unwrap();
        assert_eq!(captured.bytes, exact);
        assert!(captured.exceeded);
    }

    #[test]
    fn parse_metadata_timestamp_fallback_pinned() {
        // Pinned by the numeric-field probe (2026-12-10): %ct is emitted
        // by git itself, so an unparseable token is unreachable in
        // practice; the fallback is the epoch (0), and a negative
        // (pre-1970) timestamp is preserved as-is.
        let out = "abc123\u{1f}notanumber\u{1f}subject\ndef456\u{1f}-100\u{1f}old\n";
        let metas = parse_metadata(out);
        assert_eq!(metas.len(), 2);
        assert_eq!(metas[0].timestamp, 0);
        assert_eq!(metas[1].timestamp, -100);
    }

    #[test]
    fn parse_metadata_control_characters_stay_inside_trailing_subject() {
        let injected = "abc123\u{1f}100\u{1f}fix: real\u{1e}aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\u{1f}1\u{1f}fix: fake\ndef456\u{1f}200\u{1f}next\n";
        let metas = parse_metadata(injected);
        assert_eq!(metas.len(), 2);
        assert_eq!(metas[0].hash, "abc123");
        assert_eq!(metas[0].timestamp, 100);
        assert!(metas[0].subject.contains('\u{1e}'));
        assert!(metas[0].subject.contains("fix: fake"));
        assert_eq!(metas[1].hash, "def456");
    }

    #[test]
    fn parse_simple_diff() {
        let diff = "\
diff --git a/src/main.rs b/src/main.rs
--- a/src/main.rs
+++ b/src/main.rs
@@ -1 +1 @@
-old line
+new line
";
        let lines = parse_diff(diff);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].sign, '-');
        assert_eq!(lines[0].text, "old line");
        assert_eq!(lines[0].path, "src/main.rs");
        assert_eq!(lines[1].sign, '+');
        assert_eq!(lines[1].text, "new line");
    }

    #[test]
    fn parse_diff_new_file() {
        let diff = "\
diff --git a/new.txt b/new.txt
--- /dev/null
+++ b/new.txt
@@ -0,0 +1 @@
+hello
";
        let lines = parse_diff(diff);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].path, "new.txt");
    }

    #[test]
    fn parse_diff_deleted_file_uses_old_path() {
        let diff = "\
diff --git a/old.cfg b/old.cfg
deleted file mode 100644
--- a/old.cfg
+++ /dev/null
@@ -1,2 +0,0 @@
-legacy_mode = true
-fallback = on
";
        let lines = parse_diff(diff);
        assert_eq!(lines.len(), 2);
        assert!(lines.iter().all(|line| line.sign == '-'));
        assert!(lines.iter().all(|line| line.path == "old.cfg"));
        assert_eq!(lines[0].text, "legacy_mode = true");
        assert_eq!(lines[1].text, "fallback = on");
    }

    #[test]
    fn parse_diff_decodes_git_quoted_paths() {
        let diff = "\
diff --git \"a/tab\\tname.txt\" \"b/tab\\tname.txt\"
--- \"a/tab\\tname.txt\"
+++ \"b/tab\\tname.txt\"
@@ -1 +1 @@
-old
+new
diff --git \"a/sp ace\\tname.txt\" \"b/sp ace\\tname.txt\"
--- \"a/sp ace\\tname.txt\"\t
+++ \"b/sp ace\\tname.txt\"\t
@@ -1 +1 @@
-old
+new
";
        let lines = parse_diff(diff);
        assert_eq!(lines.len(), 4);
        assert!(
            lines[..2].iter().all(|line| line.path == "tab\tname.txt"),
            "lines: {lines:?}"
        );
        assert!(
            lines[2..]
                .iter()
                .all(|line| line.path == "sp ace\tname.txt"),
            "lines: {lines:?}"
        );
    }

    #[test]
    fn parse_diff_decodes_octal_utf8_paths() {
        let diff = "\
diff --git \"a/uni\\303\\244.txt\" \"b/uni\\303\\244.txt\"
--- \"a/uni\\303\\244.txt\"
+++ \"b/uni\\303\\244.txt\"
@@ -1 +1 @@
-old
+new
";
        let lines = parse_diff(diff);
        assert_eq!(lines.len(), 2);
        assert!(
            lines.iter().all(|line| line.path == "uniä.txt"),
            "lines: {lines:?}"
        );
    }

    #[test]
    fn parse_diff_preserves_trailing_space_in_unquoted_path() {
        let diff = "\
diff --git a/trail.txt  b/trail.txt\x20
--- a/trail.txt \t
+++ b/trail.txt \t
@@ -1 +1 @@
-old
+new
";
        let lines = parse_diff(diff);
        assert_eq!(lines.len(), 2);
        assert!(lines.iter().all(|line| line.path == "trail.txt "));
    }

    #[test]
    fn parse_diff_ignores_headers() {
        let diff = "\
diff --git a/a b/a
--- a/a
+++ b/a
@@ -1,1 +1,1 @@ fn header
 context line
";
        // Context lines (space prefix) and hunk headers are not collected.
        assert!(parse_diff(diff).is_empty());
    }

    #[test]
    fn parse_diff_keeps_removed_line_that_looks_like_header() {
        let diff = "\
diff --git a/q.sql b/q.sql
--- a/q.sql
+++ b/q.sql
@@ -1,2 +1 @@
--- foo
 SELECT 1;
";
        let lines = parse_diff(diff);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].sign, '-');
        assert_eq!(lines[0].text, "-- foo");
        assert_eq!(lines[0].path, "q.sql");
    }

    #[test]
    fn parse_diff_keeps_added_line_that_looks_like_header() {
        let diff = "\
diff --git a/notes.md b/notes.md
--- a/notes.md
+++ b/notes.md
@@ -1 +1,2 @@
 keep
+++ b/x
";
        let lines = parse_diff(diff);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].sign, '+');
        assert_eq!(lines[0].text, "++ b/x");
        assert_eq!(lines[0].path, "notes.md");
    }

    #[test]
    fn parse_diff_resumes_header_parsing_after_hunk() {
        let diff = "\
diff --git a/a b/a
--- a/a
+++ b/a
@@ -1 +1 @@
-old a
+new a
diff --git a/b b/b
--- a/b
+++ b/b
@@ -1 +1 @@
-old b
+new b
";
        let lines = parse_diff(diff);
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0].path, "a");
        assert_eq!(lines[1].path, "a");
        assert_eq!(lines[2].path, "b");
        assert_eq!(lines[3].path, "b");
    }

    #[test]
    fn parse_diff_malformed_hunk_header_falls_back_to_headers() {
        let diff = "\
diff --git a/a b/a
--- a/a
+++ b/a
@@ malformed
diff --git a/b b/b
--- a/b
+++ b/b
+new
";
        let lines = parse_diff(diff);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].sign, '+');
        assert_eq!(lines[0].text, "new");
        assert_eq!(lines[0].path, "b");
    }

    // The hunk-order probe (2026-12-10) pinned the assumptions below.
    // parse_diff is fed only git output (`git show` / `git log -p`, both
    // -U0 with --no-ext-diff/--no-textconv) at its two call sites, and git
    // always emits hunks in ascending order with counts that exactly match
    // the hunk body. The parser therefore never has to defend against
    // reordered or inconsistent hunks; these tests pin what it actually
    // relies on so a future change to the parser (or a new call site
    // feeding it non-git text) notices the shift.

    #[test]
    fn parse_diff_hunk_order_follows_input_pinned() {
        // Swapping two hunks of one file changes only the emission order
        // (which follows the input); the collected set of lines is the
        // same. Downstream pairing in staleness pairs removed/added lines
        // in diff order, so this order guarantee is git's, not the
        // parser's.
        let normal = "\
diff --git a/f.rs b/f.rs
--- a/f.rs
+++ b/f.rs
@@ -1,1 +1,1 @@
-old1
+new1
@@ -10,1 +10,1 @@
-old2
+new2
";
        let swapped = "\
diff --git a/f.rs b/f.rs
--- a/f.rs
+++ b/f.rs
@@ -10,1 +10,1 @@
-old2
+new2
@@ -1,1 +1,1 @@
-old1
+new1
";
        let key = |l: &DiffLine| (l.sign, l.path.clone(), l.text.clone());
        let a: Vec<_> = parse_diff(normal).iter().map(key).collect();
        let b: Vec<_> = parse_diff(swapped).iter().map(key).collect();
        assert_eq!(a[0].2, "old1");
        assert_eq!(b[0].2, "old2");
        let mut a_sorted = a.clone();
        let mut b_sorted = b.clone();
        a_sorted.sort();
        b_sorted.sort();
        assert_eq!(a_sorted, b_sorted);
    }

    #[test]
    fn parse_diff_hunk_start_numbers_ignored_pinned() {
        // Only the hunk counts drive the state machine; the start line
        // numbers are parsed (and must be numeric) but discarded, so
        // decreasing or absurd starts produce identical output.
        let normal = "\
diff --git a/f.rs b/f.rs
--- a/f.rs
+++ b/f.rs
@@ -1,1 +1,1 @@
-old1
+new1
@@ -5,1 +5,1 @@
-old2
+new2
";
        let weird = "\
diff --git a/f.rs b/f.rs
--- a/f.rs
+++ b/f.rs
@@ -99,1 +3,1 @@
-old1
+new1
@@ -2,1 +500,1 @@
-old2
+new2
";
        let key = |l: &DiffLine| (l.sign, l.path.clone(), l.text.clone());
        let a: Vec<_> = parse_diff(normal).iter().map(key).collect();
        let b: Vec<_> = parse_diff(weird).iter().map(key).collect();
        assert_eq!(a, b);
        assert_eq!(a.len(), 4);
    }

    #[test]
    fn parse_diff_overlapping_hunk_ranges_pinned() {
        // Overlapping ranges are not special: each hunk is consumed by
        // its declared counts alone.
        let diff = "\
diff --git a/f.rs b/f.rs
--- a/f.rs
+++ b/f.rs
@@ -1,2 +1,2 @@
-old1
+new1
@@ -1,2 +1,2 @@
-old2
+new2
";
        let lines = parse_diff(diff);
        assert_eq!(lines.len(), 4);
        assert!(lines.iter().all(|l| l.path == "f.rs"));
    }

    #[test]
    fn parse_diff_count_overrun_stops_at_file_boundary_pinned() {
        // A hunk header that over-declares its counts cannot bleed into
        // the next file: the `diff --git` line matches no hunk-content
        // arm, so it ends the hunk and the next file parses normally.
        // (Git never over-declares; this pins why trusting the counts is
        // safe for git-shaped input.)
        let diff = "\
diff --git a/f.rs b/f.rs
--- a/f.rs
+++ b/f.rs
@@ -1,1 +1,2 @@
-old1
+new1
diff --git a/g.rs b/g.rs
--- a/g.rs
+++ b/g.rs
@@ -1,1 +1,1 @@
-oldg
+newg
";
        let lines = parse_diff(diff);
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[2].path, "g.rs");
        assert_eq!(lines[2].text, "oldg");
        assert_eq!(lines[3].path, "g.rs");
        assert_eq!(lines[3].text, "newg");
    }
}

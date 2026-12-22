# Toishi — Feature Map

Measured from the current code (branch state at map creation:
`Cargo.toml` version 0.1.0; `.claude-plugin/plugin.json` version 0.2.0 —
the two version strings differ, both are recorded as found).
Every identifier below was confirmed to exist by grep/reading the source.
Normative behavior is in `spec.md`; this map is the navigation layer on
top of it.

Toishi is a zero-dependency, local-first Rust CLI: it mines verified
human git commits (fix/feat), clusters recurring change patterns, passes
them through a security gate, and emits Agent Skills (`SKILL.md` +
`registry.jsonl`). There is no UI; the "surface" is the CLI, the library
modules, the output files, and the Claude Code plugin hooks.

## 1. Feature list

### 1.1 CLI commands (entry: `src/main.rs` `run()`)

| Command | Entry point | Purpose | Notes |
|---|---|---|---|
| `toishi mine` | `cmd_mine()` → `mine()` in `src/main.rs` | Mine one or more local repos and emit skills | Pipeline: collect → classify → sanitize → normalize/fingerprint → cluster → gate → emit |
| `toishi list` | `cmd_list()` in `src/main.rs` | Print skills recorded in `<out>/registry.jsonl` | Columns: SKILL / CONFIDENCE / LAST VERIFIED / STABILITY / USED / SUCCESS / STATUS; the registry is read line-by-line in a validation pass before a streaming display pass; stored strings are control-stripped at the display boundary |
| `toishi verify <skill>` | `verify::run()` in `src/verify.rs` (binary-local `mod verify`) | Replay the skill's recorded source commits and compare the regenerated `SKILL.md` byte-for-byte | Read-only; never writes files; needs `<out>/<skill>/sources.txt` |
| `toishi --help` / `-h` / `help` | `USAGE` const in `src/main.rs` | Print usage | Exit 0 |

### 1.2 CLI options (parser: `parse_options()` in `src/main.rs`)

| Option | Applies to | Default | Validation |
|---|---|---|---|
| `--repo <path>` | mine, verify (required, repeatable) | — | Missing → usage error (exit 2). Multiple repos are pooled and deduplicated by full commit ID |
| `--out <dir>` | all | `toishi-out` (`DEFAULT_OUT`) | — |
| `--support <n>` | mine only | `3` (`cluster::DEFAULT_SUPPORT`) | Must parse as a positive integer; `0` is rejected |
| `--diff-mode line\|ast` | mine only | `line` (`DiffMode::Line`, `DiffMode::parse` in `src/ast.rs`) | Unknown mode → error |
| `--stale-days <n>` | mine only | `365` (`staleness::DEFAULT_STALE_DAYS`) | Non-negative integer; `0` disables inactivity decay |
| `--llm-cmd <cmd>` | mine only | none | Empty/whitespace-only value is rejected |

Exit codes (spec §5): `0` success (including a zero-skill result, with
the reason printed), `1` runtime error, `2` usage error, `3` candidates
existed but the security gate rejected all of them.

### 1.3 Output files (writer: `emit::write_outputs` in `src/emit.rs`)

| Path | Content |
|---|---|
| `<out>/registry.jsonl` | One JSON record per skill, sorted by skill name: `skill`, `confidence`, `last_verified`, `stability`, `usage_count`, `success_rate` (plus `stale` / `stale_reason` when stale) |
| `<out>/rejected.jsonl` | Gate rejections as `{"candidate": "...", "reason": "..."}` (only when rejections exist) |
| `<out>/<skill-name>/SKILL.md` | Frontmatter (`name`, `description`, optionally `description_source: local-llm`) + pattern body |
| `<out>/<skill-name>/sources.txt` | Header line (`toishi-sources-v1 short` / `toishi-sources-v1 full` for line mode; `toishi-sources-v2 <short\|full> ast` for AST mode), then every full source commit ID, ascending |

### 1.4 Library modules (entry: `src/lib.rs`)

| Module | Key public identifiers | Role |
|---|---|---|
| `collect` | `collect`, `collect_manifest_commits`, `collect_source`, `check_repository`, `parse_diff` | Runs the system `git` with pinned env (`GIT_CONFIG_NOSYSTEM=1`, `GIT_ALLOW_PROTOCOL=""`, `GIT_NO_LAZY_FETCH=1`, `GIT_NO_REPLACE_OBJECTS=1`, `LC_ALL=C`, `GIT_PAGER=cat`, `PAGER=cat`) and 17 `-c` pins (`CONFIG_PINS`) covering quoting, encoding, rename detection, diff algorithm/ordering, submodule, root-commit, signature, prefix, attributes, and fsmonitor behavior; metadata is one `%H`/`%ct`/`%s` record per line, with `0x1F` delimiting only the fixed fields and the subject trailing so subject control characters cannot reshape records; manifest scanning enumerates `%H`/`%ct` records then fetches each commit's path-restricted diff; other diffs via `git show -U0`; lossy UTF-8 decoding |
| `classify` | `classify`, `strip_prefix`, `Category::{Fix, Feat, Other}`, `Category::is_mineable` | Conventional-Commits prefix first, then keyword fallback (EN fix 8 / feat 6 words; JA fix 6 / feat 5 words); fix keywords win over feat |
| `sanitize` | `sanitize_subject`, `sanitize_line`, `redact_secrets`, `is_secret_token`, `shannon_entropy`, `preprocess`, `strip_controls`, `blocklist_hit` | Security gate: full-width→half-width folding, zero-width/bidi removal, email/@mention stripping, secret redaction to `⟨R⟩`, instruction-override blocklist (EN 12 phrases, JA 6 phrases) |
| `normalize` | `normalize_line`, `fingerprint`, `fnv1a_64`, `STRING_PLACEHOLDER` (`⟨S⟩`), `NUMBER_PLACEHOLDER` (`⟨N⟩`) | String/numeric literals → placeholders, whitespace collapse; FNV-1a 64-bit fingerprint of `sign + text` |
| `ast` | `normalize_commit_ast`, `DiffMode::{Line, Ast}`, `DiffMode::parse` | Zero-dependency structural normalization: comment stripping, balanced-delimiter joining, identifier alpha-renaming, code-motion cancellation |
| `cluster` | `cluster`, `candidates`, `jaccard`, `Cluster::support`, `JACCARD_THRESHOLD`, `DEFAULT_SUPPORT` | Greedy clustering against each cluster's representative set in ascending commit-hash order |
| `emit` | `build_skills`, `build_skills_with_mode`, `replay_skill`, `write_outputs`, `registry_line`, `rejection_line`, `parse_registry`, `validate_registry_line`, `write_registry_display_row`, `display_safe`, `slugify`, `is_valid_skill_name`, `initial_confidence`, `sources_header`, `apply_staleness` | Builds `SKILL.md` (trigger-rich description from imperative phrase + identifiers + path glob), registry/rejected lines; removes stale outputs on re-mine |
| `staleness` | `detect_dep_bumps`, `evaluate_staleness`, `ManifestCommit`, `DepBump`, `MANIFEST_PATHSPECS` | Breaking-bump detection over 4 manifest pathspecs (`**/Cargo.toml`, `**/package.json`, `**/go.mod`, `**/pyproject.toml`) + repo-relative inactivity decay |
| `llm` | `refine_skills`, `run_local_llm`, `build_prompt`, `clean_llm_description`, `apply_refined_description`, `LOCAL_LLM_SOURCE` (`"local-llm"`) | Optional `--llm-cmd` description refinement (stdin → stdout); output is re-checked by the security gate and labeled `description_source: local-llm` |
| (lib root) | `Commit`, `DiffLine`, `NormLine`, `CommitPattern`, `date_from_unix`, `json_escape` | Shared types; civil-from-days date conversion (no date crate) |

### 1.5 Claude Code plugin (distribution)

| Piece | Identifier | Behavior |
|---|---|---|
| Plugin manifest | `.claude-plugin/plugin.json` | name `toishi`, version `0.2.0` |
| Hook registration | `hooks/hooks.json` | `PostToolUse` (matcher `Bash`) and `Stop`, each running `hooks/toishi-hook.sh` with a 30 s timeout |
| Hook script | `hooks/toishi-hook.sh post-tool-use\|stop` | Re-mines only when `HEAD` changed since the marker file `.git/toishi-last-head`; non-commit Bash payloads are a no-op |
| Hook env vars | `TOISHI_BIN` (default `toishi`), `TOISHI_OUT` (default `<repo>/toishi-out`), `TOISHI_SUPPORT` (3), `TOISHI_DIFF_MODE` (line), `TOISHI_STALE_DAYS` (365), `TOISHI_LLM_CMD` (unset) | Defaults measured from the script |

## 2. Core flow — first success

"First success" = a `mine` run that emits at least one skill, followed
by a `list` and a `verify` that reproduces it. Steps counted from the
code and README (design values); the measured run below confirms the
path end to end.

| # | Operation | Identifier / command |
|---|---|---|
| 1 | Build | `cargo build --release` (only runtime prerequisite: `git` on `PATH`) |
| 2 | Mine a repo | `toishi mine --repo <path>` → stdout report (`scanned …` / `found …` / `emitted …`) |
| 3 | Inspect the result | `toishi list` (reads `<out>/registry.jsonl` line-by-line without retaining the whole file) |
| 4 | Replay-check one skill | `toishi verify <skill-name> --repo <path>` → `verified <name>: reproduced SKILL.md from N source commits`, exit 0 |

Measured run (2026-12-12, this repository mined with the debug build of
itself, output to a temp dir):

- `mine --repo .` (defaults): `scanned 35 commits (16 fix, 3 feat, 16
  other)`, `found 13 distinct change patterns; 0 met support >= 3`,
  exit 0 — the zero-skill outcome with its reason printed, as designed.
- `mine --repo . --support 1`: `13 met support >= 1`, **13 skills
  emitted**, exit 0; each skill directory contained `SKILL.md` +
  `sources.txt`.
- `list`: printed all 13 skills (confidence `0.333` = 1/(1+2)).
- `verify <first skill> --repo .`: `verified …: reproduced SKILL.md
  from 1 source commits`, exit 0.

Not measured: mining a large third-party repository end to end, and the
plugin hook firing inside a live Claude Code session (the hook path is
covered by the integration test
`claude_code_plugin_hook_mines_on_commit_and_skips_unchanged_head`).

## 3. Limits and constants

All values measured from the source (file → identifier).

| Item | Value | Source |
|---|---|---|
| Default support threshold | 3 commits (`--support` minimum 1) | `cluster::DEFAULT_SUPPORT`; `parse_options` in `src/main.rs` |
| Cluster similarity threshold | Jaccard ≥ 0.5 against the representative set | `cluster::JACCARD_THRESHOLD` |
| Initial confidence | `support / (support + 2)` (support 1 → 0.333, 3 → 0.600, 8 → 0.800), printed `{:.3}` | `emit::initial_confidence` |
| Skill name length | ≤ 64 chars, lowercase ASCII letters/digits/hyphens; collisions get `-2`, `-3`, … | `emit::MAX_NAME_LEN`, `emit::slugify` |
| Description length | ≤ 200 chars | `emit::MAX_DESCRIPTION_LEN` |
| SKILL.md body | ≤ 40 lines | `emit::MAX_BODY_LINES` |
| Secret detection | token ≥ 12 chars (`SECRET_MIN_LEN`), letters+digits, Shannon entropy ≥ 3.5 (`SECRET_ENTROPY_THRESHOLD`) → replaced by `⟨R⟩` | `src/sanitize.rs` |
| Blocklist size | EN 12 phrases / JA 6 phrases; a hit rejects the whole candidate | `BLOCKLIST_EN`, `BLOCKLIST_JA` in `src/sanitize.rs` |
| Dep-bump decay | confidence × 0.5 (`DEP_BUMP_DECAY`) on breaking bumps (major, or 0.x minor) | `src/staleness.rs` |
| Inactivity decay | × 0.75 (`INACTIVITY_DECAY`) after `DEFAULT_STALE_DAYS` = 365 days relative to repo HEAD (0 disables) | `src/staleness.rs` |
| Confidence floor | 0.100 (`MIN_CONFIDENCE`) for both decays | `src/staleness.rs` |
| LLM output retention | child stdout capped at 1,048,576 bytes (`MAX_LLM_OUTPUT_BYTES`, 1 MiB); stderr excerpt in errors ≤ 1,024 bytes (`STDERR_EXCERPT_BYTES`) | `src/llm.rs` |
| git output retention | each child stdout/stderr capped at 1,048,576 bytes (`MAX_GIT_OUTPUT_BYTES`, 1 MiB); oversized output is an explicit error rather than silently truncated; stderr excerpt in errors ≤ 1,024 bytes (`STDERR_EXCERPT_BYTES`) | `src/collect.rs` |
| Default output dir | `toishi-out` | `DEFAULT_OUT` in `src/main.rs` |
| Dependencies | none (std only); `Cargo.toml` `[dependencies]` is empty | `Cargo.toml` |
| Hook timeout | 30 s per hook | `hooks/hooks.json` |

## 4. How to verify this map

- **Test suite**: `cargo test --offline` — current measurement: lib unit
  tests 109 passed, integration tests 34 passed, bin unit tests 4 passed,
  doc tests 0 (147 total, 0 failed). Includes the determinism check (byte-identical
  output across two runs on a fixture repo) in `tests/integration.rs`.
- **CLI surface**: compare §1.1/§1.2 against the `USAGE` const in
  `src/main.rs` and `parse_options()`.
- **Constants**: re-grep the identifiers in §3, e.g.
  `grep -rn "JACCARD_THRESHOLD\|DEFAULT_SUPPORT\|MAX_LLM_OUTPUT_BYTES\|MAX_GIT_OUTPUT_BYTES" src/`.
- **Core flow**: re-run §2 against any local repo:
  `toishi mine --repo <path> --support 1`, then `toishi list`, then
  `toishi verify <skill> --repo <path>`; all three must exit 0.

# Toishi (砥石)

**Mine your verified human git history. Distill recurring change patterns
into Agent Skills.**

Toishi is a local-first Rust CLI that reads the fix/feature commits of a
git repository — changes a human already verified by committing them —
finds the change patterns that recur, and writes them out as
[Agent Skills](https://agentskills.io) (`SKILL.md`) plus a JSONL skill
registry with confidence scores.

```console
$ toishi mine --repo ~/src/myproject
scanned 370 commits (32 fix, 243 feat, 95 other)
found 272 distinct change patterns; 1 met support >= 2
emitted 1 skill(s) to toishi-out
  - add-aria-labels-and-keyboard-accessibility-to-node-components
```

## Why "verified human commits"?

Agent-session learning (e.g. Anthropic's *Dreaming* for managed agents)
extracts patterns from **agent session logs** and applies them
automatically. That has a known weakness: self-generated skills are
prompt-sensitive — small wording changes flip whether they help.

Toishi starts from the opposite end: **your git history**. A `fix:`
commit is a problem→solution pair that a human diagnosed, implemented,
and accepted. Patterns that recur across such commits are procedures
worth keeping — and Toishi distills them into deterministic,
reviewable skill files instead of silently rewriting an agent's memory.

| | Toishi | Session-learning systems |
|---|---|---|
| Source | Verified human commits | Agent session logs |
| Trust | Human-validated changes | Self-generated summaries |
| Output | `SKILL.md` + `registry.jsonl`, byte-identical per input | Internal notes, auto-applied |
| Network | **None** | Cloud service |

## Install

Requires a Rust toolchain and a `git` binary on `PATH`.

```console
$ cargo build --release
$ cp target/release/toishi ~/.local/bin/
```

There are no dependencies — `Cargo.toml` is empty below the package
metadata, and the binary talks only to your local repositories.

## Usage

```console
# Mine a repository (default: patterns need >= 3 commits)
toishi mine --repo <path> [--out <dir>] [--support <n>] [--diff-mode line|ast] [--stale-days <n>] [--llm-cmd <cmd>]

# Pool recurring changes across explicitly selected local repositories
toishi mine --repo ~/src/app-one --repo ~/src/app-two --out ./toishi-out

# Structural / AST diffing (handles renamed variables, multi-line splits, moved code)
toishi mine --repo ~/src/myproject --diff-mode ast

# Optional, explicitly-labeled local-LLM description refinement (stdin -> stdout)
toishi mine --repo ~/src/myproject --llm-cmd "ollama run llama3.2"

# Show what was mined (including staleness status)
toishi list [--out <dir>]

# Reproduce one generated skill from the recorded commits (read-only)
toishi verify <skill> --repo <path> [--repo <path> ...] [--out <dir>]
```

Output layout:

```
toishi-out/
├── registry.jsonl            # one record per skill
├── rejected.jsonl            # gate rejections with reasons (if any)
└── <skill-name>/
    ├── SKILL.md              # frontmatter (name, description) + pattern body
    └── sources.txt           # complete set of source commit IDs for replay
```

Each `SKILL.md` carries a trigger-rich description (built from the
commits' imperative subjects, identifiers in the diff, and a path
glob), a normalized representative diff — string/number literals become
`⟨S⟩`/`⟨N⟩`, secret-looking tokens become `⟨R⟩` — and its source
commits, so every skill is auditable back to the history it came from.

Combined mining counts each Git commit ID only once, so shared history and
duplicate checkouts do not inflate support. Combined skills show full commit
IDs instead of shortened IDs, without embedding local repository paths.
Reordering the same inputs produces identical artifacts. Select only
repositories whose change patterns you intend to combine and review together.

`verify` uses the complete list in `sources.txt`, including sources
omitted from the readable skill summary. Supply local repositories that
together contain the recorded commits. Verification checks that the
on-disk `SKILL.md` matches a fresh replay without changing any files;
it does not establish that the skill is safe, signed, or applicable to
the current checkout. Older outputs without `sources.txt` need re-mining.

### Zero skills is a valid result

Small, single-author repositories have sparse pattern recurrence (the
mining literature measures ~8–21% within-project recurrence for fixes).
If nothing reaches the support threshold, Toishi says so, explains why,
and exits 0:

```console
$ toishi mine --repo ~/src/small-repo
scanned 41 commits (9 fix, 12 feat, 20 other)
found 18 distinct change patterns; 0 met support >= 3
0 skills emitted (not an error):
  reason: the largest recurring pattern has support 2, below the
  threshold 3; ... try --support 2 or a larger history
```

### Exit codes

| Code | Meaning |
|---|---|
| 0 | Success (including zero-skill results) |
| 1 | Runtime error (bad repository, git failure, I/O) |
| 2 | Usage error |
| 3 | Candidates existed but the security gate rejected all of them |

## Guarantees

- **Deterministic**: same repository + same configuration →
  byte-identical output. Git is invoked with a pinned environment
  (`GIT_CONFIG_NOSYSTEM=1`, `LC_ALL=C`, fixed `-c` flags), processing
  order is hash-sorted, and output dates come from commit timestamps —
  never from the wall clock. Verified by the integration test suite.
- **Local-first**: no network I/O. Your history never leaves the
  machine.
- **Zero-dependency**: the Rust standard library is the whole supply
  chain.
- **Safety gate**: commit text is untrusted (it lands inside files an
  agent will read as instructions), so subjects are stripped of emails
  and @mentions, secret-looking tokens (Shannon entropy ≥ 3.5) are
  redacted, and instruction-override phrases (EN/JA, with full-width
  and zero-width evasion handling) reject the whole candidate — with
  the reason recorded in `rejected.jsonl`. A blocklist has principled
  limits (homoglyphs, encodings); see `spec.md` §4. Review emitted
  skills before adopting them.

## Claude Code Plugin

This repository ships as a Claude Code plugin (`.claude-plugin/plugin.json` +
`hooks/hooks.json` + `hooks/toishi-hook.sh`) with `PostToolUse` (after `git
commit`) and `Stop` hooks. The hook tracks `.git/toishi-last-head` so it only
re-mines when `HEAD` changes, and writes emitted skills to `toishi-out/` (or
`$TOISHI_OUT`) for owner review without modifying existing files.

```console
$ claude --plugin-dir /path/to/Toishi
```

Hook behavior can be tuned with `TOISHI_BIN`, `TOISHI_OUT`, `TOISHI_SUPPORT`,
`TOISHI_DIFF_MODE`, `TOISHI_STALE_DAYS`, and `TOISHI_LLM_CMD`.

## Limitations

- **Sparse histories yield few or zero skills.** This is expected on
  small repositories; combine compatible local repositories, lower
  `--support`, use `--diff-mode ast`, or wait for history to accrue.
- **Zero-dependency structural diff.** `--diff-mode ast` uses a
  stdlib-only language-aware structural parser (alpha-renaming, comment
  stripping, balanced-delimiter joining, and code-motion cancellation)
  rather than C-linked tree-sitter grammars, preserving the zero-dependency
  supply chain.
- **Classification is heuristic** outside Conventional Commits repos
  (EN/JA keyword fallback).
- **Confidence is a frequency prior** (`support / (support + 2)`), decayed
  on breaking dependency bumps (`0.5×`) or repo-relative inactivity
  (`0.75×`, configurable via `--stale-days`). Source replay does not alter
  confidence.

## Status

All v0.1.x and v0.2 roadmap items are implemented:
- Cross-repository mining and `verify` source replay
- Claude Code plugin + `PostToolUse`/`Stop` hook distribution
- Event-driven staleness (major / `0.x` minor dependency bumps in `Cargo.toml`,
  `package.json`, `go.mod`, `pyproject.toml`) + repo-relative inactivity decay
- Zero-dependency structural AST diff mode (`--diff-mode ast`)
- Optional, explicitly-labeled local-LLM description refinement (`--llm-cmd`)

The full specification lives in [`spec.md`](spec.md).

## License

MIT — see [`LICENSE`](LICENSE).

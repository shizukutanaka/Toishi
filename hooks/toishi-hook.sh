#!/usr/bin/env sh
# Claude Code PostToolUse / Stop hook for Toishi.
#
# Mines the current project repository into TOISHI_OUT (default: <repo>/toishi-out)
# whenever HEAD changes, leaving emitted skills for the owner to review.
# Always exits 0 so hook failures never block a Claude Code session.

set -u

EVENT="${1:-stop}"
REPO="${CLAUDE_PROJECT_DIR:-$(pwd)}"
TOISHI_BIN="${TOISHI_BIN:-toishi}"
TOISHI_OUT="${TOISHI_OUT:-$REPO/toishi-out}"
TOISHI_SUPPORT="${TOISHI_SUPPORT:-3}"
TOISHI_DIFF_MODE="${TOISHI_DIFF_MODE:-line}"
TOISHI_STALE_DAYS="${TOISHI_STALE_DAYS:-365}"

# In PostToolUse mode, only proceed when the Bash tool ran a git commit.
if [ "$EVENT" = "post-tool-use" ]; then
    PAYLOAD=""
    if [ ! -t 0 ]; then
        PAYLOAD="$(cat)"
    fi
    case "$PAYLOAD" in
        *"git commit"*|*"git merge"*|*"git cherry-pick"*) ;;
        *) exit 0 ;;
    esac
fi

# Verify binary is available.
if [ ! -x "$TOISHI_BIN" ] && ! command -v "$TOISHI_BIN" >/dev/null 2>&1; then
    exit 0
fi

# Verify target directory is a git repository with at least one commit.
GIT_DIR="$(git -C "$REPO" rev-parse --absolute-git-dir 2>/dev/null)" || exit 0
HEAD_SHA="$(git -C "$REPO" rev-parse --verify HEAD 2>/dev/null)" || exit 0

MARKER="$GIT_DIR/toishi-last-head"
if [ -f "$MARKER" ] && [ "$(cat "$MARKER" 2>/dev/null)" = "$HEAD_SHA" ]; then
    exit 0
fi

if [ -n "${TOISHI_LLM_CMD:-}" ]; then
    "$TOISHI_BIN" mine \
        --repo "$REPO" \
        --out "$TOISHI_OUT" \
        --support "$TOISHI_SUPPORT" \
        --diff-mode "$TOISHI_DIFF_MODE" \
        --stale-days "$TOISHI_STALE_DAYS" \
        --llm-cmd "$TOISHI_LLM_CMD" >/dev/null 2>&1
    STATUS=$?
else
    "$TOISHI_BIN" mine \
        --repo "$REPO" \
        --out "$TOISHI_OUT" \
        --support "$TOISHI_SUPPORT" \
        --diff-mode "$TOISHI_DIFF_MODE" \
        --stale-days "$TOISHI_STALE_DAYS" >/dev/null 2>&1
    STATUS=$?
fi

if [ "$STATUS" -eq 0 ] || [ "$STATUS" -eq 3 ]; then
    printf '%s\n' "$HEAD_SHA" > "$MARKER" 2>/dev/null || true
fi

exit 0

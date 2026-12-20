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
# Scan bounded chunks with a small overlap instead of copying the payload
# into a shell variable. The sentinel keeps trailing newlines visible to the
# command substitution; a truly empty chunk means EOF.
if [ "$EVENT" = "post-tool-use" ]; then
    if [ -t 0 ]; then
        exit 0
    fi
    PAYLOAD_MATCH=0
    TAIL=""
    while :; do
        CHUNK="$(dd bs=1048576 count=1 2>/dev/null; printf x)"
        CHUNK="${CHUNK%x}"
        [ -n "$CHUNK" ] || break
        WINDOW="$TAIL$CHUNK"
        case "$WINDOW" in
            *"git commit"*|*"git merge"*|*"git cherry-pick"*)
                PAYLOAD_MATCH=1
                break
                ;;
        esac
        TAIL=$(printf '%s' "$WINDOW" | tail -c 64)
    done
    [ "$PAYLOAD_MATCH" -eq 1 ] || exit 0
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

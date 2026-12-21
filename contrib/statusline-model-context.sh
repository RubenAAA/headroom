#!/usr/bin/env bash
# Context segment for the Claude Code statusline, for any routed model.
#
# Claude Code sends no usable `context_window` for a routed model, so the
# `ctx:` segment in statusline-usage-dump.sh never fires there. The proxy sees
# every turn's full transcript (each Anthropic turn resends it whole), serves
# the newest routed turn at /model-context, and reads the model's label and
# context window from its registry (handlers/model_catalog.rs in the Headroom
# checkout); this script renders that.
#
# With --segment, prints ONLY the context part (for appending to an existing
# statusline) and prints NOTHING when the proxy is unreachable, has never seen
# a turn for this model, or the snapshot has gone stale — zero statusline
# space unless you are actually using a routed model.
#
# Shows: savant ctx:223.8k/4096.0k, or ctx:223.8k for a model the registry
# does not know yet.
#
# Optional first argument after --segment is the active model name (the
# `/model` alias). The proxy resolves it to the upstream model and returns
# only that model's turns, so switching models never shows the old one's
# reading.
#
# Optional second argument is the Claude Code session id (the statusline JSON's
# `session_id`). The proxy then returns only that session's newest turn, so
# parallel sessions and subagents do not overwrite each other's reading.
# Without it the snapshot is the newest routed turn of any session.
# Standalone, both are read from the statusline JSON on stdin.
set -u

CONTEXT_URL="${HEADROOM_MODEL_CONTEXT_URL:-http://127.0.0.1:8787/model-context}"
# Beyond this the snapshot describes a session you have probably moved on from.
STALE_AFTER="${HEADROOM_MODEL_CONTEXT_STALE_AFTER:-900}"

segment_only=0
if [ "${1:-}" = "--segment" ]; then
    segment_only=1
    shift
fi
active_model="${1:-}"
session_id="${2:-}"
input=""
if [ "$segment_only" -eq 0 ]; then
    input=$(cat 2>/dev/null || true)
    [ -n "$session_id" ] || session_id=$(printf '%s' "$input" | jq -r '.session_id // empty' 2>/dev/null)
    [ -n "$active_model" ] || active_model=$(printf '%s' "$input" | jq -r '.model.id // empty' 2>/dev/null)
fi

command -v jq >/dev/null 2>&1 || exit 0
snapshot=$(curl -s --max-time 1 -G \
    --data-urlencode "session=$session_id" \
    --data-urlencode "model=$active_model" \
    "$CONTEXT_URL" 2>/dev/null) || exit 0
[ -n "$snapshot" ] || exit 0

observed=$(printf '%s' "$snapshot" | jq -r '.observed_at // empty' 2>/dev/null)
[ -n "$observed" ] && [ "$observed" != "null" ] || exit 0

age=$(printf '%s' "$snapshot" | jq -r '.age_seconds // 0' 2>/dev/null)
[ "$age" -le "$STALE_AFTER" ] 2>/dev/null || exit 0

used=$(printf '%s' "$snapshot" | jq -r '.input_tokens // empty' 2>/dev/null)
[ -n "$used" ] && [ "$used" != "null" ] || exit 0
size=$(printf '%s' "$snapshot" | jq -r '.context_window // empty' 2>/dev/null)
label=$(printf '%s' "$snapshot" | jq -r '.label // empty' 2>/dev/null)

fmt_tokens() {
    local n=$1
    if [ "$n" -ge 1000 ] 2>/dev/null; then
        awk -v n="$n" 'BEGIN{printf "%.1fk", n/1000}'
    else
        printf "%d" "$n" 2>/dev/null || printf '%s' "$n"
    fi
}

segment="ctx:$(fmt_tokens "$used")"
if [ -n "$size" ] && [ "$size" != "null" ]; then
    segment="$segment/$(fmt_tokens "$size")"
fi
[ -n "$label" ] && segment="$label $segment"

if [ "$segment_only" -eq 1 ]; then
    printf '%s\n' "$segment"
else
    model=$(printf '%s' "$input" | jq -r '.model.display_name // empty' 2>/dev/null)
    [ -n "$model" ] && printf '%s | ' "$model"
    printf '%s\n' "$segment"
fi

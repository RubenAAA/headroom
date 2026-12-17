#!/bin/bash
# quota-guard.sh: refuse a Codex or OpenCode Go subagent, or an `agy` run,
# while that backend's quota is known to be spent, and remember when
# Antigravity says it is.
#
# On 2026-12-15 about ten subagent launches went to Codex after its weekly
# plan quota ran out; each learned it again from a 429 and sat in retries.
# The proxy knew the reset all along. It now serves each backend's state at
# GET /quota (crates/headroom-proxy/src/handlers/quota.rs); this hook reads
# it before the launch.
#
# Legs:
#   PreToolUse (Agent|Task)  subagent_type codex-*, deepseek*, or savant*
#                            with no `model` override (a model override sends
#                            the agent to a Claude alias) is blocked (exit 2)
#                            while /quota says that backend is exhausted.
#   PreToolUse (Bash)        a command that starts `agy` is blocked while
#                            Antigravity is exhausted.
#   PostToolUse / PostToolUseFailure (Bash)
#                            a command that ran `agy` and printed
#                            `AGY_ERROR: {... 429 ... Resets in 19h19m40s.}`
#                            records the reset in <quota dir>/antigravity.json.
#                            agy talks to Google directly, never through the
#                            proxy, so this is the only way the proxy learns.
#   quota-guard.sh --record-agy FILE...
#                            the same parse for agy output that went to a file
#                            (`agy ... > out 2>&1`); the file's mtime is when
#                            the reset was counted from.
#
# <quota dir> is $HEADROOM_QUOTA_DIR, else $XDG_STATE_HOME/headroom/quota
# (~/.local/state/headroom/quota); the proxy reads the same place. The
# endpoint is $HEADROOM_QUOTA_URL, else http://127.0.0.1:${HEADROOM_PORT:-8787}/quota.
#
# Override: HEADROOM_QUOTA_GUARD=off in the hook's environment, or in the
# Bash command itself. Never blocks on its own errors: proxy down, no jq, bad
# JSON all exit 0.

export PATH="$HOME/.local/bin:/usr/local/bin:/usr/bin:/bin:${PATH:-}"
command -v jq >/dev/null 2>&1 || exit 0
[ "${HEADROOM_QUOTA_GUARD:-}" = off ] && exit 0

QUOTA_DIR="${HEADROOM_QUOTA_DIR:-${XDG_STATE_HOME:-$HOME/.local/state}/headroom/quota}"
QUOTA_URL="${HEADROOM_QUOTA_URL:-http://127.0.0.1:${HEADROOM_PORT:-8787}/quota}"
AGY_FILE="$QUOTA_DIR/antigravity.json"

utc() { date -u -d "@$1" '+%Y-%m-%d %H:%M UTC' 2>/dev/null || date -u -r "$1" '+%Y-%m-%d %H:%M UTC' 2>/dev/null || echo "$1"; }

# "Resets in 94h43m8s" (also d) -> seconds, or nothing.
resets_in_secs() {
  local spec d h m s
  spec=$(printf '%s' "$1" | grep -oE 'Resets in ([0-9]+d)?([0-9]+h)?([0-9]+m)?([0-9]+s)?' | head -1)
  spec=${spec#Resets in }
  [ -n "$spec" ] || return 1
  d=$(printf '%s' "$spec" | grep -oE '[0-9]+d' | tr -d d)
  h=$(printf '%s' "$spec" | grep -oE '[0-9]+h' | tr -d h)
  m=$(printf '%s' "$spec" | grep -oE '[0-9]+m' | tr -d m)
  s=$(printf '%s' "$spec" | grep -oE '[0-9]+s' | tr -d s)
  echo $(( ${d:-0} * 86400 + ${h:-0} * 3600 + ${m:-0} * 60 + ${s:-0} ))
}

# Text holding an agy quota error, observed at $2 (unix) -> antigravity.json.
record_agy() {
  local text=$1 seen=$2 secs line
  case "$text" in *AGY_ERROR*) ;; *) return 0 ;; esac
  line=$(printf '%s\n' "$text" | grep -m1 'AGY_ERROR')
  case "$line" in *429* | *RESOURCE_EXHAUSTED* | *quota*) ;; *) return 0 ;; esac
  secs=$(resets_in_secs "$line") || return 0
  mkdir -p "$QUOTA_DIR" 2>/dev/null && chmod 700 "$QUOTA_DIR" 2>/dev/null
  local tmp
  tmp=$(mktemp "$QUOTA_DIR/.antigravity.XXXXXX" 2>/dev/null) || return 0
  jq -n --argjson until $(( seen + secs )) --argjson seen "$seen" \
    --arg msg "$(printf '%s' "$line" | cut -c1-400)" \
    '{backend: "antigravity", exhausted_until: $until, observed_at: $seen, message: $msg}' \
    >"$tmp" 2>/dev/null && chmod 600 "$tmp" && mv -f "$tmp" "$AGY_FILE"
  rm -f "$tmp" 2>/dev/null
  return 0
}

if [ "${1:-}" = --record-agy ]; then
  shift
  for f in "$@"; do
    [ -r "$f" ] || continue
    record_agy "$(cat "$f")" "$(stat -c %Y "$f" 2>/dev/null || date +%s)"
  done
  exit 0
fi

INPUT=$(cat) || exit 0
EVENT=$(printf '%s' "$INPUT" | jq -r '.hook_event_name // empty' 2>/dev/null)
TOOL=$(printf '%s' "$INPUT" | jq -r '.tool_name // empty' 2>/dev/null)

# Heredoc bodies are data, not commands: `python3 - <<'EOF'` followed by a
# line `  agy --x ...` (an edit script, a test fixture) must not count as an
# agy run. Drops every line after a `<<WORD` / `<<-WORD` / `<<'WORD'` opener
# up to its terminator; the opener line itself is kept.
strip_heredocs() {
  awk '
    term != "" { t = $0; if (dash) sub(/^\t+/, "", t); if (t == term) term = ""; next }
    {
      print
      if (match($0, /<<-?[ \t]*["\047]?[A-Za-z_][A-Za-z0-9_]*["\047]?/)) {
        h = substr($0, RSTART, RLENGTH); dash = (h ~ /^<<-/)
        gsub(/^<<-?[ \t]*|["\047]/, "", h); term = h
      }
    }'
}

# Does this Bash command start agy? Split on shell separators; a segment
# counts when agy leads it after env assignments and wrappers, so
# `cd x && timeout 600 agy -p ...` and `bash -c 'agy ...'` count while
# `grep agy notes.md` does not.
# Split a command into segments on shell separators (&& || ; | ( ) ` $( and
# newlines) outside quotes only, so `grep -E "x|agy"` stays one segment.
split_segments() {
  awk 'BEGIN { RS = "\001" } {
    n = length($0); q = ""; out = ""
    for (i = 1; i <= n; i++) {
      c = substr($0, i, 1); c2 = substr($0, i, 2)
      if (q != "") { out = out c; if (c == q) q = ""; continue }
      if (c == "\047" || c == "\"") { q = c; out = out c; continue }
      if (c2 == "&&" || c2 == "||" || c2 == "$(") { out = out "\n"; i++; continue }
      if (c == ";" || c == "|" || c == "(" || c == ")" || c == "`" || c == "\n") { out = out "\n"; continue }
      out = out c
    }
    printf "%s\n", out
  }'
}

runs_agy() {
  local seg g w inner
  while IFS= read -r seg; do
    g=$(printf '%s' "$seg" | tr -s ' \t' ' ' | sed 's/^ //; s/ $//')
    while :; do
      w=${g%% *}
      case "$w" in
        [A-Za-z_]*=*) g=${g#* } ;;
        sudo | nohup | exec | command | env | time | setsid | nice) g=${g#* } ;;
        timeout) g=${g#* }; g=${g#* } ;;
        bash | sh | zsh)
          case "$g" in
            *" -c "*)
              # the -c script is a command line of its own: unquote it and check it whole
              inner=${g#* -c }
              case "$inner" in \'*) inner=${inner#\'}; inner=${inner%\'} ;; \"*) inner=${inner#\"}; inner=${inner%\"} ;; esac
              runs_agy "$inner" && return 0
              g="" ; break ;;
            *) break ;;
          esac ;;
        *) break ;;
      esac
      [ "$g" = "$w" ] && break
    done
    w=${g%% *}; w=${w#[\"\']}; w=${w%[\"\']}
    [ "${w##*/}" = agy ] && return 0
  done < <(printf '%s\n' "$1" | strip_heredocs | split_segments)
  return 1
}

if [ "$TOOL" = Bash ]; then
  CMD=$(printf '%s' "$INPUT" | jq -r '.tool_input.command // empty' 2>/dev/null)
  case "$CMD" in *HEADROOM_QUOTA_GUARD=off*) exit 0 ;; esac
  runs_agy "$CMD" || exit 0
  if [ "$EVENT" = PreToolUse ]; then
    [ -r "$AGY_FILE" ] || exit 0
    UNTIL=$(jq -r '.exhausted_until // empty' "$AGY_FILE" 2>/dev/null)
    [[ "$UNTIL" =~ ^[0-9]+$ ]] || exit 0
    [ "$UNTIL" -gt "$(date +%s)" ] || exit 0
    echo "Antigravity quota exhausted until $(utc "$UNTIL"); use another family or wait. (quota-guard: agy reported it; HEADROOM_QUOTA_GUARD=off in the command skips this check)" >&2
    exit 2
  fi
  # PostToolUse / PostToolUseFailure: the output (or error) carries AGY_ERROR.
  OUT=$(printf '%s' "$INPUT" | jq -r '[.tool_response.stdout?, .tool_response.stderr?, .error?, (.tool_response | strings)] | map(select(. != null)) | join("\n")' 2>/dev/null)
  record_agy "$OUT" "$(date +%s)"
  exit 0
fi

if [ "$EVENT" = PreToolUse ] && { [ "$TOOL" = Agent ] || [ "$TOOL" = Task ]; }; then
  TYPE=$(printf '%s' "$INPUT" | jq -r '.tool_input.subagent_type // empty' 2>/dev/null)
  MODEL=$(printf '%s' "$INPUT" | jq -r '.tool_input.model // empty' 2>/dev/null)
  case "$TYPE" in
    codex-* | codex) BACKEND=codex; LABEL="Codex" ;;
    deepseek | deepseek-* | savant | savant-*) BACKEND=opencode_go; LABEL="OpenCode Go" ;;
    *) exit 0 ;;
  esac
  [ -z "$MODEL" ] || exit 0
  QUOTA=$(curl -s -m 2 "$QUOTA_URL" 2>/dev/null) || exit 0
  STATE=$(printf '%s' "$QUOTA" | jq -r ".backends.$BACKEND.state // empty" 2>/dev/null)
  [ "$STATE" = exhausted ] || exit 0
  UNTIL=$(printf '%s' "$QUOTA" | jq -r ".backends.$BACKEND.exhausted_until // empty" 2>/dev/null)
  [[ "$UNTIL" =~ ^[0-9]+$ ]] || exit 0
  [ "$UNTIL" -gt "$(date +%s)" ] || exit 0
  echo "$LABEL quota exhausted until $(utc "$UNTIL"); use another family or wait. (quota-guard: from the headroom proxy's /quota; launch $TYPE again after the reset)" >&2
  exit 2
fi
exit 0

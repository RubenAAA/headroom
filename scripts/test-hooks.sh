#!/usr/bin/env bash
# Contract test for two Claude hooks: docker-autostart.sh (when it starts
# Docker) and ticket-gate.sh (which Bash calls it treats as a ticket write).
# Runs each hook with a temp HOME and fake docker/systemctl/uname binaries, so
# nothing real starts and nothing is filed. Exit 0 with "ok" lines, else the
# first failing case.
set -euo pipefail

REPO_DIR=$(cd "$(dirname "$0")/.." && pwd)
HOOKS="$REPO_DIR/contrib/claude/hooks"
T=$(mktemp -d "${TMPDIR:-/tmp}/headroom-hooks-test.XXXXXX")
trap 'rm -rf "$T"' EXIT
export HOME="$T/home" XDG_RUNTIME_DIR="$T/run"
mkdir -p "$HOME" "$XDG_RUNTIME_DIR" "$T/bin"
unset WSL_DISTRO_NAME WSL_INTEROP HEADROOM_REPO YOUTRACK_TOKEN

fail() { echo "FAIL: $*" >&2; exit 1; }
ok() { echo "ok: $*"; }

# ── docker-autostart ────────────────────────────────────────────────────────
# The fake engine is "up" once systemctl has been asked to start it.
cat >"$T/bin/docker" <<EOF
#!/bin/sh
[ "\$1" = info ] && [ -f "$T/engine-up" ]
EOF
cat >"$T/bin/systemctl" <<EOF
#!/bin/sh
echo "\$@" >>"$T/systemctl.calls"
touch "$T/engine-up"
EOF
cat >"$T/bin/uname" <<'EOF'
#!/bin/sh
case "$1" in -s) echo Linux ;; -r) echo 6.0.0-generic ;; *) echo Linux ;; esac
EOF
chmod +x "$T/bin/"*

docker_hook() { # event session message -> stdout+stderr in $OUT, status in $RC
  local input
  input=$(jq -nc --arg e "$1" --arg s "$2" --arg m "$3" \
    '{hook_event_name:$e,session_id:$s,last_assistant_message:$m}')
  RC=0
  OUT=$(printf '%s' "$input" | PATH="$T/bin:$PATH" bash "$HOOKS/docker-autostart.sh" 2>&1) || RC=$?
}
engine_down() { rm -f "$T/engine-up" "$T/systemctl.calls"; }

engine_down
docker_hook Stop s1 "Docker is not needed for this change."
[[ $RC -eq 0 && -z $OUT && ! -f "$T/systemctl.calls" ]] || fail "incidental mention started Docker (rc=$RC out=$OUT)"
ok "an incidental mention does not start Docker"

docker_hook Stop s1 "Next run \`docker ps\` to see the container."
[[ $RC -eq 2 && $OUT == *"started automatically"* && -f "$T/systemctl.calls" ]] ||
  fail "a docker command did not start the engine (rc=$RC out=$OUT)"
ok "a docker command with the engine down starts it and continues once"

engine_down
docker_hook Stop s1 "Then docker compose up."
[[ $RC -eq 0 && ! -f "$T/systemctl.calls" ]] || fail "second Stop in one turn started Docker again (rc=$RC)"
ok "the per-session marker suppresses a repeat"

docker_hook UserPromptSubmit s1 ""
docker_hook Stop s1 "Then docker compose up."
[[ $RC -eq 2 ]] || fail "the marker survived the next prompt (rc=$RC)"
ok "the next prompt clears the marker"

touch "$T/engine-up"
docker_hook Stop s2 "Run docker ps."
[[ $RC -eq 0 && -z $OUT ]] || fail "a running engine still produced output (rc=$RC out=$OUT)"
ok "a running engine is left alone"

# ── ticket-gate ─────────────────────────────────────────────────────────────
# YouTrack is unconfigured here, so a call the gate would divert reports
# "TICKET WORKER NOT STARTED" and one it lets through says nothing.
: >"$T/transcript.jsonl"
export HEADROOM_REPO="$REPO_DIR"
ticket_hook() { # bash command [session] -> $OUT, $RC
  local input
  input=$(jq -nc --arg c "$1" --arg t "$T/transcript.jsonl" --arg s "${2:-t1}" \
    '{hook_event_name:"PreToolUse",tool_name:"Bash",session_id:$s,cwd:"/tmp",
      transcript_path:$t,tool_input:{command:$c}}')
  RC=0
  OUT=$(printf '%s' "$input" | bash "$HOOKS/ticket-gate.sh" 2>&1) || RC=$?
}
diverts() { [[ $OUT == *"TICKET WORKER NOT STARTED"* || $RC -eq 2 ]]; }

ticket_hook "curl -X POST https://yt.example/api/issues -d @body.json"
diverts || fail "curl -X POST to the tracker was not treated as a write (rc=$RC out=$OUT)"
ticket_hook "curl https://yt.example/api/issues -d @body.json"
diverts || fail "curl -d without -X was not treated as a write (rc=$RC out=$OUT)"
ok "tracker writes are recognised, including curl -d without -X"

ticket_hook "curl -s https://yt.example/api/issues?fields=id"
[[ $RC -eq 0 && -z $OUT ]] || fail "a tracker read was diverted (rc=$RC out=$OUT)"
ticket_hook "curl -d q=1 https://example.com/search"
[[ $RC -eq 0 && -z $OUT ]] || fail "a non-tracker POST was diverted (rc=$RC out=$OUT)"
ticket_hook "$(printf 'cat > notes.md <<EOF\nyoutrack summary and description\nEOF')"
[[ $RC -eq 0 && -z $OUT ]] || fail "a heredoc that only names the tracker was diverted (rc=$RC out=$OUT)"
ticket_hook "curl -X POST https://yt.example/api/issues/PROJ-12/comments -d @c.json"
[[ $RC -eq 0 && -z $OUT ]] || fail "a comment on an existing issue was diverted (rc=$RC out=$OUT)"
ok "reads, other hosts, heredocs and existing-issue work pass through"

# -d belongs to curl only in curl's own pipeline segment: reading the token
# with `tr -d` and then GETting the tracker is a read. An issue id held in a
# variable is still an existing issue.
ticket_hook "T=\$(cat ~/.config/youtrack/token | tr -d '\n'); curl -sS \"\$D/api/issues?query=x\" -H \"Authorization: Bearer \$T\""
[[ $RC -eq 0 && -z $OUT ]] || fail "tr -d next to a tracker read was diverted (rc=$RC out=$OUT)"
ticket_hook "cut -d' ' -f1 youtrack-ids.txt"
[[ $RC -eq 0 && -z $OUT ]] || fail "cut -d on a tracker-named file was diverted (rc=$RC out=$OUT)"
ticket_hook "curl -sS -X POST \"\$D/api/issues/\$k/comments\" --data @c.json"
[[ $RC -eq 0 && -z $OUT ]] || fail "a comment on an issue id in a variable was diverted (rc=$RC out=$OUT)"
ok "tr -d, cut -d and issue ids in variables are not filings"

# A read of a filed ticket was diverted twice: the token's `$(tr -d ...)`
# sat inside curl's own arguments, and the base URL held the /api part.
ticket_hook "curl -s -H \"Authorization: Bearer \$(tr -d '\n' < ~/.config/youtrack/token)\" \"\$D/api/issues?fields=id\""
[[ $RC -eq 0 && -z $OUT ]] || fail "a tr -d inside curl's arguments read as -d (rc=$RC out=$OUT)"
ticket_hook "curl -s \"\${D%/}/issues/ANL-1963?fields=summary\" -o /tmp/x.json"
[[ $RC -eq 0 && -z $OUT ]] || fail "a read of an existing issue under a variable base was diverted (rc=$RC out=$OUT)"
ticket_hook "curl -s -H \"Authorization: Bearer \$(tr -d '\n' <tok)\" https://yt.example/api/issues -d \"\$(cat body.json)\""
diverts || fail "a create with its body in \$(...) was not treated as a write (rc=$RC out=$OUT)"
ok "a \$(tr -d ...) in curl's arguments and an /issues/<id> read are not filings"

ticket_hook "$(printf 'curl -sS -X POST "https://yt.example/api/issues?fields=id" \\\n  -H "Content-Type: application/json" \\\n  --data @body.json')"
diverts || fail "a create split over continuation lines was not treated as a write (rc=$RC out=$OUT)"
ticket_hook "T=\$(tr -d '\n' <tok); curl https://yt.example/api/issues -d @body.json"
diverts || fail "a create after a tr -d segment was not treated as a write (rc=$RC out=$OUT)"
ok "creates still divert across continuation lines and after other segments"

# -G turns --data into query parameters on a GET. A search for the id of a
# filed ticket was once diverted and started a second filing worker.
ticket_hook "curl -s -G \"\$D/api/issues\" --data-urlencode \"query=created: Today\" -H \"Authorization: Bearer \$T\""
[[ $RC -eq 0 && -z $OUT ]] || fail "a curl -G search was treated as a write (rc=$RC out=$OUT)"
ticket_hook "curl -s -X GET https://yt.example/api/issues --data-urlencode 'query=x'"
[[ $RC -eq 0 && -z $OUT ]] || fail "a curl -X GET search was treated as a write (rc=$RC out=$OUT)"
ticket_hook "curl -g https://yt.example/api/issues -d @body.json"
diverts || fail "curl -g (globoff, not --get) hid a create (rc=$RC out=$OUT)"
ticket_hook "curl -G https://yt.example/api/issues --data-urlencode q=x; curl https://yt.example/api/issues -d @body.json"
diverts || fail "a GET in one segment hid a create in the next (rc=$RC out=$OUT)"
ok "curl -G and -X GET searches are reads; -g and later segments are not"

# A prompt that asks for a filing is diverted; one that posts a report to an
# existing ticket is not. YOUTRACK_TOKEN is unset, so a match prints
# "TICKET DIVERT NOT STARTED" and a non-match prints nothing.
PROMPTS=0
ticket_prompt() { # prompt [session] -> $OUT, $RC (new session by default: the warning is once per session)
  local input
  PROMPTS=$((PROMPTS + 1))
  input=$(jq -nc --arg p "$1" --arg t "$T/transcript.jsonl" --arg s "${2:-p$PROMPTS}" \
    '{hook_event_name:"UserPromptSubmit",session_id:$s,cwd:"/tmp",
      transcript_path:$t,prompt:$p}')
  RC=0
  OUT=$(printf '%s' "$input" | bash "$HOOKS/ticket-gate.sh" 2>&1) || RC=$?
}
for p in "file the ticket" "create a youtrack issue" "file it in youtrack"; do
  ticket_prompt "$p"
  [[ $OUT == *"TICKET DIVERT"* ]] || fail "filing prompt '$p' was not diverted (rc=$RC out=$OUT)"
done
ok "prompts that ask for a ticket are diverted"

for p in \
  "push both branches and open the merge requests. post the YouTrack report" \
  "post the youtrack report on ANL-1426" \
  "post the issue summary as a comment"; do
  ticket_prompt "$p"
  [[ $RC -eq 0 && -z $OUT ]] || fail "report prompt '$p' was diverted (rc=$RC out=$OUT)"
done
ok "posting a report is not filing a ticket"

# YOUTRACK_PROJECT_MAP routes a mapped directory and everything below it, not
# a sibling that shares the leading characters. A fake worker stands in for
# ticket_file.py; the routed id is read back from .ticket.project.
mkdir -p "$T/repo/contrib/offload-workers" "$HOME/.config/offload-workers"
printf 'import sys\nsys.exit(0 if "--check-backend" in sys.argv else 1)\n' \
  >"$T/repo/contrib/offload-workers/ticket_file.py"
cat >"$HOME/.config/offload-workers/env" <<'EOF'
YOUTRACK_URL=https://yt.example
YOUTRACK_PROJECT_MAP=/w/alpha=0-1,/w/alpha/inner=0-2,/w/beta/=0-3
EOF
routed() { # cwd -> project id the hook wrote for a "file the ticket" prompt, or empty
  local sid="route${1//\//_}"  # per cwd: routed runs in a subshell, so a counter would not advance
  jq -nc --arg c "$1" --arg t "$T/transcript.jsonl" --arg s "$sid" \
    '{hook_event_name:"UserPromptSubmit",session_id:$s,cwd:$c,
      transcript_path:$t,prompt:"file the ticket"}' |
    YOUTRACK_TOKEN=test HEADROOM_REPO="$T/repo" bash "$HOOKS/ticket-gate.sh" >/dev/null 2>&1 || true
  cat "$HOME/.local/state/offload-workers/$sid.ticket.project" 2>/dev/null || true
}
for c in "/w/alpha 0-1" "/w/alpha/x/y/z 0-1" "/w/alpha/inner/deep 0-2" \
         "/w/beta 0-3" "/w/beta/x 0-3" "/w/alpha-old " "/w/other "; do
  got=$(routed "${c% *}")
  [[ $got == "${c##* }" ]] || fail "cwd ${c% *} routed to '$got', want '${c##* }'"
done
rm -f "$HOME/.config/offload-workers/env"
ok "the project map routes a directory and its children, not its siblings"

# A filing-shaped command starts the worker only after the user asked for a
# ticket in the same session. Unarmed it is blocked and no worker starts, so
# a matcher misfire cannot file anything. "TICKET WORKER NOT STARTED" below
# means the hook tried to start one (YOUTRACK_TOKEN is unset here).
FILING="curl -X POST https://yt.example/api/issues -d @body.json"
STATE="$HOME/.local/state/offload-workers"
ticket_hook "$FILING" u1
[[ $RC -eq 2 && $OUT == *"TICKET WRITE BLOCKED"* ]] || fail "an unarmed filing was not blocked (rc=$RC out=$OUT)"
[[ ! -e $STATE/u1.ticket.diverted && ! -e $STATE/u1.ticket.failed ]] || fail "an unarmed filing tried to start the worker"
ticket_prompt "don't file the ticket yet" n1
ticket_hook "$FILING" n1
[[ $RC -eq 2 && $OUT == *"TICKET WRITE BLOCKED"* ]] || fail "a refused filing armed the session (rc=$RC out=$OUT)"
ok "an unarmed filing is blocked and starts no worker"

ticket_prompt "file the ticket" a1
ticket_hook "$FILING" a1
[[ $OUT == *"TICKET WORKER NOT STARTED"* ]] || fail "an armed filing did not reach the worker (rc=$RC out=$OUT)"
ok "after \"file the ticket\" a filing goes to the worker"

# A finished, failed run is relayed on the next prompt, once. Before, the
# session heard of it only by asking again.
touch "$STATE/f1.ticket.diverted" "$STATE/f1.ticket.done"
echo "no ticket filed (YouTrack shows none); worker said: hm" >"$STATE/f1.ticket.failed"
ticket_prompt "what happened?" f1
[[ $OUT == *"TICKET WORKER FAILED: no ticket filed"* ]] || fail "a failed run was not relayed (rc=$RC out=$OUT)"
ticket_prompt "and now?" f1
[[ -z $OUT ]] || fail "a failed run was relayed twice (out=$OUT)"
ok "a failed run is relayed on the next prompt, once"

# Text the harness injects is not the user asking. A cross-session message
# that quoted the phrase once started a retry in the session it reached.
ticket_prompt "$(printf '<cross-session-message from="x">\nif anyone says "file the ticket" there\n</cross-session-message>')" c1
[[ -z $OUT && ! -e $STATE/c1.ticket.armed ]] || fail "a cross-session message armed the session (out=$OUT)"
ticket_prompt "$(printf '<task-notification>done</task-notification>\nfile the ticket')" c2
[[ $OUT == *"TICKET DIVERT"* ]] || fail "a filing prompt after a notification was not diverted (out=$OUT)"
ok "injected cross-session text does not arm; the user's own words still do"

# A session with ticket state from before the stamp existed is backdated to
# that state, not stamped at the retry, so the lookup still sees what an
# earlier run filed.
touch -d @1000000 "$STATE/b1.ticket.done"
ticket_prompt "file the ticket" b1
[[ $(stat -c %Y "$STATE/b1.ticket.first-attempt") == 1000000 ]] ||
  fail "first attempt stamped at $(stat -c %Y "$STATE/b1.ticket.first-attempt"), want 1000000"
ok "the first attempt is backdated to the session's oldest ticket state"

# ── scrub-secrets ───────────────────────────────────────────────────────────
# A secret-store read passes only when its output goes to a file. A `>` in
# quoted text is not a redirect: it once let a sed or awk pipe print values.
scrub() { # command -> $RC
  RC=0
  jq -nc --arg c "$1" '{tool_input:{command:$c}}' | bash "$HOOKS/scrub-secrets.sh" >/dev/null 2>&1 || RC=$?
}
SSM="aws ssm get-parameter --name p --with-decryption"
for c in "$SSM | grep '^base_url='" "$SSM | sed -E 's/=.*/=<redacted>/'" \
         "$SSM | awk '\$1>0'" "$SSM > /dev/stdout" "$SSM 2>&1"; do
  scrub "$c"
  [[ $RC -eq 2 ]] || fail "a secret-store read that prints was let through: $c"
done
for c in "$SSM > /tmp/p.json" "$SSM >/tmp/p.json 2>&1" "$SSM --query 'a>b' > \"/tmp/p q.json\""; do
  scrub "$c"
  [[ $RC -eq 0 ]] || fail "a secret-store read into a file was blocked: $c"
done
ok "secret-store reads pass only into a file; quoted > is not a redirect"

# ── review-gate ─────────────────────────────────────────────────────────────
# Arming pins the MR from the last review command's own args, never from an
# unrelated !NNN elsewhere in the transcript, and never guesses between two.
review_prompt() { # session command-args -> state files under $HOME
  local sid="$1" args="$2" uuid="${3:-u-$RANDOM}"
  jq -nc --arg u "$uuid" --arg a "$args" \
    '{type:"user",uuid:$u,message:{role:"user",content:
      ("<command-message>gitlab-review</command-message>\n<command-name>/gitlab-review</command-name>\n<command-args>" + $a + "</command-args>")}}' \
    >>"$T/review-$sid.jsonl"
  jq -nc --arg s "$sid" --arg t "$T/review-$sid.jsonl" \
    '{hook_event_name:"UserPromptSubmit",session_id:$s,cwd:"/tmp",transcript_path:$t,
      prompt:"<command-name>/gitlab-review</command-name>"}' |
    bash "$HOOKS/review-gate.sh" >/dev/null 2>&1 || true
}
REVIEW_STATE="$HOME/.local/state/offload-workers"

# An unrelated !99 earlier in the transcript is not this command's MR.
jq -nc '{type:"assistant",uuid:"a0",message:{role:"assistant",content:[{type:"text",text:"see !99 for context"}]}}' >"$T/review-r1.jsonl"
review_prompt r1 "!42"
[[ $(cat "$REVIEW_STATE/r1.armed-mr" 2>/dev/null) == 42 ]] || fail "review arming did not pin MR 42 from the command args"
ok "review arming pins the MR from the command args"

review_prompt r2 "!7 and !8"
[[ -f "$REVIEW_STATE/r2.armed" && -z $(cat "$REVIEW_STATE/r2.armed-mr") ]] ||
  fail "two MRs in the args were not left unpinned"
ok "two MRs in the args are not guessed between"

review_prompt r3 "https://git.example/g/p/-/merge_requests/311"
[[ $(cat "$REVIEW_STATE/r3.armed-mr" 2>/dev/null) == 311 ]] || fail "an MR URL was not pinned"
ok "an MR URL is pinned"

# An explicit poster call passes alone, but not as the front half of a chain
# that also writes to GitLab by another route.
review_tool() { # session bash-command -> $RC, $OUT
  RC=0
  OUT=$(jq -nc --arg s "$1" --arg t "$T/review-r1.jsonl" --arg c "$2" \
    '{hook_event_name:"PreToolUse",tool_name:"Bash",session_id:$s,cwd:"/tmp",
      transcript_path:$t,tool_input:{command:$c}}' | bash "$HOOKS/review-gate.sh" 2>&1) || RC=$?
}
review_tool r1 "bash $REPO_DIR/contrib/offload-workers/review-post.sh --approve $REVIEW_STATE/r1.draft.json"
[[ $RC -eq 0 ]] || fail "a lone --approve call was blocked (rc=$RC out=$OUT)"
review_tool r1 "bash review-post.sh --note 42 abc 'one line'"
[[ $RC -eq 0 ]] || fail "a lone --note call was blocked (rc=$RC out=$OUT)"
review_tool r1 "bash review-post.sh --note 42 abc x; curl -X POST https://git.example/api/v4/projects/1/merge_requests/42/notes -d body=hi"
[[ $RC -eq 2 ]] || fail "a chained direct GitLab write rode on a --note call (rc=$RC out=$OUT)"
review_tool r1 "curl -X POST https://git.example/api/v4/projects/1/merge_requests/42/notes -d body=hi"
[[ $RC -eq 2 ]] || fail "a direct GitLab write was not blocked (rc=$RC out=$OUT)"
ok "poster calls pass alone; a chained direct write is blocked"

# ── ticket_file.py ──────────────────────────────────────────────────────────
# A fake ai-youtrack CLI. MC spells types with an emoji and has a Platform
# field; ANL has neither. A search for the owner's tickets finds the one
# publish-draft filed.
cat >"$T/ytcli" <<CLI
#!/bin/sh
case "\$1" in
  list-projects) echo '[{"id":"0-39","shortName":"MC"},{"id":"0-15","shortName":"ANL"}]' ;;
  search) echo "\$@" >>"$T/yt.search"
    case "\$*" in
      *"reporter: me"*) [ -f "$T/yt.filed" ] || { echo '[]'; exit 0; }
        printf '[{"idReadable":"MC-1","created":1000},{"idReadable":"MC-1611","created":%s,"summary":"s"}]' "\$(date +%s)000" ;;
      *--project=MC*) echo '[{"customFields":[{"name":"Type","value":{"name":"🚨 Production Bug"}},{"name":"Platform","value":{"name":"Match center"}}]},{"customFields":[{"name":"Type","value":{"name":"📜 User Story"}}]}]' ;;
      *) echo '[{"customFields":[{"name":"Type","value":{"name":"Task"}}]}]' ;;
    esac ;;
  create-draft) case "\$2" in
      --help) printf '  --type TYPE           Type value: 📜 User Story | 🏆 Epic |\n                        🚨 Production Bug | 📋 Subtask\n  --priority PRIORITY\n' ;;
      *) echo "\$@" >>"$T/yt.create"; echo '{"id":"draft-1"}' ;;
    esac ;;
  publish-draft) touch "$T/yt.filed"; echo "encoding UTF-8 ok" >&2; echo '{"idReadable":"MC-1611"}' ;;
esac
CLI
chmod +x "$T/ytcli"

# Types and Platform follow the project; the ticket id comes from the CLI's
# JSON, not from a scan that "UTF-8" on stderr would fool.
GOT=$(cd "$REPO_DIR/contrib/offload-workers" && PYTHONDONTWRITEBYTECODE=1 YOUTRACK_TOKEN=x python3 - "$T" <<'PY'
import sys
import ticket_file as t
plan = {"summary": "s", "description": "d", "type": "bug", "publish": True, "assignee": None}
print(t.file_ticket_locally(plan, sys.argv[1], sys.argv[1] + "/ytcli", "0-39")[0])
plan["type"] = "default"
print(t.file_ticket_locally(plan, sys.argv[1], sys.argv[1] + "/ytcli", "0-15")[0])
plan["publish"] = False
print(t.file_ticket_locally(plan, sys.argv[1], sys.argv[1] + "/ytcli", "0-15"))
PY
)
rm -f "$T/yt.filed" "$T/yt.search"
[[ $(head -1 <<<"$GOT") == MC-1611 ]] || fail "ticket id read as '$(head -1 <<<"$GOT")', want MC-1611"
ok "the ticket id is read from the CLI's JSON"
[[ $(tail -1 <<<"$GOT") == "('draft-1', None, False)" ]] || fail "an unpublished draft was not a success: $(tail -1 <<<"$GOT")"
ok "a draft the turns asked to leave unpublished is a success, not a failure"
MC=$(sed -n 1p "$T/yt.create") ANL=$(sed -n 2p "$T/yt.create")
[[ $MC == *"--type=🚨 Production Bug"* && $MC == *"--platform=Match center"* ]] \
  || fail "MC ticket lost its project's type or platform: $MC"
# ANL's "Task" is not in the CLI's fixed --type list: leave its default.
[[ $ANL != *--type* && $ANL != *--platform* ]] \
  || fail "ANL ticket got a type the CLI rejects, or a platform: $ANL"
ok "type and platform follow the project's own issues and the CLI's choices"
rm -f "$T/yt.create"

# The model only drafts: no tools, files the session wrote inlined. The
# worker files the draft, and a retry adopts the ticket instead of filing
# again.
printf 'epic draft body\n' >"$T/epic.md"
{ jq -nc '{message:{role:"user",content:"draft the epic"}}'
  jq -nc --arg p "$T/epic.md" '{message:{role:"assistant",content:[{type:"tool_use",name:"Write",input:{file_path:$p,content:"x"}},{type:"text",text:"draft ready"}]}}'
  jq -nc '{message:{role:"user",content:"file the ticket"}}'
} >"$T/w.jsonl"
GOT=$(cd "$REPO_DIR/contrib/offload-workers" && PYTHONDONTWRITEBYTECODE=1 YOUTRACK_TOKEN=x \
  YOUTRACK_URL=https://yt.example YOUTRACK_PROJECT_ID=0-39 AI_YOUTRACK_BIN="$T/ytcli" \
  python3 - "$T" 2>"$T/w.err" <<'PY'
import json, os, sys
import ticket_file as t
out = sys.argv[1]
t.backend_config_error = lambda: None
calls = []
def call(prompt, timeout, marker, tools=None):
    assert tools == "", "the drafting model was given tools"
    assert "epic draft body" in prompt, "the written file is missing from the prompt"
    calls.append(1)
    return '{"summary": "s", "description": "d", "type": "epic", "publish": true}', None
t.model.call = call
sys.argv = ["ticket_file.py", "s9", out + "/w.jsonl", out]
proof = out + "/s9.ticket.proof.json"
print(t.main(), json.load(open(proof))["idReadable"])
os.remove(proof)
print(t.main(), json.load(open(proof))["summary"], len(calls))
PY
) || fail "worker run crashed: $(tail -5 "$T/w.err")"
GOT=$(grep -v '^proof: ' <<<"$GOT")
[[ $(head -1 <<<"$GOT") == "0 MC-1611" ]] || fail "the drafted ticket was not filed: $GOT"
[[ $(tail -1 <<<"$GOT") == "0 filed by an earlier attempt"*" 1" ]] || fail "a retry did not adopt the earlier ticket: $GOT"
[[ $(wc -l <"$T/yt.create") -eq 1 ]] || fail "the ticket was created more than once"
grep -q -- "--project=MC" "$T/yt.search" || fail "the lookup did not search the session's project"
ok "the model drafts without tools, the worker files, and a retry does not file again"

# The review model answers from the evidence in its prompt. With tools, its
# children ran go test, sourced the GitLab token and messaged other sessions.
GOT=$(cd "$REPO_DIR/contrib/offload-workers" && PYTHONDONTWRITEBYTECODE=1 python3 -c '
import sys, types
sys.modules["thread_dossier"] = types.ModuleType("thread_dossier")  # asks GitLab on import
import review_draft as r
r.model.call = lambda prompt, timeout, marker, tools=None: (repr(tools), None)
print(r._call("p", 1)[0])')
[[ $GOT == "''" ]] || fail "the review model was given tools: $GOT"
ok "the review model runs without tools"

# ── gitlab_api.py ───────────────────────────────────────────────────────────
# The token reaches curl in a private header file, not in argv, and no payload
# or header file outlives the call.
cat >"$T/bin/rtk" <<CLI
#!/bin/sh
echo "\$@" >"$T/rtk.argv"
for a in "\$@"; do
  case "\$a" in
    @*) f=\${a#@}; echo "\$(stat -c %a "\$f") \$f" >>"$T/rtk.files"; cat "\$f" >>"$T/rtk.content" ;;
  esac
done
printf '{}\n200'
CLI
chmod +x "$T/bin/rtk"
: >"$T/rtk.files"
PATH="$T/bin:$PATH" GITLAB_TOKEN=s3cret-token OFFLOAD_GITLAB_BASE_URL=https://git.example/api/v4 \
  OFFLOAD_GITLAB_PROJECT=g/p PYTHONDONTWRITEBYTECODE=1 \
  python3 -c "
import sys; sys.path.insert(0, '$REPO_DIR/contrib/offload-workers')
import gitlab_api as gl
print(gl.call('POST', '/x', {'body': 'hi'}))" >/dev/null
! grep -q s3cret-token "$T/rtk.argv" || fail "the GitLab token is on the curl command line"
grep -q s3cret-token "$T/rtk.content" || fail "the token never reached curl through the header file"
[[ $(awk '{print $1}' "$T/rtk.files" | sort -u) == 600 ]] || fail "a temp file was not mode 600: $(cat "$T/rtk.files")"
while read -r _ f; do [[ ! -e $f ]] || fail "temp file left behind: $f"; done <"$T/rtk.files"
ok "the token and payload go to curl in private files that are removed after"

# ── quota-guard ─────────────────────────────────────────────────────────────
export HEADROOM_QUOTA_DIR="$T/quota" HEADROOM_QUOTA_URL="file://$T/quota.json"
QG="$HOOKS/quota-guard.sh"
qg() { # json-input -> $OUT (stderr), $RC
  RC=0
  OUT=$(printf '%s' "$1" | bash "$QG" 2>&1 >/dev/null) || RC=$?
}
agent() { jq -nc --arg t "$1" --arg m "${2:-}" \
  '{hook_event_name:"PreToolUse",tool_name:"Agent",tool_input:({subagent_type:$t,prompt:"x"} + (if $m == "" then {} else {model:$m} end))}'; }
bashpre() { jq -nc --arg c "$1" '{hook_event_name:"PreToolUse",tool_name:"Bash",tool_input:{command:$c}}'; }
NOW=$(date +%s)

jq -n --argjson u $((NOW + 7200)) '{backends:{codex:{state:"exhausted",exhausted_until:$u}}}' >"$T/quota.json"
qg "$(agent codex-6-sol)"
[[ $RC -eq 2 && $OUT == "Codex quota exhausted until "*"UTC; use another family or wait."* ]] ||
  fail "a codex launch on a spent quota was not refused (rc=$RC out=$OUT)"
ok "a codex-* subagent is refused while /quota says codex is exhausted"

qg "$(agent codex-6-sol sonnet)"; [[ $RC -eq 0 ]] || fail "a model override (Claude alias) was refused"
qg "$(agent general-purpose)"; [[ $RC -eq 0 ]] || fail "a non-codex agent was refused"
jq -n --argjson u $((NOW - 5)) '{backends:{codex:{state:"exhausted",exhausted_until:$u}}}' >"$T/quota.json"
qg "$(agent codex-sol)"; [[ $RC -eq 0 ]] || fail "a past reset still refused codex"
echo '{"backends":{"codex":{"state":"ok"}}}' >"$T/quota.json"
qg "$(agent codex-sol)"; [[ $RC -eq 0 ]] || fail "an ok codex was refused"
rm -f "$T/quota.json"
qg "$(agent codex-sol)"; [[ $RC -eq 0 ]] || fail "an unreachable proxy blocked the launch"
ok "model overrides, other agents, past resets, ok state and a down proxy all pass"

jq -n --argjson u $((NOW + 7200)) '{backends:{opencode_go:{state:"exhausted",exhausted_until:$u}}}' >"$T/quota.json"
qg "$(agent deepseek)"
[[ $RC -eq 2 && $OUT == "OpenCode Go quota exhausted until "*"UTC; use another family or wait."* ]] ||
  fail "a deepseek launch on a spent quota was not refused (rc=$RC out=$OUT)"
qg "$(agent savant-explore)"; [[ $RC -eq 0 ]] || fail "savant draws on no Go allowance, yet a spent Go quota refused it (rc=$RC out=$OUT)"
qg "$(agent savant)"; [[ $RC -eq 0 ]] || fail "a spent Go quota refused savant"
qg "$(agent deepseek sonnet)"; [[ $RC -eq 0 ]] || fail "a model-overridden OpenCode Go launch was refused"
qg "$(agent codex-sol)"; [[ $RC -eq 0 ]] || fail "codex was refused while only OpenCode Go was exhausted"
jq -n --argjson u $((NOW - 5)) '{backends:{opencode_go:{state:"exhausted",exhausted_until:$u}}}' >"$T/quota.json"
qg "$(agent deepseek)"; [[ $RC -eq 0 ]] || fail "a past OpenCode Go reset still refused deepseek"
ok "deepseek-* agents are refused while /quota says OpenCode Go is exhausted; savant* never are"

AGYERR='AGY_ERROR: {"short_error":"RESOURCE_EXHAUSTED (code 429): Individual quota reached. Resets in 1h2m3s.","error_code":429}'
jq -nc --arg c "cd /x && timeout 600 agy -p hi" --arg o "$AGYERR" \
  '{hook_event_name:"PostToolUseFailure",tool_name:"Bash",tool_input:{command:$c},error:$o}' | bash "$QG"
U=$(jq -r .exhausted_until "$T/quota/antigravity.json")
(( U >= NOW + 3723 && U <= $(date +%s) + 3723 )) || fail "agy reset recorded as $U, want now+3723"
[[ $(stat -c %a "$T/quota/antigravity.json") == 600 ]] || fail "antigravity.json is not mode 600"
ok "an agy 429 in the tool output records the reset"

# shellcheck disable=SC2088
for c in "agy -p hi" "cd /r && agy --print-timeout 0 -p=x > out 2>&1" "FOO=1 nohup agy -p x" \
         "bash -c 'sleep 1; cd /r && agy -p x'" '~/.local/bin/agy -p x'; do
  qg "$(bashpre "$c")"
  [[ $RC -eq 2 && $OUT == "Antigravity quota exhausted until "* ]] || fail "agy run not refused: $c (rc=$RC)"
done
for c in "grep agy notes.md" "cat agy.out" "echo agy" "HEADROOM_QUOTA_GUARD=off agy -p x" \
         "grep -E \"fail|agy|quota\" log" "echo 'a; agy -p x'"; do
  qg "$(bashpre "$c")"; [[ $RC -eq 0 ]] || fail "a non-agy command was refused: $c"
done
HD=$'python3 - <<\'EOF\'\ns = """\n  agy --dangerously-skip-permissions -p x\n"""\nEOF'
qg "$(bashpre "$HD")"; [[ $RC -eq 0 ]] || fail "agy text inside a heredoc body was refused (rc=$RC)"
HD2=$'cat <<-END >f\n\tagy -p x\n\tEND\nagy -p y'
qg "$(bashpre "$HD2")"; [[ $RC -eq 2 ]] || fail "agy after a closed <<- heredoc was not refused (rc=$RC)"
ok "a command starting agy is refused while Antigravity is exhausted; mentions pass"
ok "agy inside a heredoc body is data, not a run; agy after the heredoc still counts"

jq -nc --arg c "agy -p hi" --arg o "AGY_ERROR: rate limited, Resets in 1h." \
  '{hook_event_name:"PostToolUse",tool_name:"Bash",tool_input:{command:$c},tool_response:{stdout:$o}}' | bash "$QG"
[[ $(jq -r .exhausted_until "$T/quota/antigravity.json") == "$U" ]] || fail "an AGY_ERROR without 429/quota was recorded"
printf 'x\n%s\n' "${AGYERR/1h2m3s/2d}" >"$T/agy.out"
touch -d "@$((NOW - 100))" "$T/agy.out"
bash "$QG" --record-agy "$T/agy.out"
[[ $(jq -r .exhausted_until "$T/quota/antigravity.json") == $((NOW - 100 + 172800)) ]] ||
  fail "--record-agy did not count from the file's mtime"
ok "--record-agy parses a redirected agy output from its mtime"

# Pools are metered apart: a Gemini 429 must not refuse a Claude run, and the
# other way round. Record one from a pinned Gemini model, then check both.
jq -nc --arg c "agy --model gemini-4-neon-high --dangerously-skip-permissions -p hi" --arg o "$AGYERR" \
  '{hook_event_name:"PostToolUseFailure",tool_name:"Bash",tool_input:{command:$c},error:$o}' | bash "$QG"
GU=$(jq -r '.pools.gemini.exhausted_until // empty' "$T/quota/antigravity.json")
[[ "$GU" =~ ^[0-9]+$ ]] || fail "a Gemini 429 did not land in pools.gemini (got '$GU')"
qg "$(bashpre "agy --model gemini-4-neon-high -p hi")"
[[ $RC -eq 2 && $OUT == "Antigravity Gemini quota exhausted until "* ]] ||
  fail "a Gemini run was not refused by a Gemini reset (rc=$RC out=$OUT)"
qg "$(bashpre "agy --model claude-opus-5-5-high -p hi")"
[[ $RC -eq 0 ]] || fail "a Claude-pool run was refused by a Gemini-pool reset (rc=$RC out=$OUT)"
qg "$(bashpre "agy --model=gemini-4-neon-low -p hi")"
[[ $RC -eq 2 ]] || fail "a --model=Gemini run was not refused (rc=$RC)"
ok "an agy 429 refuses its own model pool only; the other pool still runs"
# No --model: the pool of agy's own default model decides.
echo '{"model":"Claude Opus 5.5 (Medium)"}' >"$T/agy-settings.json"
export AGY_SETTINGS="$T/agy-settings.json"
qg "$(bashpre "agy --version")"
[[ $RC -eq 0 ]] || fail "a Gemini reset refused agy on its default Claude model (rc=$RC out=$OUT)"
echo '{"model":"Gemini 4 Neon (High)"}' >"$T/agy-settings.json"
qg "$(bashpre "agy -p hi")"
[[ $RC -eq 2 ]] || fail "a Gemini reset let agy run on its default Gemini model (rc=$RC)"
unset AGY_SETTINGS
ok "an agy run with no --model is judged by agy's default model"
unset HEADROOM_QUOTA_DIR HEADROOM_QUOTA_URL

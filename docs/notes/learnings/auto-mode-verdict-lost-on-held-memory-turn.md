# Auto mode's verdict was lost on a held memory turn

Found 2026-12-20, Claude Code 2.1.353, Opus 5.5 through the proxy.

**Symptom.** At a session's first tool call Claude Code said auto mode's
server-side check "isn't getting through 127.0.0.1:8787" and fell back to its
own classifier. That fallback ends on 2027-02-16; after that, auto mode asks
before every checked action.

**Not the cause.** The proxy already forwards the `dangerous-tool-use-*` beta
and the `safeguards` field unchanged (`auto_mode.rs`). A logging relay in
front of the proxy, on a plain `claude -p` auto-mode turn, showed
`safeguards` going out and `safeguard_results` coming back, the same as a
relay in front of api.anthropic.com.

**Cause.** The turn that tripped it called `memory_search` (proxy-owned) and
Bash together. The proxy ran the memory call, held its answer
(`memory_answer_deferred`) and rebuilt the stream without that block. The
rebuild (`ccr_stream.rs`, `synthesize_terminal`) wrote a fresh closing
`message_delta` from the turn JSON, which has no place for
`delta.safeguard_results`, and dropped upstream's own frame. Usage went
missing from that frame too (`"usage": {}`). Only turns that resolve without
a continuation were hit; continuations already carried their extras.

**Shape**, captured from api.anthropic.com the same day:
`message_delta.delta.safeguard_results = [{"type": "dangerous_tool_use",
"status": {"type": "available", "tool_uses": {<tool_use id>: {...}}}}]`.

**Fix.** With no continuation, the closing frame is built from upstream's
withheld one, and the verdict map keeps only ids the client received.
The buffered path prunes the hidden call's id the same way
(`memory::deferred::strip_memory_tool_calls`). Test:
`tests/suites/state/memory_mixed_turn_safeguards.rs` (stream and JSON).

**Check after deploying.** Start `cclaude --permission-mode auto`, read the
**Auto mode server** row in `/status`, run a command that also triggers a
memory call, read the row again: `Enabled` both times.

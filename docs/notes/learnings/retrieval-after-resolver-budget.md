# Final memory handoff could leave a retrieval unanswered

- **Status:** fixed 2026-12-08 in run_resolver_alternation and
  retry-dropped-turn.sh.
- **Window:** local proxy log, 2026-12-08 around 09:05 UTC, on a routed Codex
  Responses subagent turn.
- **Symptom:** the streamed turn ended with the proxy's dropped-tool marker
  naming headroom_retrieve; the subagent returned without retrying it.
- **Cause:** retrieval and memory resolution alternate in a bounded loop. The
  last memory continuation can return a new retrieval after CCR already ran in
  that pass. The four-pass loop ended without another retrieval pass, leaving
  the proxy-owned tool for the stream rewriter to suppress. The Stop hook also
  read transcript_path, which is the parent transcript on SubagentStop,
  instead of agent_transcript_path, where that marker was written.
- **Fix:** after exhausting the alternation budget, fetch and splice any
  remaining retrieval locally without spending another model round. The
  Claude hook scans the subagent transcript and uses the agent ID for its
  retry budget, so it can continue from the recovered retrieved_context
  or re-issue a genuinely dropped call.
- **Evidence:** the incident logged successful retrievals earlier in the
  request, followed by the four-pass handoff and an unresolved
  headroom_retrieve; it was not a CCR store read failure.

# Models Supported Within Claude Code via the Proxy

Switch models inside a session with `/model <alias>`. The alias routes through
the proxy; the session, tools, and cache stay intact.

| Type `/model ...` | Real model | Route | Subagent |
|---|---|---|---|
| `claude-codex-5.6-sol` | GPT-5.6 sol | OpenAI | `codex-sol` |
| `claude-codex-5.6-luna` | GPT-5.6 luna | OpenAI | `codex-luna` |
| `claude-codex-5.6-terra` | GPT-5.6 terra | OpenAI | `codex-terra` |
| `claude-codex-6-astra` | GPT-6 astra | OpenAI | `codex-6-astra` |
| `claude-codex-6.3-astra` | GPT-6.3 astra | OpenAI | `codex-6.3-astra` |
| `claude-codex-6.2-sol` | GPT-6.2 sol | OpenAI | — |
| `claude-codex-6.1-terra` | GPT-6.1 terra | OpenAI | — |
| `claude-codex-6-sol` | GPT-6 sol | OpenAI | `codex-6-sol` |
| `claude-codex-6-luna` | GPT-6 luna | OpenAI | `codex-6-luna` |
| `claude-grok-4.6-high` | Grok 4.6 | Cursor subscription | `grok-high` |
| `claude-grok-4.6-low` | Grok 4.6 Low | Cursor subscription | `grok-low` |
| `claude-grok-4.6` | Grok 4.6 (effort from `/effort`) | Cursor subscription | — |
| `claude-grok-4.6-xhigh` | Grok 4.6 Extra High | Cursor subscription | `grok-xhigh` |
| `claude-muse-spark-1.3` | Muse Spark 1.3 | OpenCode free tier (unavailable) | — |
| `claude-glm-5.3-flash` | GLM-5.3 Flash | OpenCode free tier (unavailable) | — |
| `claude-union-alpha` | Union Alpha Free | OpenCode free tier, Anthropic Messages (unavailable) | — |
| `claude-deepseek-v4.1-flash` | DeepSeek V4.1 Flash 1214 | OpenCode Go subscription | `deepseek`, `deepseek-explore` |
| `claude-subq-savant-1.4-free` | SubQ Savant 1.4 Free | OpenCode Go subscription, also the free tier (Go relaxes its rate limits) | `savant`, `savant-explore` |
| `claude-fw-glm-5p3` | GLM-5.3 | Fireworks AI (subscription; free trial week) | — |
| `claude-fw-deepseek-v4p1-flash` | DeepSeek V4.1 Flash 1214 | Fireworks AI (subscription; free trial week) | — |

Anthropic model IDs supported by Claude Code pass through to Anthropic unchanged;
that set follows Claude Code and Anthropic's current model catalog, rather than a
fixed list of proxy aliases.

Notes:

- Codex aliases translate to the matching `gpt-5.6-*` or `gpt-6*` model on
  the OpenAI route (`contrib/headroom-flags.sh` `--extra-model-route` lines).
- Grok aliases ride the Cursor subscription; there is also a
  `claude-grok-4.6` template alias taking an effort suffix.
- The free tier serves none of these models through the proxy by itself
  (Savant is the exception: the Go subscription serves it). As of 2026-12-21
  every free-tier model probed through the proxy answers "Model is
  unavailable" (Muse Spark 1.3, GLM-5.3 Flash, Union Alpha, space-bunny-free);
  earlier they answered 429 `FreeUsageLimitError` ("Free models work in
  OpenCode"). The `spark`, `spark-explore`, `glm` and `glm-explore` agents
  were removed on 2026-11-06. The free routes stay, so a request names its
  own error. See `docs/notes/learnings/zen-free-tier-refuses-proxy.md`.
- DeepSeek V4.1 Flash 1214 and SubQ Savant 1.4 Free ride the OpenCode Go
  subscription at `https://opencode.ai/inference/go/openai/v1` with the key
  from OpenCode's `auth.json` in `OPENCODE_API_KEY`, plus the same
  `x-opencode-session` headers. DeepSeek uses Chat Completions (1M context,
  384k output); Savant is Responses-only (beta, 4M context and output, list
  cost $0). `deepseek-explore` and `savant-explore` are their read-only agents.
  `/quota` reports the shared Go rolling/weekly/monthly allowance from the
  usage endpoint, and `quota-guard.sh` refuses `deepseek*` launches while it
  is rate-limited. Savant is also served by the free tier with tighter rate
  limits, so it keeps working when Go is spent and the guard never refuses it.
- Union Alpha uses OpenCode's Anthropic Messages endpoint with the
  `OPENCODE_API_KEY` environment variable. Its upstream model ID is `union-alpha`.
- Fireworks AI serves GLM-5.3 and DeepSeek V4.1 Flash 1214 over OpenAI-compatible
  Chat Completions (`:chat:`), keyed by `FIREWORKS_API_KEY` from
  `~/.config/headroom/fireworks.env` (sourced by the flags file when present).
  A free trial week, then a subscription.
- `/models` shows which of these this machine can use right now, read from
  `curl -s localhost:8787/models-status`. `connected` means the credentials are
  in place, not that the upstream answers; a row also carries `last_turn` (its
  error, when it failed) once the proxy has logged a turn on that model. A
  refusal before a turn completes is not logged, so a refused model can still
  show no `last_turn`. A name
  one or two letters off an alias (`calude-muse-spark-1.3`) fails with that
  list instead of reaching Anthropic as an unknown model.
- When delegating from Claude Code, invoke the subagent without the `model`
  parameter. Passing one overrides the pinned model and sends the work back to
  a Claude alias.
- Aliases live in `contrib/headroom-flags.sh` (`--extra-model-route`) and the
  agent definitions in `contrib/claude/agents/` (installed to
  `~/.claude/agents/`). If this table and the flag file disagree, the flag
  file wins.

To add a model, follow `docs/adding-a-model.md`: route, one registry entry
(context window, output limit, statusline label), agents, pricing, quota,
docs, then the verification commands.

# Adding a model

Adding a model means adding a `--extra-model-route` alias to the proxy and
then wiring everything that makes the model feel native inside Claude Code:
it is selectable from `/model`, listed by `/models`, readable in the
statusline, and (optionally) has subagents and pricing.

The statusline's context segment does not need to be edited per model. It
reads the proxy's `/model-context` endpoint, and that endpoint reads the
model registry. One registry entry is the whole per-model display wiring;
only the cosmetic model-name color is a shell case.

## Checklist

Work through this in order. Every step names its file.

### 1. Route

`contrib/headroom-flags.sh`, in `HEADROOM_FLAGS`.

```bash
--extra-model-route claude-<name>=<UPSTREAM_URL>:<shape>[:<target>][:auth=<VAR>|none]
```

- The alias **must** start with `claude` or `anthropic`. Claude Code's
  gateway discovery drops every other id, so a differently named route can
  never appear in `/model`.
- `<shape>` picks the wire format and upstream endpoint:
  - `translate[:<target>]` - Anthropic request translated to OpenAI. Without
    a target it goes to Chat Completions; with one, to the Responses shape.
  - `openai:<target>` - Responses API (`/v1/responses`) with the model renamed.
    Use it for Responses-only models (Savant, Spark).
  - `chat:<target>` - Chat Completions with the model renamed.
  - `anthropic:<target>` - Anthropic Messages upstream (e.g. Zen's
    Anthropic-shaped endpoint).
  - `cursor:<model-id>` - runs the `cursor-agent` CLI instead of HTTP.
- `auth=<VAR>` names the environment variable holding the bearer token; the
  proxy reads it per request. `auth=none` declares an anonymous upstream (no
  Authorization header, no Codex identity headers).
- Leave a comment above the line: why this upstream, what is free or paid,
  and any tradeoff (training on prompts, retry windows). The next reader has
  no context.
- If you `source` a machine-local env file, add `# shellcheck source=/dev/null`
  above it: the pre-push drift check runs shellcheck and fails on SC1091.

On a machine that already has `~/.headroom-flags.sh`, `install.sh` leaves
the file alone. Add the same line there by hand (or copy the block), then
restart the proxy with `restart-headroom.sh`.

### 2. Registry entry

`crates/headroom-proxy/src/handlers/model_catalog.rs`, `MODEL_META`.

```rust
(
    "<distinctive part of the upstream model id>",
    ModelMeta {
        label: "<short statusline label>",
        context_window: <tokens>,
        max_output: Some(<tokens>),
    },
),
```

- Key on the **upstream** model id, not the `claude-*` alias. The request
  log records the upstream (`subq-savant-1.4-free`), never the alias, and the
  registry matches by substring so one entry covers every alias and variant
  of the same model.
- Source the numbers. The provider's docs, or models.dev (the catalog
  OpenCode uses). Never guess: a wrong window shows a wrong fraction
  forever. If you do not know it, leave the entry out; the statusline still
  shows the used-token count. `max_output` is `Option`: `None` when the
  provider documents no output cap (the clients then keep their defaults).
- Mind the serving provider's cap: Cursor serves Grok 4.6 at 256k while
  xAI's own API says 500k. The route's real upstream decides.
- First match wins. Put a specific pattern before its family.

This one entry feeds all of:

- `GET /model-context` (`?session=&model=`), which the statusline segment
  renders as `<label> ctx:used/window`.
- `GET /models-status`, which gains `label`, `context_window` and
  `max_output_tokens` for the `/models` command.
- `GET /v1/models`, which carries `context_window` and `max_output_tokens`
  so `headroom wrap opencode` writes real limits into OpenCode's config.

### 3. Agents (when the model should be delegable)

`contrib/claude/agents/<name>.md` and a read-only `<name>-explore.md`,
installed to `~/.claude/agents/`.

```markdown
---
name: <name>
description: ...
model: claude-<name>
---
```

Pin the alias in `model:`. Tell the agent to stay in-family when it spawns
its own subagents, and to never pass a `model` parameter when delegating
(Claude Code would send the work back to a Claude alias).

### 4. Pricing (when the model is not free)

`crates/headroom-core/src/pricing.rs`. Add the alias and the upstream id to
the family table so `/stats` and the savings ledger book real cost, not a
`claude-` fallback rate. Free models still need a zero-cost row if the
default would price them as Claude.

### 5. Quota (when the provider shares an allowance)

If several routes draw on one subscription allowance (OpenCode Go, Codex),
wire it into the quota endpoint (`handlers/quota.rs`) and the launch guard
(`contrib/claude/hooks/quota-guard.sh`) so a spent allowance refuses the
launch with a reason instead of a 429 mid-turn. A model that draws on no
allowance must be excluded from the guard.

### 6. Docs

- `MODELS-SUPPORTED-WITHIN-CLAUDE-CODE-PROXY.md`: one table row
  (`| Type /model ... | Real model | Route | Subagent |`) and, when the
  access model is unusual, a note bullet.
- `contrib/README.md` if the model brings a new script or agent family.

### 7. Restart and verify

```bash
restart-headroom.sh
curl -s localhost:8787/v1/models | jq '.data[].id'          # alias listed
curl -s localhost:8787/models-status | jq '.models[] | select(.model=="claude-<name>")'
ANTHROPIC_BASE_URL=http://127.0.0.1:8787 \
  claude --model claude-<name> -p "Reply with exactly: ok"  # real answer
curl -s -G localhost:8787/model-context --data-urlencode "model=claude-<name>" | jq
```

Then in `cclaude`: `/model claude-<name>` appears in the picker, `/models`
lists it, and the statusline shows `<label> ctx:...` after the first turn.
The subagent shows up as `<name>` when delegating.

## Where each piece lives

| Concern | Home |
| --- | --- |
| Alias, upstream, auth, wire shape | `contrib/headroom-flags.sh` |
| Label, context window, output limit | `crates/headroom-proxy/src/handlers/model_catalog.rs` (`MODEL_META`) |
| Statusline segment | `contrib/statusline-model-context.sh` (generic) |
| Model name color | `contrib/statusline-usage-dump.sh` (cosmetic case) |
| Agents | `contrib/claude/agents/` |
| Pricing | `crates/headroom-core/src/pricing.rs` |
| Quota | `crates/headroom-proxy/src/handlers/quota.rs`, `contrib/claude/hooks/quota-guard.sh` |
| Bench short name (optional) | `scripts/bench/lib.sh` |
| Default model of a worker (only if this becomes one) | `contrib/offload-workers/model_call.py` and its README |
| User-facing docs | `MODELS-SUPPORTED-WITHIN-CLAUDE-CODE-PROXY.md` |

## Example: SubQ Savant 1.4 Free

```bash
--extra-model-route claude-subq-savant-1.4-free=https://opencode.ai/inference/go/openai/v1:openai:subq-savant-1.4-free:auth=OPENCODE_API_KEY
```

Registry: pattern `subq-savant`, label `savant`, `context_window` and
`max_output` both 4,194,304 (models.dev). Agents: `savant` and
`savant-explore` (removed 2026-12-25, when OpenCode retired the model). List cost is $0 and it draws on no Go allowance, so the
quota guard skips it.

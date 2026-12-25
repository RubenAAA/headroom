# Idea: local agent fleet on one Headroom gateway

- **Status:** open, all pieces landed (2026-12-22, uncommitted). Shipped:
  the shared-prefix check (`cache_stabilization/fleet_prefix.rs`, headers,
  metric `proxy_fleet_prefix_total`), the SQL board (`board.rs`,
  `headroom board ...`), the helper reserve in admission
  (`--fleet-lead-reserve-pct`), role conditions in the model router
  (`"roles": [...]` on a route), and the gateway monitor
  (`fleet_monitor.rs`, `--fleet-monitor`, `GET /debug/fleet`,
  `POST /debug/fleet/resume`). Stays in `ideas/` until a commit exists and
  the Exit gate below has been read on a real fleet.
- **Source:** 2026-12-22 session, multi-agent fleet discussion around
  safely scaling agent teams.
- **Value:** a lead plus helpers working one hard problem on this machine,
  with Headroom as the single gateway: one place that attributes every
  request, splits the subscription budget by role, keeps the fleet on one
  cached prefix, routes cheap models to helpers, and watches tool calls.
  Coordination lives in a local SQLite board next to the agents. The
  promise is that a fleet costs little more than one agent per useful
  turn, and that no helper can quietly burn the window or touch
  something it should not.
- **Next:** run a real two-agent fleet through one prefix group and read
  `fleet_prefix_diverged`. The likely first finding is the worktree cwd
  in the system preamble (see the shared-prefix section). Then read the
  Exit gate: cache hit rate, spend per task, and monitor hits.

## Scope

Local only: one machine, one Headroom process, one SQLite file. No
cross-machine distribution, no Postgres, no sandbox VMs, no persistence
beyond the board and Git. The design is one system built in one pass, not
a phased rollout.

## System shape

```
 lead + N helpers (claude code, one worktree each, launched with cclaude)
        |  HTTP
        v
 Headroom gateway  -- identity, admission, routing, cache holds,
        |              fleet prefix check, tool-call monitor
        v
 upstream APIs (Anthropic, Codex, Zen, Bedrock, Vertex)

 helpers <--> SQLite board (tasks, notes, announce) <--> lead
 helpers <--> Git (branches, merge requests) <--> lead
```

The harness owns the agents and the board. Headroom owns the pipe, the
guard and the accountant. That split is the whole design: a proxy that
orchestrates would put agent state in the wrong process and become the
single point of failure.

## Pieces

### 1. Fleet identity and attribution (proxy)

Opt-in headers, same pattern as `x-headroom-session-id`:

- `x-headroom-fleet-id` enables every fleet feature below. No header, no
  behavior change.
- `x-headroom-agent-role` (`lead`, `helper`, `captain`; default `default`)
  splits budgets, routing and prefix comparison groups.
- `x-headroom-agent-id` names the agent in logs and the board join.
- `x-headroom-task-id` optionally ties a turn to a board task, so spend
  can be read per task.

Nothing in the launcher sets them. `--fleet-from-claude-headers` (off by
default) fills them from Claude Code's own `x-claude-code-session-id` and
`x-claude-code-agent-id`: teammates share one client process, so its
environment cannot tell them apart. Everything else keys off them: admission, routing, prefix
check, monitor, metrics. Log the fleet as 8 hex of its hash, like session
keys; agent and task labels are operator-chosen and logged as-is,
truncated.

### 2. Fleet admission (proxy)

`admission.rs` already gates RPM, TPM and spend in front of every
generation route. Extend it, for fleet requests only, with role lanes:

- a lead reserve that helpers cannot consume, so the lead never starves;
- a helper ceiling that shares the rest;
- per-subscription windows fed by the existing subscription tracker
  (`subscription.rs`), so a helper hitting a 5-hour window is queued or
  downgraded instead of 429ing the fleet;
- a fleet-wide ledger, so the sum is enforced, not each agent separately.

Queue or route down; never silently drop the lead's request.

### 3. Role-aware routing (proxy)

`model_router.rs` already maps request characteristics to a model from
config rules. Add agent role and remaining budget as conditions: lead to
the strongest model, helpers to fast/cheap ones, last-mile synthesis back
to the lead. Provider lanes and the egress pool handle rate limits. This
is the direct answer to "many subscriptions": one router decides which
subscription pays for which helper.

### 4. Shared-prefix check (proxy)

The provider's prefix is `tools -> system -> messages`, matched from byte
0, and a fleet should share its hot zone. Nothing checks that today;
every cache mechanism is per-session (`drift_detector`, `prefix_replay`,
`tool_roster_pin`, `tool_order`).

The check is `StructuralHash { system, tools, early_messages }` (already
computed by `drift_detector`, canonicalized, `cache_control` stripped)
compared across agents keyed by `(fleet, role, ApiKind)`. First sight
latches a reference per key; entries relatch after a TTL. Divergence emits
`fleet_prefix_diverged` with the agent, the reference agent, the
dimensions and the `early_drift` detail, plus bounded counters
`headroom_fleet_prefix_total{fleet, role, status}`. Observer only, never
mutates bytes; thread the existing hash through rather than hashing twice.

Likely first finding, from `working_dir.rs`: Claude Code states the
working directory in the system preamble, so helpers in different
worktrees diverge by construction. The fix is the existing hold extended
to a fleet-wide pinned root, with the live path restated at the tail. The
same check then covers a different `CLAUDE.md`, a missing MCP server, a
mid-fleet client update (`cc_version`), and per-agent preambles injected
before the shared brief.

The check is only a decision once joined with `usage_observer`'s cache
read counts: diverged with near-zero reads costs money; diverged with
healthy reads is noise for that fleet.

### 5. Gateway monitors (proxy)

The proxy sits outside every agent and sees the full wire in both
directions: `tool_use` blocks in responses before the client acts on
them, `tool_result` blocks and thinking blocks in requests. That is the
one place a fleet monitor cannot be tampered with by the agents it
watches.

Start with an action monitor over `tool_use` in the response stream:
cheap rules first (network egress attempts, writes outside the agent's
worktree, reads of credential paths, `sudo`), then an optional LLM
classifier. Fail closed: a block pauses the whole fleet (a shared gate in
the fleet registry holds new requests) until the operator clears it,
because another helper carrying on is how a blocked action gets retried
elsewhere. Log through `audit.rs` and the request logger. A
chain-of-thought monitor is feasible here for the same reason; it is the
second classifier, not the first.

Existing redaction (`redact.rs`) stays on: a fleet shares context, so
secrets that leak into one helper's prompt can reach the board.

### 6. SQL board (harness, next to the agents)

The coordination engine from the multi-agent run. SQLite, WAL mode,
`busy_timeout`, one writer at a time, fine at dozens of agents.

```sql
create table tasks (
  id integer primary key,
  parent_id integer references tasks(id),
  title text not null,
  statement text,
  status text default 'open',   -- open|claimed|done|blocked|dropped
  owner text, lease_until integer,
  evidence text,               -- commit, test output, verifier verdict
  difficulty integer,          -- helper vote, drives lead prioritization
  cost_usd real default 0
);
create table notes (id integer primary key, ts, agent, task_id, body);
create table announce (id integer primary key, ts, agent, body);
```

- Claim is `update tasks set owner=?, lease_until=? where id=? and
  (owner is null or lease_until < unixepoch()) returning *`; a heartbeat
  renews the lease and a reaper frees dead helpers' tasks.
- Any helper can split a task: insert a child, mark the parent
  `blocked`. That is what let the team's task tree grow to 2,418 nodes
  without the lead as router.
- `landed` is `status='done'` plus evidence a verifier accepted (tests,
  checker). Never self-reported.
- A `board digest --since` command returns deltas only, so polling does
  not flood each helper's context. The notes table dominated writes in
  the original run; keep rows short.
- The board is not the only memory: it plus Git is the save, and the DB
  stays small enough to copy.

The proxy touches it only for attribution: spend keyed by
`x-headroom-task-id` is written back per task, so the lead can kill an
expensive branch.

### 7. Sandbox boundary (harness)

Local agents are ordinary processes under the operator's user, so the
boundary is worktrees plus Git (helpers push their own branch; a merge job
lands main) plus the board's unprivileged role. Headroom is outside that
boundary by design and does not try to sandbox the agents. If real
sandboxing comes later, the gateway is already the single egress point,
which is where the original design put the pipe.

## Deliberately out

- Postgres, shared VMs, kernel lockdown, 1,000 agents. One machine hit
  limits near 100 agents; dozens is the local ceiling.
  1000 was never the point.
- The lead/helper prompting as proxy logic. It belongs to the harness.
- Model choice per statement as proxy logic. The router takes hints, the
  lead decides.

## Exit

Keep if the fleet beats a single agent on a real problem at similar
spend, with a cache hit rate close to one agent's and no blocked action
missed. Drop a piece if its join shows nothing: no prefix divergence, no
budget contention, no monitor hits.

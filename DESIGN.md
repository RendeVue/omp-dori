# Cataly design

Status: revised 2026-11-25 after the decisions in `docs/decisions.md`, which override any default here
(section 12.1). Written from the 13 behaviour specs in `spec/` (see `docs/provenance.md`).
Every decision below names the principle it serves: **thin** over OMP, **light**, **fast**, **stable**
(`docs/principles.md`). Only capabilities marked KEEP, SIMPLIFY or MERGE (and, in `spec/omp-patch.md`,
REPLACE-PUBLIC and MOVE-OUT) are built.

OMP version this design was checked against: **omp 19.1.1** (`omp --version` prints `omp/19.1.1`), the
compiled binary at `~/.bun/bin/omp`. Its bundled documentation (`omp read omp://rpc.md` and the other
`omp://` pages) was read, and a short rpc-ui session was run against it with no model call (section 3.2).
The globally installed `@oh-my-pi/pi-coding-agent` npm package is 17.4.0 and does not match the binary, so
its typings were not used as evidence.

## 1. Glossary

These are the public names used in 0.2.11. The frozen specs use the earlier terms listed on the right; internal storage and session identities are unchanged. See [old-name compatibility](docs/config.md#names-in-0211).

| Cataly word | Meaning | Spec wording it replaces |
| --- | --- | --- |
| Owner | The one person Cataly works for. Identified per relay by a configured account ID. | owner, operator |
| Hub | The one long-lived Rust process (`cataly hub`). Owns every session, connection, job and record. | daemon |
| CLI | Short-lived `cataly <verb>` calls. Each one sends one request to the hub. | command line, local command |
| Bridge | The TypeScript extension file `cataly.ts` that OMP loads. A forwarder, never a decider. | Cataly OMP extension |
| Session | One OMP agent conversation the hub runs or has registered. | OMP session |
| Cataly | The assistant the owner talks to, backed by one standing OMP chat session. | lead session |
| Work session | A separate session for one piece of work, with a request, directory, model and done checks. | lane |
| Run | One start of a work session (first open or a reopen). Has a random run ID. | run identity |
| Runtime | How a session's OMP process is hosted: `headless` (default) or `tern` (visible Tern block). | runtime, tern path |
| Relay | The adapter for one chat platform: Discord, Telegram or Slack. | messenger, platform |
| Room | A conversation on a relay: channel, DM, group, Slack channel. | channel, chat, conversation |
| Thread | A sub-conversation: Discord thread, Telegram forum topic, Slack thread. | thread, topic, sub-conversation |
| Request | An owner message the hub has authenticated and admitted. Everything else is **data**. | owner message, request |
| Delivery | Text the hub puts in front of a session. A **wake** starts a turn; a **note** waits for the next one. | injection, hand-off, wake line |
| Inbox | The per-target queue of deliveries (one for Cataly, one per work session key). | mailbox |
| Receipt | The durable record that an outside effect happened (admission, post, thread, push). | receipt |
| In doubt | An effect that may or may not have happened. Never repeated automatically except where 9.3 says. | in doubt, uncertain |
| Fence | A session or room the hub refuses to send into until someone acts (model mismatch, failed hand-off, misdelivery, repeated spend offers). | held, hold (of a session or conversation) |
| Stop / reopen | Stop a work session while keeping its conversation and files, or resume that session. | pause / resume, park / abandon |
| Close | End a work session and keep any worktree whose removal could lose work. | close |
| Submit | Send work for proof and, if required, owner confirmation. | completion claim |
| Done checks | The proof supplied at open: commands with expected results or owner confirmation. | completion condition, signals |
| Report | A work session's message to the hub, with optional attachments. | report |
| Progress mark | Time of the latest new evidence in a run. The only progress measure. | last-progress mark |
| Event | One typed fact in the hub's event stream, **urgent** (starts a Cataly turn) or **quiet** (waits). | wake line, tagged line, notice |
| Job / job kind | One configured instance / the built-in Rust code that runs it. | watcher, timer, monitor |
| Tick | One run of a job. Compares conditions with **transition memory** and emits events only on change. | pass, sample |
| Oversight | The per-session watch that settles work submissions, dialogs and held messages. | supervisor, lane loop |
| Question | An OMP form shown to the owner for an answer. | owner question ledger entry |
| Form / approval / dialog | OMP's `ask` form / a tool-approval prompt / any `extension_ui_request` awaiting an answer. | owner question (OMP), permission request |
| Grant | A recorded owner authorisation naming act and target. | grant |
| Owed reply | An admitted request that has not yet received a linked answer. | obligation |
| Work request | The task, evidence and constraints handed to a work session through `request` or `request_file`. It is not an owner authorization. | brief |
| Board / board post | The read-only status view / its copy kept current in a chat. | status view / status message |
| Restart notice | A status line about resumed sessions and pending replies. | recap, recovery summary |
| Digest | The "while you were away" summary built when the owner returns. | away digest |
| Instructions | Fixed facts in an owner-configured file. OMP handles memory separately. | owner notes, owner profile |
| Probe | The hub's start-up check of the installed OMP's version and features. | compatibility check, health check |
| Call | A voice conversation in a Discord voice channel. | voice session |
| Contract suite | The tests that run stock OMP and assert only what Cataly relies on. | regression suite |

## 2. Process model

### 2.1 What runs where

| Piece | Lifetime | Does |
| --- | --- | --- |
| `cataly hub` | Long-lived, one per OS user. Holds an exclusive OS file lock on `<state>/hub.lock`. | Everything: sessions, relays, voice, jobs, store, control socket. |
| `cataly <verb>` | One request, then exit. | Owner commands, status, setup, install/update. |
| `cataly.ts` (bridge) | Inside every OMP process. Inert unless the hub accepts the session. | Hooks that only exist inside OMP, tool forwarding, evidence fingerprints, and (tern runtime only) control. |
| OMP children | Started by the hub, one per headless session, over pipes. | The agent. |
| Job children | Bounded subprocesses: `gh`, `git`, `omp usage --json`, `omp session lease --json`, owner-configured argv. | Inputs for jobs. Never resident helpers (OJ requirement 14). |

No other process exists. Supervisor, watchers, presence, intake and the job runner are tasks inside
the hub (**light**: the old product ran a dozen resident processes).

### 2.2 Inside the hub

- One Tokio runtime with two worker threads, plus one dedicated store-writer thread (section 7). Two workers
  are enough for I/O-bound work and keep thread stacks out of the resident set.
- **Actors, not locks.** Each session is an actor that owns its child's stdin/stdout and processes state
  changes one at a time (HOST-21). Its latest snapshot is published on a watch channel, so status reads never
  wait. Each work session is an actor that serialises lifecycle actions (LANE req. 31). Each relay is a task. The scheduler
  is one task holding a min-heap of due times. There are no file locks between parts.
- **Supervision.** Every long-lived task is started by a supervisor that logs its exit reason and restarts it
  with backoff (1 s doubling to 60 s). More than 5 restarts of one task in 10 minutes, or any failure of the
  store-writer thread, makes the hub exit with status 70 so the service manager restarts it cleanly.
- **Liveness.** A stall detector thread watches a counter the main loop advances every second. Under systemd
  the hub sends `WATCHDOG=1` every 10 s only while the counter moves (unit `WatchdogSec=30`); under launchd it
  exits after 60 s without progress (OJ requirement 47). The next start posts one note.

### 2.3 Targets and how they are measured

Targets are budgets for review, not promises; each is measured before anything is optimised (**fast**).

| Measure | Target | How measured |
| --- | --- | --- |
| Hub resident memory, idle, three relays connected, owner jobs configured, no sessions | ≤ 30 MiB | `VmRSS` from `/proc/self/status` (Linux), `ru_maxrss` from `getrusage` (macOS), sampled by `cataly status stats` and printed by the contract suite after a scripted scenario. CI's release build job starts the hub on an empty config and fails when its resident memory 10 s after `status` answers is above that target's limit in `.github/workflows/ci.yml`; a change that lowers the figure lowers the limit with it. |
| Of that, the hub's own data (anonymous memory), idle on an empty config | The limit per target in `.github/workflows/ci.yml` (about 3 MiB measured) | `RssAnon` from `/proc/self/status` (Linux; macOS does not tell it apart), as `anon_bytes` in `cataly status stats --json` and in the same CI step. Most of the resident figure is pages of the program file, which no change to what the hub keeps moves; this is the figure to judge such a change by. |
| Added per attached session (rings, buffers, actor), OMP excluded | ≤ 1 MiB | Same benchmark with 8 headless sessions on a fake model. |
| Added by all owner jobs | < 5 MiB | Benchmark with every owner job enabled (OJ requirement 14). |
| Added during a voice call | ≤ 25 MiB | Voice benchmark with recorded audio (milestone 5). |
| Hub start to control socket answering | ≤ 150 ms | Timestamp at process start versus first successful `status` in CI. OMP probe runs after, off this path. |
| Wake, hub part: relay frame read to `prompt` line written to OMP stdin | p50 ≤ 5 ms, p99 ≤ 25 ms. An owner request from a relay to Cataly is written while its durable commit runs (decision 15), and on Discord the arrival commit runs beside the hand-off too, so no fsync is on this path there; other deliveries (work session messages, hub notes, `cataly chat send`, Telegram and Slack arrivals) still commit first | The hub stamps each request at frame read, commit, write and `agent_start`; the last 1,000 samples form a histogram served by `cataly status stats`. |
| Wake, end to end: relay frame read to OMP `agent_start` | p50 ≤ 150 ms, p95 ≤ 300 ms on the CI runner | Contract suite scenario: fake Discord Gateway, stock OMP, loopback fake model. |
| Answer, by stage: one read of the waiting answers, one lookup of the room an answer goes to, one part's post, and an answer stored to its first part's post stored | No target yet: measured first | The relay's pipeline times each stage; the last 1,000 samples of each are served per relay by `cataly status stats --json` (`discord_answer`, `telegram_answer`, `slack_answer`). |
| CLI round trip (`cataly status`) | p50 ≤ 20 ms | CI benchmark, 100 calls. |
| Bridge cost in an ordinary (non-Cataly) OMP session | < 5 ms added start-up | Contract suite: OMP start with and without the extension link (EXT problems section). |

## 3. OMP boundary

### 3.1 Rule

Cataly uses only documented public surfaces of stock OMP: CLI flags, rpc-ui commands and frames, the
extension API, settings, environment variables, session files and the `omp usage` / `omp session lease`
commands. No patch, no import of OMP internals, no reading of OMP files other than session files (**thin**).
Every surface below was checked against omp 19.1.1 on 2026-11-25 and carries one of these marks:

- **live**: exercised against the installed binary (section 3.2);
- **docs**: described in the installed binary's own documentation (`omp read omp://<page>`);
- **help**: listed by `omp --help` or a subcommand's `--help`;
- **unverified**: not found in documentation; Cataly must not depend on it until the contract suite proves it.

`live`, `docs` and `help` all count as **verified against omp 19.1.1**; only the last row group is
**unverified**. A surface listed as verified by documentation alone is still covered by a contract-suite case
before the capability that uses it ships (section 10.4).

### 3.2 Live probe used for verification

`omp --mode rpc-ui --no-session --no-extensions --no-skills --no-rules --no-context-files --no-tools --offline
--approval-mode always-ask` with `PI_NOTIFICATIONS=off`, fed `negotiate_protocol` (2), `get_state`,
`goal get`, `set_ask_dialog`, `get_session_lease` and `set_host_tools []`, then end of input. Observed: a
`ready` frame with `protocolVersion 1`, `supportedProtocolVersions [1,2]`, `maxFrameBytes 1048576`,
`maxReassembledFrameBytes 67108864`, `supportsBashExcludeFromContext true`; success responses echoing the
command name for all six commands; `get_state` fields including `model`, `sessionId`, `isStreaming`,
`isCompacting`, `queuedMessageCount`, `isSettled`, `hasPendingAsyncWork`, `goal`; clean exit in 2 s.

### 3.3 Surfaces used

| Surface | Used for | Mark (19.1.1) |
| --- | --- | --- |
| `omp --version` → `omp/X.Y.Z` | Probe, minimum version | live |
| `--mode rpc-ui`, `--approval-mode always-ask`, `--config <overlay>`, `--model provider/id`, `--thinking`, `--session-dir`, `--resume=<path>`, `--append-system-prompt`, `--tools`, `--max-cost`, `--no-session`, `--no-extensions`, `--no-skills`, `--no-rules`, `--no-context-files`, `--no-tools`, `--offline`, `--profile`, `-e` | Launch (section 4), probe, tests | help (rpc-ui, approval-mode, no-* and offline also live) |
| `omp usage --json` | Quota job, limits view | help (JSON schema unverified: parsed defensively, unknown shape = "unavailable") |
| `omp session lease --json -- <ids>` → `{held, unknown}` | Crash recovery (HOST-28) | help, docs; rpc `get_session_lease` live |
| `omp usage reset` | Only through the owner-bound `omp.reset` op. The shell veto refuses recognizable submitted commands (9.2), not a sandbox | help |
| rpc `ready`, `negotiate_protocol`, `rpc_chunk` reassembly, 1 MiB frame cap | Transport | live (chunk rules docs) |
| rpc `get_state` (`model`, `thinkingLevel`, `sessionId`, `sessionFile`, `isStreaming`, `isCompacting`, `queuedMessageCount`, `isSettled`, `hasPendingAsyncWork`, `goal`, `usageLimit`) | Status, identity, readback | live (`sessionFile`, `usageLimit` docs) |
| rpc `prompt` with `streamingBehavior`, `follow_up`, `steer`, `abort` | Delivery, interrupt | docs |
| rpc `prompt_result` (`status`, `error.code`, `sessionSettled`), `session_settled` | Turn outcome, answer capture, quota errors | docs |
| rpc `set_model` (provider, modelId, thinkingLevel) | Model change with readback (HOST-18) | docs |
| rpc `goal` op `get/create/pause/resume/drop`, event `goal_updated`; setting `goal.continuationModes` with `rpc` | Work session goals (HOST-19) | live (`get`), docs (others) |
| rpc `set_ask_dialog` | Opt in to structured `ask` dialogs | live |
| rpc `set_host_tools` | Probe only (host-tool support) | live |
| rpc `get_session_lease` | Re-check before a resume | live |
| rpc `set_event_filter` | Each session keeps the session events it acts on; OMP stops sending the rest, the streamed `message_update` and `tool_execution_update` among them | live |
| Events `agent_start`, `agent_end` (`yielded`, `isTerminal`, `awaitingAsyncWork`), `message_end`, `retry_fallback_applied`, `model_changed`, `rpc_frame_error` | Status, oversight, model watch | docs |
| `extension_ui_request` methods `select`, `confirm`, `input` (`secret` hint), `editor`, `ask`, `form`, `cancel`; `extension_ui_response` with `value`, `confirmed`, `cancelled`, `answers`, `data` | Dialogs, approvals, forms, spend guard | docs |
| End of stdin = drain, dispose, exit 0 | Close (HOST-20) | live |
| Settings `ask.timeout`, `goal.continuationModes`, `codexResets.autoRedeem5h`, `codexResets.autoRedeemWeekly`, `claudeResets.autoRedeem5h`, `claudeResets.autoRedeemWeekly`, `claudeResets.autoRedeemFable`, `retry.modelFallback` (default true), `retry.fallbackOn` (default `any`), `retry.fallbackChains`, `retry.fallbackRevertPolicy` (default `cooldown-expiry`: OMP restores the primary model itself), `tools.approvalMode`; `--config` overlays rank above project and global config | Overlay (4.2) | docs |
| Env `PI_NOTIFICATIONS=off`, `PI_CODING_AGENT_DIR` (default profile only), `PI_CONFIG_DIR` | Child env, isolated tests | docs |
| `models.yml` custom provider with `baseUrl` and `api: openai-completions` | Loopback fake model in tests | docs |
| Session file: header `type: session` with id, cwd, `parentSession`; entries `message` (roles `user`, `assistant`, `toolResult`; assistant `usage`), `model_usage`, `custom_message` with `details`, `compaction`, `session_exit` | Delivery confirmation, spend, answers, reopen checks | docs |
| Extension: `pi.on`, `registerTool` (with `defaultInactive`, late registration in `session_start`), `getActiveTools`/`setActiveTools`, `appendEntry`, `sendMessage` (`deliverAs` steer/followUp/nextTurn/aside, `triggerTurn`, `details`), `sendUserMessage`, `setModel`, `getThinkingLevel` | Bridge | docs |
| Extension context: `ctx.agent` (`kind`, `id`, `parentId`), `ctx.sessionManager.getSessionId/getSessionFile/getBranch`, `ctx.isIdle`, `ctx.hasPendingMessages`, `ctx.abort`, `ctx.shutdown`, `ctx.getAsyncJobSnapshot`, `ctx.models.current/resolve`, `ctx.ui.notify/setStatus`, `ctx.setInterval/setTimeout`, `ctx.sessionModes` (TUI only: goal enter/pause/resume, refused `busy` while a turn runs; installed 19.1.1) | Bridge | docs |
| Extension events: `session_start`, `session_before_switch`/`session_switch`, `session_clear`, `session_before_branch`/`session_branch`, `session_before_tree`/`session_tree`, `session_compact`, `session_shutdown`, `before_agent_start`, `before_provider_request`, `agent_start`/`agent_end`, `turn_start`/`turn_end`, `message_end`, `tool_call` (block result), `tool_execution_start/update/end`, `tool_approval_requested/resolved`, `plan_review_requested/resolved`, `goal_updated`, `session_stop` (continue with `additionalContext`), `before_subagent_spawn` (block), `retry_fallback_applied` | Bridge | docs |
| Global extension folder `<agent dir>/extensions/` (default `~/.omp/agent/extensions`) | Install (11.2) | docs |
| Extension `ctx.sessionManager.ensureOnDisk()` | Save a new headless work session before the first model reply | `ReadonlySessionManager` in 19.1.1; stock lane contract |
| Failing a provider request from `before_provider_request` | Model barrier (EXT-14) | **unverified**; design uses `ctx.abort()` from `before_agent_start` and `turn_start` instead |
| Model registry "subscription versus metered billing" | Model readback detail (EXT-14 requirement 40) | **unverified**; field omitted until found |
| Separate-realm worker's parent session ID in the extension | Shell rules for out-of-process subagents (EXT-04) | **unverified**; `ctx.agent.parentId` covers in-process subagents (docs) |
| Pinning one OAuth account per session (no automatic account rotation) | Only if the owner later counts rotation as "switching account" (12.2, row A14) | **unverified**; docs say stored accounts are "ranked and rotated automatically" |
| Exact `omp usage --json` field names | Quota job | **unverified** |
| Tern 0.9.33 CLI: `tern new tab [--cwd DIR] -- COMMAND`, `tern split`, `tern close`, `tern ls --json` | Tern runtime | help (Tern, third party) |

### 3.4 Probe, minimum version, newer versions

- **Minimum supported OMP: 19.1.1.** It is the release the contract suite first passes on. The binary embeds it
  and prints it in `cataly version --json` (IR requirement 5).
- **Probe** (HOST-03, HOST-35, PATCH-09, PATCH-13): at hub start, and when the configured `omp` path, size or
  mtime changes, run `omp --version` (5 s, 4 KiB cap). Then start one ephemeral rpc-ui child (flags as in 3.2),
  read `ready`, negotiate v2 when offered, and send `get_state`, `goal get`, `set_ask_dialog`,
  `get_session_lease`, `set_host_tools []`; end input; 20 s total. The result is a feature set
  (`goals`, `ask_dialog`, `lease_rpc`, `v2_chunks`, ...) cached in memory. Session starts never spawn a probe.
  A failed probe (an OMP that starts slowly just after an update, for one) is retried by itself after 5 s,
  15 s and 45 s, then every 5 minutes, until one works; `status`, health and the sessions refusal name the
  next try, and Cataly starts as soon as a probe works.
- **Below minimum**: no session starts; health is red with found and required versions. Jobs that need no
  session keep running.
- **Unknown newer version**: allowed. Health shows "untested above X" until the nightly contract run passes on
  it. X is `TESTED` in `src/omp/mod.rs`, the one place that names it. When a nightly run on `main` passes on a
  newer release on all four targets, the omp follow workflow opens a pull request that raises it; when it fails
  on any target, the workflow opens the issue "OMP vX.Y.Z breaks the contract suite" (10.5). A capability the
  probe does not confirm reports "feature unavailable in this OMP" in the dependent command; nothing falls back
  silently. A different extension protocol version in the bridge hello gets role `none` plus one owner notice
  (IR requirement 19).
- **No upper pin.** A new OMP release works without touching Cataly unless OMP changes a public surface, and
  then the nightly run fails, and its issue reaches the owner, before he upgrades. Cataly adapts; it never
  patches OMP.

### 3.5 Decision: session control goes through rpc, the bridge carries only what rpc cannot

The extension spec (question 1) proposes control of headless sessions through the bridge connection; the
The session host, work-session lifecycle, intake and evidence specs assume rpc. **Decision: headless sessions are controlled only
over rpc-ui on the child's stdin/stdout.** The bridge connection of a headless session carries tool calls,
hook verdicts, evidence fingerprints and observation events, but never delivery, interrupt, model change,
goal or close.

Reasons: (1) **stable**: rpc is the documented host contract with request IDs, an ordered command queue,
`prompt_result` per prompt, `session_settled`, dialogs and goals; it exists from the first byte of the child
and dies with it, so there is no hello race and no second liveness signal to reconcile. (2) **fast**: a wake
is one pipe write, not socket → TypeScript → `sendMessage`. (3) **thin**: dialogs, approvals and forms reach a
host only through rpc anyway, so one channel sees everything that blocks a session. (4) It removes the
duplicated-control problem of the old design. The bridge stays the control path only for the tern runtime,
where no rpc channel exists. One `Runtime` trait (section 4) hides the difference from every caller.

Consequence for delivery: rpc has no "next turn without starting one" message. Quiet events and passive
notes therefore wait in the hub's inbox and go out with the next wake in arrival-ordered batches of at most
256 KiB including the envelope (COORD-10 rules 15-18), instead of being sent as OMP next-turn messages.
This also gives one batching rule for both runtimes.

## 4. Runtimes

### 4.1 One trait

`Runtime` is implemented twice: `Headless` (default) and `Tern` (optional, config only, HOST-30). Callers see:

```
start(spec) -> Started{session_id, file, model} | Failed(reason) | Unconfirmed
deliver(delivery) -> Delivered{turn_started} | NotReady(status) | Refused(reason) | InDoubt
interrupt() / set_model(sel) / goal(op) / answer(dialog_id, answer) / close(force)
snapshot() -> Snapshot      (never waits)
events() -> stream of SessionEvent
```

Both must provide: identity binding and readback (session ID, file, model, thinking); the status precedence
of HOST-12 (error > blocked > unknown > idle > working); turn start/end; dialogs as events; one change at a
time with immediate "busy" refusal; delivery receipts keyed by request ID (HOST-16); the output ring
(HOST-13); confirmation of every delivery from the session file (PATCH-01 rule 8).

### 4.2 Headless (default)

- Command line built from structured config (HOST-04, req. 17-18): one `omp` executable; the hub adds
  `--mode rpc-ui --config <overlay> --model <p/id> [--thinking L]` (no approval mode: decision 19) plus
  `--session-dir <dir>` (fresh) or `--resume=<file>` (resume), `--append-system-prompt <role file>` for the
  Cataly and work sessions, and `--tools <read-only set>` for look-only work sessions (OPC-46). Extra owner flags
  may not touch any of these.
- The bridge is found through OMP's global extension folder (11.2), not passed with `-e`. Passing `-e` as
  well would load it twice. Health fails, and starts are refused, if the extension link is missing or stale.
- Managed Superkit is independent of the bridge. Headless and Tern pass the verified package root with `-e`
  for new or resumed chat and ordinary work sessions, not look-only sessions. Compatible workers fetch the
  same pinned release directly and probe it using their own OMP before passing it to their child. A missing or incompatible
  package never stops a session from starting. Cataly's role skills accompany the hosted session even
  when the managed extension is off.
- Chat and ordinary work keep OMP's profile and project memory settings unless the owner
  explicitly selects `mnemopi` or `off` through `[sessions] memory_backend`. The selector
  overlays only `memory.backend`; look-only work always disables it.
- Overlay file (written once per hub run, mode 0600): `ask.timeout: 0`; `goal.continuationModes` including
  `rpc`; all five saved-reset keys `no`; `retry.modelFallback: true` and `retry.fallbackRevertPolicy:
  cooldown-expiry` (both OMP's defaults, pinned so an owner config cannot silently differ); `retry.fallbackOn`
  and `retry.fallbackChains` only when set in Cataly's `[fallback]` config (9.2).
- One hosted-tool policy table generates hiding settings and execution denial across hosted roles.
  `eval` follows `[cataly] eval` and `[work] eval`: `on` (default) sets `eval.py: true` and
  `eval.js: true` and leaves eval's approval to the owner's OMP settings; `ask` also sets
  `tools.approval.eval: prompt` (every cell asks the owner, in every approval mode); `deny` sets
  `eval.py: false`, `eval.js: false` and `tools.approval.eval: deny`, without unavailable
  eval-helper guidance. Look-only work sessions always deny; `archive.enabled: false` (eval's
  archive prelude) holds each way. OMP ranks a setting's own
  environment variable above `--config` and fills an unset or empty one from `.env` files (the working
  tree's included), so the table also lists every stock variable bound to a pinned setting (`PI_PY`,
  `PI_JS` in 19.1.1 and 19.2.1) and each launch reads it from the overlay file it names and sets it
  to that value (`1` with `on` or `ask`, `0` with `deny`), last: headless environments, the Tern block's environment assignments (the tab otherwise
  inherits the terminal's environment) and a worker's spawn. Removing the variable would not do: `.env`
  would refill it. `contract_hosted_env` fails when stock OMP binds a pinned setting the table omits.
  Debug and LSP remain offered when owner-enabled; offered tools retain owner approvals.
  Owner-installed MCP and extensions are trusted, and their live non-stock tools are reported at startup.
- Child environment starts empty: `PATH`, `HOME`, `TMPDIR`, `LANG`, listed provider credentials,
  `PI_NOTIFICATIONS=off`, `CATALY_LAUNCH=<single-use token>`, `CATALY_SOCKET=<path>`, then the policy's
  pins, which a listed credential of the same name never replaces. No relay token, no Cataly secret,
  nothing secret in argv (HOST-06, req. 21).
- Start sequence: record first, then spawn. Cataly and work sessions have 60 s per attempt to confirm
  readiness and identity, a notice at 15 s, and a 5-minute window for exact-session retry after a
  timeout with proven exit. See the startup rules in [configuration](docs/config.md#cataly).
- Close: end stdin, wait 15 s, SIGTERM, 5 s, SIGKILL; signals only to the hub's own unreaped child.
- At binding time the transcript is whatever `get_state` reports, not the path the hub asked for: OMP gives a
  process a fresh sibling file (new session ID, `parentSession` set) when another live process already holds the
  transcript's lease, and the hub binds the reported pair and reports the move once. After binding, any different
  pair faults the session (HOST req. 26); the two rules do not overlap (docs, session storage).
- Goals use rpc `goal` (verified), so work sessions keep OMP goal mode (HOST-19; LANE req. 15g, 44-45).

### 4.3 Tern (optional)

- Start: `tern new tab [session] --cwd <dir> -- /usr/bin/env CATALY_LAUNCH=<token> CATALY_SOCKET=<path> omp
  <flags>` with the same flags as headless except mode and approval mode (HOST req. 93). On Windows,
  `cataly.exe --internal-tern` replaces `/usr/bin/env`, separates assignments from the executable
  with `--` and launches OMP in the block's console without a shell. The token is single-use and
  expires after 60 s, so showing it in the process list grants nothing lasting.
- Identity, status, goal state and events come from the bridge hello and event stream (HOST req. 94-97).
- Control through the bridge: deliver (`sendMessage` custom message with the delivery ID in `details`; wake =
  `triggerTurn`, steer = `sendUserMessage` steer), interrupt (`ctx.abort`), model (`pi.setModel`), goal
  create/pause/resume (`ctx.sessionModes.set`, TUI only; OMP takes a mode change only between turns, so a tern
  work session's goal is created before its kickoff), shutdown (`ctx.shutdown`).
- Dialogs belong to the person at the terminal. The hub observes approvals and reports the session blocked; it
  never answers. Forms may be mirrored to the owner's thread (EXT requirement 42); first answer wins.
- Session switches by the user are detected and fenced as in PATCH-01 rules 6-9 and 12-14.
- Tern work sessions support open, stop, submit, close and reopen; only remote dialog answers
  are missing. Losing the bridge connection marks the work session disconnected.
- Automatic goal resume on an answer from the owner or Cataly is headless-only and never clears an owner
  hold or pending reopen. Tern cannot prove who paused its goal. The owner can explicitly resume
  an idle paused goal at its terminal or with the native `/work-resume` command in its watched
  Discord work thread. The command requires exactly one open work session in that thread, the same
  live Tern conversation, and a successful one-use Discord acknowledgement; it cannot clear a hold,
  reopen work, release a budget stop or answer a permission dialog. Queued messages may then deliver.
  Tern workers who need an answer should use OMP's ask form, mirrored to the same work thread;
  a form waits for an answer without pausing the goal or granting approvals.

### 4.4 Headless on a worker

- A work session may run on a worker (`docs/design/workers.md`): the headless runtime spawns the worker's own OMP over
  the worker's SSH stream (`worker::Place`), with no hub credentials. Its session file stays on the worker and
  is recorded as `worker:<name>:<path>`; delivery and resume checks run there with the same parsers.
- Git (worktree, unsent work, fingerprint) and `command`/`file` checks run on the worker; GitHub and web checks
  on the hub. The worker uses its own bare clone per origin and a worktree per work session at a pushed commit.
- Bridge connections are channels of the worker stream, accepted only for that worker's work sessions.
- A drop ends the remote OMP; the work session is lost and comes back through the hub-restart path (decision 9) once
  the worker answers. A delivery the drop left unconfirmed is then found in the session file or ends in doubt
  (9.3); unlike a local process, the remote one ended out of the hub's sight, so its file never proves it
  absent: only a batch carrying a relayed owner message is resent, once, in doubt. A work session for an offline
  worker is queued and starts when the worker is reachable.

## 5. Relays and voice

### 5.1 One relay trait

Each relay (Discord, Telegram, Slack) implements one trait; everything after normalisation is shared code.

| Capability | Contract |
| --- | --- |
| Identity | Start-up check of the account (DISC-IN-01/02, TELE-01, SLACK-03); state bound to (account, owner) and refused if either changes. |
| Intake | Live stream (Gateway, long poll, Socket Mode) plus catch-up reads that start from a durable position. Emits one normalised `Inbound` (MSG-01) with a stable dedupe key. |
| Owner gate | Per relay: allowlisted sender IDs, not a bot, not the account itself, right room/topic (DISC-IN-12, TELE-04, SLACK-08). Anything else is dropped before receipt or hand-off. Text that arrives inside a request but was not written by the owner (quotes, reply parents, forwards) is labelled data (OPC-08/10/11). |
| Commit | Position, queue removal and hand-off receipt in one store transaction (DISC-IN req. 49, MSG-03). |
| Send / edit / upload | One `SendRequest` shape; outcome Confirmed(ids) / Rejected / Uncertain (MSG-05, DISC-OUT-06). Uncertain is never repeated unless the write carries an enforced deterministic nonce (Discord) or is naturally idempotent. |
| Split limit | Discord 2000 UTF-16 units with fence repair (DISC-OUT-03), Telegram 4096 (TELE-08), Slack per API. |
| Seen mark | ⏳ on admission (👀 on Telegram), in parallel with hand-off; replaced by ✅ (👌 on Telegram) after the answer is posted. Failure never re-admits the request (MSG-04, DISC-OUT-08). |
| Typing | Discord only, driven by session state (OJ-30, owner-jobs requirement 57): from turn start, renewed every 8 s, stopped at turn end, session fault or stop, and after 30 minutes of one turn (changed in 0.2.11). Other relays report "unsupported". |
| Questions | Post a form or approval card, receive answers as `Inbound::Answer` (buttons on Discord; replies on all). |
| Threads | Create and rename; a post in the work-session forum (the watched forum with a status tag) carries its status as a forum tag, nothing is archived and no title carries a status word (changed in 0.2.11; Discord threads and forum posts; Slack thread memory). Discord gives a message one thread, so a second work session's thread from the same owner message starts in that channel without a starter message, its first post a link to the message (DISC-OUT req. 53). |
| Health | Connected, last good event, receive-lag percentiles (TELE-07, MSG requirement 15). |

Shared pipeline, one implementation: normalise → gate → durable arrival queue → route (open question answer,
then the room's owning session, then Cataly; DISC-IN-13) → hand-off through the target's inbox → confirm
in the session file → commit. With `[cataly] stop_words` (off by default), a message that is only a stop
word is recorded as a hand-off to no session and interrupts the room's session's turn instead, only one
that was running when the stop was sent (DISC-IN req. 43a), and only within 60 s of its sending, so a stop
caught up or redelivered can meet only the turn the owner saw, and never one after a restart. One HTTP client and policy for all relays (MSG-06, DISC-OUT-23): 5 s connect,
10 s per ordinary call (15 s for Telegram and Slack per MSG requirement 9), no redirects, 2 MiB body cap,
reads retried with backoff, writes never retried after an uncertain outcome. Tokens never appear in logs.

**Hand-off confirmation.** A headless delivery's text starts with a short Cataly envelope line carrying the
delivery ID and, for requests, the room and message IDs. The delivery is confirmed when that line appears in a
`user` entry of the target session file (read incrementally from the last offset after the `message_end`
event). On first acceptance of a new headless work session, the bridge asks OMP to create the file
so it can record the kickoff before the model answers. The file alone does not prove delivery.
Tern deliveries are confirmed by the delivery ID in a `custom_message` entry's `details`.

**Answers.** The hub posts a session's final answer itself (DISC-OUT-07): the last assistant message of the
turn the request started, read from the session file once that turn ends (`prompt_result`, or an
`agent_end` that only awaits background work), table-rendered, split, stored in the outbox part by part, and
posted as a linked reply, or into the thread started from the request (DISC-OUT req. 25). The stop gate
(EXT-24) remains as the rare fallback. A turn woken only by Cataly's own messages (`[event]` lines, recaps)
answers no request, so its final message is posted nowhere: that is by design, not a lost answer. Cataly
tells the owner with its tool's `answer` (a follow-up to a request) or `question.ask`. A question that names
no room or thread goes to its request's room, else the room of the work session it names (`source` `lane:<key>`) or
of the work session events that woke the run. OMP dialogs of such a run take that room too. Only when no room is
known does a question go to the home channel; an approval is then denied.

### 5.2 Voice is a separate module

Voice (VOICE-01 to VOICE-24) is the `cataly-voice` crate behind a Cargo feature, so a build without it carries
no audio code (10.1). It reaches the hub only through its `VoiceHost` trait: Discord voice events from the one
Gateway connection (VOICE-03), delivery to Cataly with receipt proof (VOICE-15), status reads and note posts.
Its parts: Discord voice connection with DAVE end-to-end encryption, Opus decode/encode, 24 kHz resampling and
pacing, a realtime model session with delegated tools, a usage ledger with hard caps, and the playback-proof
queue for Cataly's replies. It has its own spending rules (9.2).

The realtime model uses `pass_to_cataly` to pass a request to Cataly and `read_status` with the `work`
part to read work-session status. The `VoiceHost` and its stored records keep their internal identities.

**Two transports to the realtime model, one session logic (owner decision 11, VOICE-11, VOICE-12).** The
session state machine, tools, ledger, pacing and playback proof are written once against a `RealtimeLink`
trait with two implementations: WebSocket (PCM frames in JSON events) and WebRTC (SDP offer posted over HTTPS,
then Opus over SRTP plus a data channel for events, through str0m). Config selects the transport; the other
is not started. Provider standby stays dropped: idle close plus wake on speech covers it. Both transports are
tested in CI against a fake realtime server and, before each release that changes voice, against the real
API under the gated live test (`tests/live_voice.rs`). OMP's own live voice (`live_connect`, docs) is not
used: it binds voice to Cataly's process and Codex sign-in and has no spending ledger.

**A second provider, Gemini Live.** With `[voice] provider = "gemini"` the same session logic runs on
Google's Gemini Live API through a third `RealtimeLink`, over WebSocket only: `setup` first, the key in
`x-goog-api-key`, PCM in `realtimeInput`, audio back in `serverContent` (JSON in text or binary frames).
Gemini has no delegation: its speech model calls the tools and Google Search itself, so the session
answers its `toolCall`s directly (same queue and status-read rules), sends no result or partial status
for a call Gemini cancels, and offers the greeting, the limit notice, partial status and reply pieces as
user turns. Gemini acknowledges none of them, so a reply piece is offered only while no model turn is
pending (none since the owner last spoke, by the local level or a transcript, or since the session sent
anything that asks for one), owner speech meanwhile puts it back, and the playback proof counts only what
follows. Every `usageMetadata` report is priced at `live_prices` by modality and added to the ledger,
since Gemini bills each turn's whole context. At `goAway` the link moves the session at the next
resumption checkpoint (or when the old connection ends) to a resumed connection: what the session sends
meanwhile is held and sent there in order, except a result for a call made after that checkpoint, which
the resumed session never made; the old connection is read to its end. Closing reads what the provider
already sent before the session ends, and queued tools no longer start. CI tests it against a fake
Gemini server (`tests/support/gemini.rs`); the gated live test covers OpenAI only.

**Gateways and client delegation.** A gateway serving GPT-Live (Vercel AI Gateway) is an `api_base`
with `provider/model` names. Where it supports only GPT-Live's client delegation
(`[voice] delegation = "client"`), the speech model only announces a delegation; the session then
runs the backend itself in `crates/voice/src/backend.rs`: stateless `/v1/responses` requests (the
transcript first, then each round's calls and results, at most 8), whose calls go through the same
tool queue and status-read rules, and whose tokens are priced at `backend_prices`. The answer, or
a failure to say, goes back as commentary for that delegation; nothing Responses-only is sent to
GPT-Live. CI tests it against the fake realtime server's client mode.

### 5.3 Phone calls

Phone calls (`src/phone/`, settings in `src/config/phone.rs`, operations in `src/hub/phone.rs`) are Rust
only and need no resident process unless 한국AI통신 incoming calls are on (below). Otherwise nothing runs between calls: no listener, no tunnel, no timer apart from the
pending escalations the hub already holds. With Twilio, a call starts a listener on `127.0.0.1` (random port) and a
`cloudflared` quick tunnel, and stops both when it ends; Twilio is asked for the call with inline TwiML that
connects a media stream to the tunnel. With 한국AI통신 (`provider = "koreaaitel"`) nothing is reachable from
outside: Cataly opens the number's agent control WebSocket, places the call through the API without a URL, and
opens the one-time media WebSocket the control connection announces (`call.outbound_ready`). That carrier has no
call time limit, so Cataly ends the call at `max_call`. The call's state is polled every 3 seconds, so no webhook and no
public address are kept. Phone audio (G.711 μ-law, 8 kHz) goes unchanged to GPT-Live, with `store: false`.

Every outbound call writes records in the state folder (an append-only line log, a live file replaced atomically and a
result), and any ending, including an error or a hub stop, still writes the result. The answer is re-read by a
Responses model while the call runs and once at the end; an empty reading never replaces a known answer. The
owner's hours (call, avoid, never), the one-call-at-a-time rule, the daily cap and the cancelling of a
pending escalation by any owner message in its room are checked in code when a call is asked for, not left to
the model. The result reaches Cataly as an `[event phone.ended]`.
With 한국AI통신 and `inbound` on, one hub task keeps the number's agent connection (reconnecting with backoff, and
waiting 5 minutes when another program took it), admits matching caller IDs only for unverified intake while no call runs,
refuses the rest as busy, and lends the same connection to Cataly's own calls; the carrier allows one per number.
Inbound intake has no live Lead, private context, or call history. The caller's bounded message is sent only
after the call, as data for review in trusted chat.
A call to someone other than the owner needs the owner's own `APPROVE PHONE <number>: <exact purpose>`
message. The hub checks both values and durably consumes the approval before any carrier request. It refuses the
owner's and the carrier's numbers, enforces the callee's quiet hours, its own call limit and a separate daily
cap, and writes only the last four digits of the number to records.

## 6. Job engine

### 6.1 One table, one stream

Every timed or watching behaviour is a row in one `jobs` table plus a built-in **job kind** in Rust:

| Kind | Source spec | Cadence (default / minimum) | Change rule |
| --- | --- | --- | --- |
| `cron`, `once`, `probe`, `stream` | WS-26 to WS-30, WS-02 | trigger / 30 s for probes | per WS requirements 52-75 |
| Cataly's timers (`hub::timers`, set by Cataly's tool) | WS req. 75a-75e | trigger | urgent `timer.fired` once per occurrence; late ones fire once |
| Promise watch (`relay::promise`, from confirmed relay posts) | WS req. 75f-75k | 5 s | urgent `promise.due` on a missed follow-up |
| `pr` (follower) | WS-24, WS-25 | 3 min | new item, state difference |
| `github` (owner PRs + notifications) | OJ-05, OJ-06 | 3 min / 1 min | new item |
| `quota` (+ limits view) | OJ-07, OJ-09, WS-23 | 5 min / 2 min | level crossing |
| `model` (fallback watch) | OJ-10 to OJ-12 | on events + 60 s | state difference |
| `spend` (spend-offer guard) | OJ-13 | on every dialog + 60 s sweep | action, reported every time; cannot be disabled or dry |
| `backup` (git + secret scan) | OJ-15 | 30 min / 5 min | health (hit set), action |
| `health` (self health, file age) | OJ-16, OJ-18, WS-34 | 2 min | health, 2 strikes |
| `items` (new-items watch, e.g. mail) | OJ-19 | 30 min / 5 min | new item |
| `digest` (owner return) | OJ-20, OJ-21 | on owner message | — |
| `unanswered` | OJ-22 | removed in 0.2.11 | — |
| `oversight` (per work session) | WS-10 to WS-22, COORD-06 | deadline-driven + 5 min sweep | state difference |
| `pressure` (host) | LANE-09 | 60 s | state difference |
| `notes` (owner-notes refresh) | COORD-36 | once a day at `notes_hour` | — |
| Ops panel publication | Ops room | on change, ≤ 1 per 60 s per destination | body difference; separate work-session board removed in 0.2.9 |
| `update` (release notice) | IR-21, IR-22 | 24 h | new version |

**Model watch with fallback on (owner decision 7).** A session on a different model than requested is now
expected after a quota wall, so the `model` job reports, it does not repair: one quiet event per distinct
fallback (`retry_fallback_applied`: from, to, reason), one note when the requested model serves again, and an
urgent event only for "no model" or for a model OMP did not report as a fallback. Returning to the requested
model is OMP's own `cooldown-expiry` revert, pinned in the overlay (OJ-11), for every fallback OMP reverts: a
usage or rate limit, whose cooldown OMP holds. OMP 19.x never reverts a refusal's fallback (it pins it and sets
no cooldown), although a refusal concerns one message and not the model's availability. So for a fallback whose
reason names no usage or rate limit the hub returns the session to its requested model through OMP's public
`set_model` before the next turn it starts, which ends OMP's fallback state before OMP's own check at that
prompt, so the two never race. The old 10/20/40-minute recovery ladder is not built. If a session is still off
model an hour after the requested provider's reset time from the quota job, the owner is told once. The work session
model pin follows the
same rule: the bridge's barrier (EXT-14) accepts the requested model and any model OMP itself announced as the
fallback target in that session, and aborts on anything else. The start-time readback (HOST req. 27) still
requires the requested model exactly.

A job instance is configuration: name, kind, enabled, cadence or trigger, per-tick deadline, dry-run flag,
destinations, kind settings (OJ-01). Several instances of one kind may exist (two backups, two mail watches).

Every job reports through one typed `Event`: time, job, subject, kind, severity, text (≤ 400 chars), optional
body, work session and thread links, urgent flag, dry flag (WS-01 requirement 2). Events are appended to the store and
to a rotating owner-readable log (10 MiB), then routed: to Cataly's inbox (urgent wakes, quiet waits), to
relay destinations, or kept locally. Messenger posts never mention anyone and pass the outgoing text checks
(OJ-26).

### 6.2 Common rules, written once

- Transition memory per (job, subject, condition), persisted; emit only on change; one warning per distinct
  failure reason; one recovery note; actions taken are reported every time (OJ-01, WS-01 requirement 4).
- First tick takes a baseline and reports nothing that already existed, except health and spend problems.
- Owner ticks commit their events, transition memory and next due time together, then publish the events
  to live followers. A crash before that commit rechecks the tick; after it, the next due time wins.
  Command jobs still commit state after their events enter the stream: a crash may repeat an event,
  never lose one.
- Per-tick deadline; an overrun cancels the tick, is reported once, and the next tick runs on schedule.
- Commands: argument vector only, no shell; one per job, four across the hub; timeout, output cap, TERM then
  KILL after 5 s; stdin closed; output to private files (WS req. 59-60, OJ req. 9).
- Dry run: full tick, events marked dry, no post, no action; dry state kept apart and discarded on going live.
  "Run once" (dry) is open to the owner and Cataly.
- Authority: only the owner changes jobs that are owner jobs; Cataly may list, run once dry, and manage its own
  stream jobs and timed jobs (WS req. 51, 74); work sessions manage nothing.
- The scheduler sleeps until the next due time (recomputed on change and on a wall-clock jump over 30 s); no
  polling loop.

## 7. Storage

### 7.1 What goes where

| Data | Store | Why |
| --- | --- | --- |
| All records: sessions, receipts, deliveries, work sessions and history, reports, steps, evidence, questions, grants, request log, owed replies, outbox, relay positions, arrival queue, inboxes, jobs, runs, transition memory, events, PR cursors, backlog, verdicts, voice ledger and reply queue, update state | **SQLite**, one file `<state>/cataly.db` | Many small records that must change together in one transaction (hand-off = queue removal + position + receipt, DISC-IN req. 49). WAL gives crash safety without the lock files, temp-file renames and torn-line repair the old product needed (EVR-41). One file to back up. Bundled SQLite means no system dependency. |
| Configuration | TOML file `<config>/config.toml` | Owner-edited; strict validation; reload on request (WS-35). |
| Secrets (relay tokens, voice key) | One file each in `<config>/secrets/`, 0600 | Read only by the hub; never in config, env of children, or logs (OPC-87). |
| Job run output, spill bodies over 64 KiB, stderr logs of children (1 MiB cap), digest bodies | Files under `<state>/files/`, 0600 | Large opaque blobs; the store keeps paths and hashes. |
| Event log for the owner | Rotating JSON-lines file, 10 MiB | Readable with ordinary tools (WS requirement 7). |
| Profile | Owner's files | Cataly edits the profile; the hub only checks, snapshots and reverts it. |
| Transcripts | OMP's session files | Owned by OMP; the hub only reads them. |

### 7.2 Rules

- **Single writer.** One dedicated thread owns the only read-write connection. Every mutation is a typed
  command sent to it; it batches commands that arrive together into one transaction. Reads use a small pool
  of read-only connections (WAL readers do not wait for the writer).
- **Durability.** `journal_mode=WAL`, `synchronous=FULL`, `foreign_keys=ON`. No other writer exists, but SQLite
  lets another connection hold the write lock for a moment: a reader that caught the WAL index mid-update
  re-reads it under that lock, and a checkpoint or the owner's `sqlite3` takes it too. So the writer has
  `busy_timeout=5000`; a lock held longer fails the write, and the hub exits (2.2). FULL costs one fsync per
  commit. The owner's wake does not wait for it: decision 15 writes an owner
  request to Cataly while its arrival, delivery and hand-off records commit, and recovery reads Cataly's
  transcript before any resend (9.3). Weaker durability stays ruled out.
  `journal_size_limit=1048576` trims the reusable WAL to 1 MiB after a checkpoint; it is not a cap
  on an active transaction or a WAL pinned by readers. Automatic checkpointing stays at SQLite's default.
- **Owner-only files.** State and config directories 0700, files 0600; symlinks, foreign owners and loose modes
  are refused (HOST-37).
- **Bounds.** Every growing table has a retention rule from its spec (7 days of delivered hand-offs, 512 receipts
  per session, 1,000 backlog events or 7 days, 30 days of once-only identities, ...) applied by
  a daily maintenance job; the writer's page cache is capped at 1 MiB and each reader's at 256 KiB.
- **Migrations.** Ordered SQL files embedded in the binary; `PRAGMA user_version` is the schema version. Before
  a migration the hub writes `VACUUM INTO <state>/backup/cataly-v<N>.db`. Each migration declares whether it is
  additive; the store records the lowest schema a binary must know to open it (`meta.min_reader`). A binary
  older than that refuses to start and names the backup to restore. No down-migrations.

### 7.3 Schema outline

| Group | Tables |
| --- | --- |
| Meta | `meta` (schema version, min reader, install ID), `bindings` (relay account + owner pairs) |
| Sessions | `sessions` (handle, role, runtime, cwd, model, state, bound IDs, stop record), `receipts`, `deliveries` (PATCH-01 states), `inbox` (target, sender, text, state, identity), `once_ids` |
| Work sessions | `lanes`, `lane_history`, `lane_runs`, `queued_launches`, `open_dedupe`, `shell_rules`, `shell_grants`, `worktrees` |
| Evidence | `reports`, `steps`, `step_receipts`, `evidence_seen`, `published_files`, `file_versions`, `learned_rules` |
| Owner | `questions`, `grants`, `requests` (request log), `owed_replies`, `consent`, `thread_owner` |
| Relays | `positions`, `arrival_queue`, `handoffs`, `outbox_parts`, `read_marks`, `thread_journal`, `room_notes`, `recall_rows`, `slack_threads`, `status_posts` |
| Jobs | `jobs`, `job_runs`, `job_memory` (transition memory), `events`, `event_cursors`, `prs`, `pr_cursors`, `backlog_items`, `planner_runs`, `verdicts` |
| Voice | `voice_days`, `voice_replies`, `voice_state` |
| Release | `update_state` (last check, announced, silenced) |

`lanes` is indexed by its record's session handle and session ID (schema 15, additive): the shell
veto, model checks, bridge hellos and a worker's parent lookup read only the work sessions they name.

## 8. Control plane

- **One socket.** Unix stream socket `hub.sock` in a 0700 directory the hub creates: `$XDG_RUNTIME_DIR/cataly/`
  on Linux, `/tmp/cataly-<uid>/` on macOS (its per-user temp path is too long for the 103-byte limit). The
  socket is 0600. A stale socket is removed only after a refused connect; the exclusive `hub.lock` is the real
  single-instance guard (DISC-IN-25, WS-32).
- **Authentication by the file system.** The directory and socket modes, plus a peer-credential check
  (Tokio's `peer_cred`: `SO_PEERCRED` on Linux, `getpeereid` on macOS) that the connecting UID equals the
  hub's. Other UIDs are closed without a reply (HOST req. 72).
- **Authority above that.** Same-UID processes are not a security boundary, so authority is assigned, not
  claimed: a bridge connection gets the role assigned by the hub at hello (`lead` or `lane` with key and run,
  none); a CLI connection is the owner, unless its peer PID descends from an OMP child the hub spawned, in which
  case it gets that session's role, which refuses every owner verb. This is the one gate on a session's `cataly`
  commands: the shell veto does not judge them (section 9.1), so a work session may run read-only verbs.
  It does not claim to stop deliberate escape by code running as the owner.
- **Protocol.** Newline-delimited JSON, at most 1 MiB per line, 64 connections, 60 s idle close (HOST req. 73-74).
  Request `{v, id, method, params}`; reply `{v, id, ok}` or `{v, id, err: {code, message}}`. Streams
  (`events.follow`, `session.follow`) send `{v, id, item}` lines until cancelled. A request runs to completion
  even if its caller disconnects; every mutating method takes an optional caller request ID for dedupe.
  `events.since` pages fit the line limit with room for the reply envelope. Without `after` or
  `since_ms`, they keep the newest selected events; with either cursor, they keep an oldest-first
  prefix. Byte-limited replies include `more`, an `after` cursor for reading omitted events. In
  latest mode it replays the selected range from its old end, possibly repeating newer events
  already shown. The CLI prints this hint on stderr, leaving JSON event lines unchanged.
- **Bridge link.** Same socket: `hello` (protocol version, OMP version, launch token, session ID and file, PID,
  cwd, agent kind, run mode) → role answer with guidance text, tools to show, model pin, shell-rules flag. Then
  events with per-connection sequence numbers, heartbeats every 15 s (45 s = closed), bounded buffering on the
  bridge side (1,000 events or 1 MiB), snapshot on reconnect (EXT requirements 3-16). An unanswered first hello
  retries with the same session and private random hello ID; the launch token stays bound to that identity until
  a subsequent bridge request acknowledges the welcome, without extending the token's original lifetime.
- **Versioning.** `v` is the control protocol major (starts at 1). Fields are only added within a major;
  unknown fields are ignored; unknown methods answer `unknown_method`. The bridge carries its own extension
  protocol version; a mismatch gets role `none` and an owner notice. The CLI and hub come from one binary, so
  they only differ for the seconds of an update; a mismatch answers "restart the hub".

## 9. Safety rules enforced in code

### 9.1 The owner's word (plan §7)

Two limits remain, and nothing else: the word must really be the owner's, and on its own Cataly does
nothing dangerous (spend, delete or discard what it did not make itself, publish, merge or deploy). When the
owner's word names an act, Cataly does it in that turn without asking again, for every target the word names or
that meets a condition it sets (owner decision of 2026-12-07); worries (red CI, unsent work, cost, what a restart
interrupts) go into the result. A refusal names what was blocked, why, and what to say instead. Nothing sends
the owner to a terminal except steps that need his own hands: the Discord Developer Portal, pasting a token,
inviting the bot.

- Every control method declares the authority it needs: `Owner`, `Lead`, `Lane(own key)`, `Job`, `Hub`.
  One dispatcher checks it; handlers never re-derive authority from text (OPC-10).
- A request is admitted only through a relay's owner gate. Text inside it that the owner did not write is
  passed in a separate data field (OPC-08, OPC-11).
- **The owner's word** is `hub::owner::word`: the op's `message` must name an owner message the relay
  admitted and handed to Cataly with words of his own. A non-owner's message, `[data]`, a replied-to or
  forwarded message, an attachment alone, a work session's thread message, a tool result, a page or memory is not
  one. The store admits a disruptive act once per owner message and a reset once per account in that message.
  Timeouts, silence and recommendations never authorise (OPC-05, OPC-09, OPC-51).
- Owner-bound ops on the `cataly` tool: `update.install`, `hub.restart`, `chat.restart`, `config.reload`,
  `job.enable`/`job.disable`, `work.stop`, `voice.restart`, `voice.reply`,
  `model.set` (model), `persona.set` (Cataly's name and personality, into the
  `[cataly] instructions` file; the name must be a word of his message and the text whole sentences or whole lines of it, verbatim, shown back to him after saving), `avatar.set` (the
  bot's avatar and the application icon from the one image attached to the owner's own message: the hub
  reads the message from Discord and downloads the image only from Discord's CDN, every redirect checked,
  under one deadline), `worker.add` (with optional `work` capacity), `omp.reset` (one reset per
  account the owner requests), and `secret.show` (text unmasked, to the owner alone by Discord
  direct message). `pr.follow`/`pr.unfollow` need no `message` (owner decision of 2026-12-07):
  following a PR only reads it and reports to the owner, and unfollowing undoes it.
- Work session overrides with `message` use the same `word` and `once`: `work.open` past the session or
  worker cap, `work.close` despite unsent work or open checks, and `work.reopen` of a live work session.
  Worktree preservation, session identity, spending and proven writer-exit boundaries still hold.
- Work session tools cannot open, close, post to the owner or lift their own limits (OPC-57).
- Cataly's goal tool may not create goals (Cataly idles without one, OPC-36); work session goals are set by the
  hub from the request and done checks. If OMP refuses the goal, Cataly warns the owner and the session runs.

The shell veto is an accidental-command guard, not a sandbox. It inspects submitted shell lines for
recognizable spend commands (rule 0, `hub::shell_rule`: the command word past shell keywords, the
words after a command that runs its arguments (`env`, `sudo`, `doas`, `xargs`, `timeout`, `nohup`,
`nice`, `exec`, `command`, `time`, `stdbuf`, `setsid`, `eval`, `ssh` or a shell), the command lines
given to `eval`, `ssh` and shells and in an `env -S` string, the commands `find -exec`, `-execdir`,
`-ok` and `-okdir` run, and command substitutions; other words are text), but cannot contain
arbitrary scripts, decoded commands, inherited variables or later subprocesses. It does not judge
`cataly` commands; the role checks above refuse a session's owner verbs. Debug adapters and
language servers can execute without a bash call. Owner-installed MCP and extensions are trusted
executable integrations, not isolated plugins. One consequence: the bridge judges the command in
the `tool_call` event, and OMP runs the input the last `tool_call` handler returned, so another
extension that replaces a bash call's `input` runs its own command past the veto, whatever the load
order. No public OMP surface shows a handler the merged input before execution, and
`tool_execution_start` does not wait for handlers, so Cataly cannot refuse it there. Cataly does not
try to detect it. The hub's role checks remain necessary, but same-UID
code and external brokers are outside this accidental-command threat model (section 8).

### 9.2 Accidental-spend guards (fallback allowed)

Owner decision 7 permits fallback to another configured model when a quota runs out. Cataly guards
against accidental reset redemption, credit purchases and enabling paid overage; these controls do
not establish a hard no-spend guarantee:

- `NO_REDEEM` pins all five OMP auto-redeem keys to `no`: `codexResets.autoRedeem5h`,
  `codexResets.autoRedeemWeekly`, `claudeResets.autoRedeem5h`, `claudeResets.autoRedeemWeekly` and
  `claudeResets.autoRedeemFable`. This stops only OMP's automatic redemption in the configured session.
  An explicit CLI/API request with usable credentials need not consult those settings. The hub runs
  `omp usage reset` only for Cataly's `omp.reset`. The lead matches the owner's explicit choices to
  listed accounts, honors exclusions and asks about ambiguous names. The hub admits one attempt per
  canonical provider and numeric credential ID per message, one account at a time. Listing spends
  nothing. Before starting OMP it records the target and the old message key together in `once_ids`.
  A companion marker distinguishes these writes from older spends with no known target. Those block
  every account, as does a rollback to a message-only reader. A failed attempt stays claimed.
  The bridge refuses recognizable submitted reset commands from every session as a non-overridable
  shell rule (OJ-13, OJ requirement 38), not as containment of other execution paths.
- Spend-offer dialogs (built-in phrases plus owner phrases) are answered with cancel within 1 s, never with
  "no" or a remembered choice; a dialog that stays is cancelled again, the session is fenced, and the owner is
  alerted. Three offers in 10 minutes fence the session.
- `get_state.usageLimit` reporting `extraUsage` fences the session before its next request, because that
  request could bill overage.
- **Fallback is OMP's, not Cataly's.** The overlay sets `retry.modelFallback: true`. Which errors walk a chain
  (`retry.fallbackOn`) and the chains themselves (`retry.fallbackChains`) come from the owner's OMP config,
  or from Cataly's `[fallback]` config section when the owner sets it there (`cataly setup`, or Cataly's
  `model.set` on his word), in which case the overlay carries
  it. Cataly never invents a chain. OMP only falls back along a configured chain, so with none configured,
  "on" changes nothing and health shows that as INFO.
- The hub itself changes a session's model only back to that session's requested model, with readback; it has
  no code path that picks another provider, account or model. Only `model.set` on the owner's word changes
  the requested model, as the owner names it.
- A fallback to a metered (API-key) model bills per token. An owner-set OMP cost limit is a
  session backstop, not a provider billing firewall. OMP's limits reach every hosted session,
  Cataly's long-lived chat included, from its settings or from `[sessions] extra_flags`: only the
  cost cap (`session.maxCost`, `--max-cost`) stops model requests; the cost warning
  (`session.warnCost`, `--warn-cost`) only warns; `--max-time` is a time limit after which OMP
  runs no more model turns while the process stays up. `cataly config check` says so for those flags, found by name only (OMP refuses an invalid value at start). A
  refusal at the cost cap (a prompt's `error.code: "cost_cap"`, or OMP's `notice` with
  `source: "cost-gate"` and `level: "error"`, which also comes in a goal's own turns) is no usage
  limit: it does not quota-block. The session tells it once until an assistant answer after it
  shows requests going out again (`stopReason` `stop`, `toolUse` or `length`), or the session
  starts again. A completed prompt does not re-arm it: a local slash command completes with no
  model call, and OMP's late result of a turn answered before the cap can follow the cap's notice.
  For Cataly's chat, which cannot answer then, it goes to the owner directly
  (`session.cost_capped`, the home room like the other owner notices); for a work session, as an
  urgent alert in its thread. Tern sessions show the cap in their terminal only.
- Quota exhausted for good (a turn ends with a usage-limit error in `prompt_result`, meaning the chain is
  exhausted or absent) marks the session quota-blocked: no nudges, reminders or deliveries other than owner
  requests; Cataly is told once (OPC-58, OPC-64). A completed turn ends the block. Cataly's block
  is kept in `meta` (`lead_quota_blocked`), so its next session after a sleep, a restart or a hub
  restart starts blocked too.
- Guidance text for Cataly and work sessions says: never redeem a reset, buy credits, enable overage or switch
  account, provider or model yourself; OMP's configured fallback may change the model for you; when it is
  exhausted, stop, save progress and report. This replaces the stricter "no switching" wording in LANE req. 13
  and OPC-63/64.
- Usage never holds a session start (OJ-08 dropped in 0.2.4): the `quota` job only warns once per level.
  Leftover: a quota job's `hold` key is accepted and ignored (`cataly config check` warns about it).
- Voice has its own paid budget: explicit opt-in, owner-entered prices, daily, total and spending caps
  checked before every call starts, hold after any failure, never a paid retry (VOICE-19, VOICE-20).

`NO_REDEEM` does not disable already-enabled overage, metered fallback, auxiliary model tools or cloud
scans. Not passing relay secrets is not credential isolation: owner-listed provider variables and
same-user stored OMP authentication can still authorize requests outside these guards.

A hard no-spend guarantee would require hosted code to have neither readable account credentials nor
a broad broker token: use a separately protected, endpoint-restricted inference gateway with server-side
budgets, no reset/billing/account mutations, and provider-side overage disabled. Separate OS identity
or equivalent filesystem/process isolation must protect owner state and the hub's owner-only control
path, including remote workers and shared MCP/LSP brokers. This credential isolation is not built.

### 9.3 Uncertain delivery without duplicate effects

- Every outside write ends confirmed, rejected or uncertain. `sys::retry_once` permits one
  replay only where the receiver deduplicates the original ID or absence is proven. A Discord
  nonce replay is limited to 60 seconds from the first attempt, inside its recent-nonce window.
  Telegram and Slack uncertain writes are not replayed. A final headless transcript proving
  absence after the process exits permits one replay into that same conversation; a missing
  entry in a live process does not. Tern keeps its existing delivery-ID deduplication.
- Uncertain outcomes stay visible, but do not fence later messages or prevent Cataly's idle sleep.
  No manual confirm/release operation changes them. Panel creation is reconciled against the
  bot's own history: edit the found panel, create only on proven absence, and wait on a failed read.
- A message found in another session's file is "misdelivered": never resent, owner told once.
- A message to a busy session goes in at its next tool boundary, not at the end of its turn: a turn OMP
  streams gets a `steer`, a turn that only waits for background work a `follow_up` (with nothing streaming,
  OMP starts a run for either at once, and the terminal runtime's bridge steers only a streaming turn), an
  idle session a `prompt`, and a session waiting on a dialog nothing (a steer would end OMP's `ask`). OMP's
  answer to a steer or follow-up only says it was queued; the entry in the session file confirms it, and
  OMP writes that entry only when it takes the message in. So a written batch is not in doubt while OMP
  still holds it (its readback counts the queue, which keeps the session busy) or the session is busy (in
  a turn or a dialog), however long that takes; doubt needs a real signal: the 30 s for its entry run once
  the session is idle, from the end of the turn the batch went into (PATCH-01 rule 10), and a process that
  ended or a session that changed is decided as below. Cataly and each work session check an unconfirmed batch
  every 5 s; a work session only while one is unconfirmed, re-armed by its session's next event. OMP sends a user
  message's event before it appends the entry, so both also check again 100, 300 and 700 ms after that
  event. Each inbox takes one flush or delivery at a time, so two never write the same rows; a work session's inbox
  lock is taken after its turn lock, never before.
- A session that takes no input (held for its model, a dialog open, its goal paused or blocked) gets no batch:
  nothing is recorded or written for it, and its waiting messages are not polled. Cataly's inbox is flushed
  again when the session takes input again (an accepted model, a resumed goal, an answered dialog).
- A relayed owner message with an uncertain result never holds its room. Its original request
  and outcome remain recorded, Cataly hears once, and later messages continue. The same ID
  is never treated as a fresh request. A failed hand-off remains distinct from uncertainty.
  Rooms an earlier version held for an uncertain hand-off lose that hold when the hub starts.
- **Early wake (decision 15).** An owner request from a relay that goes to Cataly alone is written before its
  records commit, under a delivery marker derived from its request ID; on Discord, whose Gateway never
  replays a message to a new session, a live message is also handed off while its arrival commits (the
  room's position stays below it until then, so a crash leaves it to the catch-up read). A message not read
  live in this hub run (restart, catch-up, a hand-off made again) is looked up in the current and previous
  Cataly's transcript before any send: found means delivered; a transcript that cannot be searched makes it in
  doubt (Cataly gets its text once in a notice, never as a request); if Cataly is not running yet, it waits.
  Written with a record that then fails to commit is in doubt, never resent. Senders that cannot prove a
  request was not written before (Telegram and Slack redeliver live, `cataly chat send` retries with the same
  request ID, work session messages, notes) commit first.
- Remote approvals (off by default) deny on any doubt: a card that cannot be posted, an unacknowledged press,
  or a run that ended.

### 9.4 Bounds on every external call

Every call to OMP, the network, the file system or a subprocess has a timeout, a size cap and a recovery
path. The values come from the specs; the main ones:

| Call | Bound |
| --- | --- |
| `omp --version` / probe / start / rpc response / stdin write | 5 s, 4 KiB / 20 s / 30 s (work sessions 180 s) / 15 s / 15 s |
| OMP close | 15 s, then TERM, 5 s, KILL |
| `omp session lease`, `omp usage --json` | 10 s / 15 s, 1 MiB |
| rpc frame | 1 MiB per line; 64 MiB reassembled on v2 |
| Discord REST / Gateway | 5 s connect, 10 s total, 2 MiB / connect 10 s, HELLO 10 s, READY 20 s, frame write 3 s, frame 1 MiB |
| Telegram long poll / Slack calls | 25 s wait + 10 s / 15 s |
| `gh` / git local / git push | 60 s (GitHub reads in done checks 120 s) / 60 s / 300 s |
| Job commands | per job (default 30 s, max 1 day) |
| Bridge: connect / report tool / job tool / shell veto / stop gate | 1 s / 10 s / 60 s (longer for `answer`, `hub.restart.result`, `avatar.set`; a stopped turn ends the wait at once) / 2 s / 1 s |
| Session file reads | header 64 KiB (1 MiB for reopen); replies start at retained request/search offsets or the last 8 MiB, searching the unread prefix within 2 s; delivery-marker search whole file within 10 s; over 64 MiB, only positive reply or marker evidence in the last 8 MiB is usable |
| Release check / install downloads | 15 s, 1 MiB / connect 10 s, 120 s per asset, binary ≤ 128 MiB |

### 9.5 No panics

- `unsafe` is forbidden in every crate (`#![forbid(unsafe_code)]` through workspace lints).
- Clippy denies `unwrap_used`, `expect_used`, `panic`, `todo`, `unimplemented`, `indexing_slicing`,
  `dbg_macro` and `print_stdout` outside the CLI output module; tests are exempt.
- Errors are typed per module (plain enums with hand-written `Display`) and carry one class used for decisions: `Transient` (retry with
  backoff), `Rejected` (tell the caller), `InDoubt` (fence, never retry), `Fatal` (stop the task).
- Release builds keep `panic = "unwind"` so a bug in one task is caught at its supervisor (2.2) instead of
  ending every session; a panic is logged with its location and counted in health.

## 10. Workspace, dependencies, lints, tests, CI

### 10.1 Layout: two crates

Owner decision 13 asks for the lightest structure with one implementation per concern. A crate boundary is
kept only where it buys something concrete; everything else is a module of one crate, separated by module
privacy (`pub(crate)` at most) rather than by packages.

| Crate | Contents | Why it is its own crate |
| --- | --- | --- |
| `cataly` (one package, `lib` + `bin` targets) | Modules: `cli`, `hub` (start-up, supervision, socket, dispatcher), `proto` (control and bridge messages), `sys` (paths, modes, atomic writes, locks, peer credentials, host readers, signals, sd_notify, stall detector), `log`, `store`, `omp` (rpc-ui client, launch, overlay, probe, session-file reader, usage and lease parsers), `host` (`Runtime` trait, headless, tern, session actors, deliveries, inboxes), `relay` (trait, pipeline, `http`, `text`, `discord`, `telegram`, `slack`), `jobs` (scheduler, events, routing, job kinds), `lanes` (lifecycle, reports, evidence, done checks, oversight, questions, profile) | The product. The `lib` target exists only so integration tests and the contract suite can call modules directly. |
| `cataly-voice` (optional dependency behind the `voice` feature) | Discord voice connection, DAVE, Opus, resampling and pacing, realtime model over WebSocket and WebRTC, usage ledger, reply playback queue | (1) **Dependency kept out:** libopus (C), the DAVE/MLS stack and the WebRTC stack compile and link only in voice builds. (2) **Feature gate:** a build without voice contains none of it. (3) **Test seam:** the crate defines a small `VoiceHost` trait (delivery to Cataly with receipt, status read, note post, Gateway voice events in); `cataly` implements it, and voice tests run against a fake host and a fake realtime server. Cargo forbids a dependency cycle, so the narrow trait is enforced by construction. |
| `extension/cataly.ts` | The bridge, at most 600 code lines (non-blank, non-comment), with its own tests | Not Rust; OMP loads TypeScript. |

Removed boundaries, and why nothing is lost: `proto`, `sys`, `store`, `omp`, `host`, `relay`, `jobs` and `lanes`
had no feature gate, no dependency that only they use, and no consumer outside the hub, so as crates they
bought only compile-time parallelism. `testkit` becomes `tests/support/` (fakes use dev-dependencies, which
never enter the product). If the incremental debug build of `cataly` exceeds 30 s on the CI runner, the module
with the largest share is split out then, along a module line that already exists; not before.

**One implementation per concern.** Shared modules and their users, so nothing is written twice:

| Concern | One module | Used by |
| --- | --- | --- |
| rpc-ui framing, correlation, v2 chunks | `omp::rpc` | probe, headless runtime, health check, contract suite |
| Session-file reading (incremental, bounded, file identity checks) | `omp::transcript` | delivery confirmation, answer capture, in-doubt search, spend totals, model watch, reopen header checks |
| HTTP policy (deadlines, caps, retries, 429, outcome classes) | `relay::http` | all relays, voice signalling, GitHub release check, web done checks |
| Text splitting, table rendering, width and cuts | `relay::text` | all relays, board, CLI output |
| Delivery into a session (inbox, batching, in doubt, receipts) | `host::inbox` | relay hand-off, job events, oversight, messages from Cataly to work sessions, voice delivery to Cataly |
| Transition memory and once-per-change emission | `jobs::memory` | every job kind, host notices, oversight |
| Bounded subprocess (argv, timeout, cap, TERM then KILL) | `sys::command` | `omp --version`, usage, lease, `gh`, `git`, job commands, done checks |
| Atomic owner-only file write | `sys::fs` | overlay, spill files, config setup, install |
| Secret-shape masking | `sys::secrets` | backup scan, outbound posts, recall store, profile check |

No `build.rs` beyond embedding the version and migrations. The extension's version constant is generated from
the Cargo manifest at release time (IR requirement 6).

### 10.2 Dependencies

Policy: few, well-known crates; each recorded in `docs/third-party.md` with licence and source
(`docs/provenance.md`); `cargo deny` allows only MIT, Apache-2.0, BSD-2/3-Clause, ISC, Zlib, Unicode-3.0, CDLA-Permissive-2.0 and
public domain (SQLite); no copyleft in the binary. Default features off; each enabled feature is justified.
A crate stays only if writing its job in-house would be large or risky; each row says what it saves.
CI holds the number of packages each build depends on (proc macros included) on each release target to a checked-in
count (`scripts/dependency-ceilings`), changed only in the pull request that changes the dependencies, with its reason. Licences
checked on crates.io on 2026-11-25.

| Crate (core) | Licence | What it saves |
| --- | --- | --- |
| tokio | MIT | An async runtime, child-process pipes, Unix sockets, signal handling and worker standard I/O |
| serde, serde_json | MIT OR Apache-2.0 | Correct JSON for every wire format and the store's JSON columns |
| rusqlite (bundled) | MIT; SQLite public domain | A crash-safe transactional store (section 7) |
| hyper, hyper-util, http-body-util, tokio-rustls, webpki-roots | [Per-crate licences](docs/third-party.md) | HTTP/1.1 and TLS for `relay::http`. The [measured comparison](docs/measurements.md) justified using hyper directly instead of reqwest. |
| ring (as the rustls crypto provider, also used directly) | Apache-2.0 AND ISC | Already in the tree for TLS, so it also supplies SHA-256, secure random tokens and nonces, ed25519 release-signature verification and AES-GCM for Discord voice transport. Replaces sha2, getrandom and ed25519-dalek. |
| tokio-tungstenite (`handshake`) | MIT | WebSocket framing for the Discord Gateway, Slack Socket Mode and the realtime model; TLS uses the existing connector |
| futures-util (`sink`, no defaults) | MIT OR Apache-2.0 | The stream and sink traits of the WebSocket stream; adds no weight because tokio-tungstenite already depends on it |
| toml | MIT OR Apache-2.0 | A full TOML parser for the owner-edited config |
| jiff | Unlicense OR MIT | IANA time zones, DST gaps and repeats (WS req. 52), ISO instants |
| regex | MIT OR Apache-2.0 | A linear-time engine for owner-supplied patterns: shell rules, stream filters, secret patterns, spend phrases |
| unicode-width | MIT OR Apache-2.0 | Unicode tables for display width |
| zip (`deflate-flate2-zlib-rs`, no defaults) | MIT | Reads stored and deflated Superkit ZIPs while Cataly caps extracted bytes; no system unzip |
| rustix (fs, process) | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | Safe `statvfs`, `getrusage` and `kill(SIGTERM)` to own children without `unsafe` |
| sysctl (macOS only) | MIT | Safe in-process reads of host memory, memory level and load average; brings byteorder, enum-as-inner and heck |

| Crate (`cataly-voice` only) | Licence | What it saves |
| --- | --- | --- |
| davey | MIT | Discord's DAVE end-to-end encryption (MLS); brings openmls and RustCrypto, voice builds only |
| audiopus (bundled libopus) | ISC; libopus BSD-3-Clause | The Opus codec |
| str0m (`rust-crypto` backend, no default features) | MIT OR Apache-2.0 | Sans-I/O WebRTC (ICE, DTLS, SRTP) for the realtime model's WebRTC transport, with no C crypto |

Voice build note: the voice build pulls in three things this table does not name.
(1) chacha20poly1305 (Apache-2.0 OR MIT) for Discord's XChaCha20 transport mode, the fallback when a voice
server offers no AES-256-GCM. (2) str0m's DTLS comes from dimpl, which links AWS-LC (aws-lc-rs/aws-lc-sys,
ISC and Apache-2.0 family), so "no C crypto" does not hold for the WebRTC transport; every licence is on the
allow list. (3) davey's MLS stack uses the hpke-rs crates, licensed MPL-2.0 (file-level copyleft), used
unmodified with their source published; `deny.toml` allows MPL-2.0 for the hpke-rs crates alone. All three
compile only into voice builds.

| Crate (dev only) | Licence | What it saves |
| --- | --- | --- |
| hyper (server feature) | MIT | Fake HTTP servers in tests; the client is already a core dependency |

Removed from the first draft and written in-house instead: **lexopt** (the CLI grammar is "verb, then flags
whose value is the next word verbatim", COORD-53, about 150 lines), **tracing / tracing-subscriber** (a `log`
module writing JSON lines with level and key-values to stderr or a file; the hub has no span tree to justify
them), **thiserror** (hand-written `Display` for a few error enums), **sha2 / getrandom / ed25519-dalek**
(supplied by ring), **tempfile** (a test helper making unique directories under the target folder), **songbird**
(too large; the Discord voice protocol pieces are written in
`cataly-voice` on tokio, ring, davey and audiopus). The hub lock uses `std::fs::File::try_lock` (stable since
Rust 1.89.0). Cron parsing, the HTML form reader (DISC-OUT req. 60) and sd_notify (`std` Unix datagram) are
in-house because the specs define them exactly. The core and voice crates share the strict padded base64 codec in
[`src/sys/base64.rs`](src/sys/base64.rs).

OMP extensions from other projects are dependencies of a second kind: Cataly may install one at run time on
the owner's machine, so its files never enter this repository or a release. Each is fetched from its own
repository at a pinned commit and verified against it, runs on stock OMP (it carries no OMP patch,
principle 1), has a licence that lets every owner use it (none missing, none non-commercial), and has a row in
[`docs/third-party.md`](docs/third-party.md). Its licence need not be on the crate allow list above: nothing
of it links into the binary.

### 10.3 Lints and style

Workspace `[lints]`: `unsafe_code = "forbid"`, `missing_docs = "warn"` on public items, Clippy `pedantic` as
warn plus the deny list in 9.5; CI runs with `-D warnings`. `rustfmt` with defaults. Pinned toolchain in
`rust-toolchain.toml`. Bridge: TypeScript strict mode, type-checked against the public extension types of each
OMP version under test, `biome` for lint and format.

### 10.4 Tests

| Level | What | Where |
| --- | --- | --- |
| Unit | Pure rules: status precedence, splitting, table rendering, cron, owner gate, transition memory, done checks, shell rules | next to each module; property tests where the spec states an invariant ("applying twice changes nothing", "parts joined equal the input") |
| Store | Migrations forward from every released schema; crash injection between write and commit | `store` module |
| Fake servers | Discord Gateway + REST (resume, op 7/9, close codes, 429 buckets, nonces), Telegram long poll (409, 429, offsets), Slack Socket Mode and Web API, OpenAI-compatible model with scripted replies, realtime model (WebSocket and WebRTC signalling), GitHub via a fake `gh` | `tests/support/`, loopback only (DISC-OUT-27) |
| Contract suite | Stock OMP in an isolated agent directory (`PI_CODING_AGENT_DIR`) with the loopback model in `models.yml`: probe; ready and negotiation; prompt, follow-up, steer, abort; `prompt_result` and `session_settled`; dialogs of each method; goals; resume and identity checks; lease; bridge load, hello, inert behaviour in ordinary sessions; delivery confirmation from the session file; PATCH-01 rules through real session changes | `tests/contract`, 30 s per case, 10 min total (PATCH-12) |
| End to end | Hub + fake relays + stock OMP: request to answer posted; work session open to close; job delivery; restart recovery | `tests/e2e` |
| Benchmarks | Section 2.3 measures | `tests/bench`, results kept as CI artefacts |
| Live voice | Both transports against the real realtime API: connect, one spoken exchange from recorded audio, delivery to Cataly with receipt, cap stop | `tests/live_voice`, ignored by default; runs only with the owner's key in the environment and an explicit spending limit the owner approved; never in CI |

### 10.5 CI matrix

| Workflow | Runners | Contents |
| --- | --- | --- |
| On every pull request and push to `main` | `ubuntu-latest` (x64; the owner's self-hosted `cue` runner for `targets`, `cargo deny` and the two x64 build jobs while the variable `CUE_RUNNER` is `on`, never for a fork's pull request), `ubuntu-24.04-arm`, `macos-latest` (arm64), `macos-15-intel`; a pull request runs the macOS rows only with the label `macos` | fmt, clippy `-D warnings`, tests with `--locked`, `cargo deny`, bridge type check and tests, release build, binary size and idle memory, each failing past its per-target limit in `ci.yml`; every `contract*` suite against both OMP 19.1.1 (the minimum) and the latest stock release, resolved once per run, each verified against its published `SHA256SUMS.txt` |
| Nightly | same four | The same minimum/latest stock-OMP contract jobs (IR-38) |
| After a nightly or dispatched run on `main` (`omp-follow.yml`) | `ubuntu-latest` | Reads the run's latest-OMP contract jobs. A release newer than `TESTED` that passed on all four targets: a pull request raising `TESTED`, its body linking the run. One that failed: the issue "OMP vX.Y.Z breaks the contract suite" with the failing tests, targets, run link and log excerpts. An open pull request or issue is updated, never duplicated (`scripts/omp-follow.sh`) |
| Release (tag `v*`) | all five targets | Requires a green full `ci` on the tag commit from a push to `main` or an all-platform dispatch. It never starts CI itself; then the double build and the artifacts `binary-<target>` with their digests. Signing and publication are `scripts/publish.sh` on the owner's machine (section 11.4) |

Third-party actions are pinned by commit hash; workflow permissions are read-only (`contents: read`; the release
lookup of a green `ci` run has `actions: read` alone) except, in `omp-follow.yml`, the job that writes the
`TESTED` pull request (`contents`, `pull-requests`) and the one that writes the issue (`issues`).

### 10.6 The bridge in one page

Kept, in order of necessity (EXT "what must remain"): recognise a Cataly session (launch token or session
marker entry) and stay inert otherwise, with no handlers beyond `session_start`/`session_switch` until accepted;
one client connection with hello, heartbeat, reconnect and bounded buffer; forward events and snapshots; two
tools registered after hello with schemas and descriptions supplied by the hub: `cataly` for Cataly and
`cataly_work` for work sessions. Each takes an `op` and typed arguments, so new operations need no bridge
release. Call these tools directly, not through `bash`: inside OMP the tool name can shadow the CLI.
The hello's `renamed_tools` capability selects those names. Without it, the hub advertises only
`cataly_lead` or `cataly_lane` for the authenticated role, including after a session switch, so an
older extension still executes its tool. Version-1 CLI wire method and status-area names stay stable.
The owner's own actions, such as a restart, a config reload, jobs on or off, a followed PR, voice, the
model, a worker or a reset he names, are `cataly` ops bound to his message. `hub::owner` requires an
authenticated hand-off to Cataly in the owner's own words; the op then uses the same dispatcher method
or CLI command with the owner's authority. A restart runs once per owner message, a reset once per
named account in that message (9.2). A hub restart
restarts the service that runs the hub (`systemctl --user restart`, `launchctl kickstart -k`; in place with
no service), even while work sessions run, once Cataly's reply is posted. `hub.restart` records one
owner-requested check or report in `follow_up`, or a read-only check of existing work when it is omitted.
After verifying the acknowledgment as its own posted reply, the hub arms that follow-up; when it cannot
(the acknowledgment was joined with a later reply, let go or in doubt), the hub restarts all the same
and tells the owner the follow-up will not run.
Startup admits one lead inbox entry for it. The lead posts its result with `hub.restart.result`
on the original message, using the acknowledgment's destination and one stable
outbox key. Until that result is stored, the stop gate reminds the lead of it (three reminders, even
after a final message, which never posts it). Startup does not repeat an owner operation or take work
from the archived request list.

On another hub restart with work sessions to recover, the existing `hub.resumed`
event reports the recovery counts to the configured home room and wakes an auto-starting lead once
to inspect current work without replaying it. Outstanding replies alone recover on their original
routes without a separate home-room post. The first startup, an idle restart without a follow-up,
the private handover of 0.2.10 requests, and ordinary relay reconnects do not start a lead turn this
way. A dispatched `hub.restart` follow-up has its own original-message route and takes the place of
this proactive notice. A verified version change also wakes the lead when there were no open
work sessions or replies. The existing update or rollback notice reports that change to the owner,
instead of a second home-room recovery notice.

The bridge also supplies
fingerprints and background-job completion facts from the live branch; hooks that exist only inside OMP
(shell veto, subagent-spawn veto, system-prompt append, model barrier, stop gate, tern form interception);
session marker and resumed-transcript ownership; tern control commands. It holds no records, no credentials,
no files and no child processes.

### 10.7 Reused code

Apart from code written from `spec/`, Cataly holds only Rust the owner wrote himself, checked file by file and
listed in `docs/provenance.md`. Each reused file was adapted, not adopted: renamed to this glossary, placed in the
module named here, made to implement this design's traits (`Runtime`, `Relay`, `VoiceHost`, the `omp::rpc`
client interface) and to use the `store` module for anything durable. Its own persistence, locking, logging or
HTTP layers were removed in favour of `store`, `log`, `sys` and `relay::http` (decision 13: no second
implementation). Reused modules meet sections 9 and 10.3 and have the same tests as any other module.

## 11. Install and update

### 11.1 Single binary

One executable per target: `linux-x64`, `linux-arm64`, `darwin-arm64`, `darwin-x64` and `windows-x64`
(static musl on Linux, native MSVC on Windows). One extension file, the same for all.
Release assets include the target binaries, `cataly.ts`, `install.sh`, `install.ps1`, the native
Windows setup wizard, `SHA256SUMS` and `SHA256SUMS.sig` (IR-02, plus 11.4). Windows uses stock OMP headless or in Tern, with an optional
per-user supervisor at sign-in, and runs on GitHub-hosted `windows-latest`.

On Windows, `%LOCALAPPDATA%\Cataly` contains `bin\cataly.exe`, `versions\<v>` and the atomic
`current` version record. The stable executable selects the verified version. Activation
reconciles an owner-only `cataly.ts` copy in OMP's extension folder. Configuration, secrets,
state and runtime live separately under `%LOCALAPPDATA%\CatalyData`, so uninstall can retain
them. The owner-only local named pipe uses the same line protocol as the Unix socket; the
native helper checks the pipe's live ACL before it forwards the extension's launch token.
Windows job objects own hosted process trees. Windows workers support isolated empty workspaces
as well as checkouts.

### 11.2 Where files live (same rule on Linux and macOS)

| What | Path |
| --- | --- |
| Program folder | `$XDG_DATA_HOME/cataly` or `~/.local/share/cataly`: `versions/<v>/{cataly, cataly.ts}` (read-only), `current` link, version records, lock, staging |
| Command | `~/.local/bin/cataly` → `current/cataly` |
| Native hub executable | `<program folder>/runtime/cataly`, a verified copy at a stable path |
| Extension link | `<OMP agent dir>/extensions/cataly.ts` → `current/cataly.ts` (agent dir as OMP resolves it: `PI_CODING_AGENT_DIR` when set, else `agent` in `~/<PI_CONFIG_DIR>` when that is set, else `~/.omp/agent`) |
| Config and secrets | `$XDG_CONFIG_HOME/cataly` or `~/.config/cataly` |
| State | `$XDG_STATE_HOME/cataly` or `~/.local/state/cataly` |
| Service (optional, explicit command) | systemd user unit / `~/Library/LaunchAgents/` agent |

Installing never starts the hub, writes config, enables a service or touches OMP other than the one extension
link (IR requirement 20). One atomic rename of `current` switches the command link and extension;
the managed hub's verified executable is installed at its stable path by a separate atomic rename.
Running processes keep their executable and the extension they loaded; the hello catches skew.
On macOS, `cataly hub` invoked through the command link also re-executes this copy before starting
the hub. The launchd agent runs the same binary as a child of Bun, so headless OMP uses Bun's
privacy identity. Neither path changes the command or extension links that older updaters expect.

**npm and Bun installs.** Either package manager installs the same launcher (`bin/cataly.js`).
The `cataly` command requires Node.js 18 or newer on `PATH` and runs the binary of the
platform package `cataly-<target>` (an optional dependency with `os`/`cpu` set,
so only the matching one installs; no install scripts). That package holds `cataly` and `cataly.ts` side by
side. A binary whose real path is `…/node_modules/cataly-<target>/cataly` is a package install: the hub links
OMP's extension to the package's `cataly.ts` when it starts, the user service runs the package's binary
(at the path a global upgrade through the same package manager keeps), and `cataly update` hands the
install step to the manager found from the path: npm under `<prefix>/lib/node_modules` (`npm install
--global --prefix <prefix> cataly@<v>`), Bun under `<BUN_INSTALL>/install/global/node_modules` (`bun add
--global cataly@<v>` with that `BUN_INSTALL`). The stop, restart and 30 s wait are the switch's; a new
version that does not come up is replaced by the earlier one the same way. The program folder holds only
the lock, the silenced version and the service marker; there is no rollback and no record. Package installs
rest on the registry's own integrity check, not on the release signature (11.4).

### 11.3 Update check and rollback

- Managed Superkit is opt-in. Without an explicit owner choice the gateway neither fetches nor
  loads it. While enabled, the gateway checks stable releases on startup and every ten minutes
  without holding up stock session startup. It
  verifies the official ZIP digest and licence, enforces a 64 MiB extraction limit, and checks ancestry
  from the installed pin after the compiled seed. GitHub immutable releases lock the tag and asset.
  A mutable release must name the exact tag commit; Cataly compares tracked files to its Git tree, checks
  generated Python against its pinned upstream source, and rechecks the release and tag before loading
  and again before activation, even when reusing an earlier staged copy.
  Generated frontend references and data (including model-readable instructions) rely on publisher
  trust and the official ZIP digest, not an independently reproduced build. Cataly admits the staged
  package only if an isolated stock OMP loads it without extension errors.
  Installation makes no model request. The owner-only `/superkit on|off` and the lead's owner-bound
  `superkit.set` share a durable launch policy. The gateway leaves running OMP processes and old package
  directories untouched; the next process start observes the new policy and active revision.
- The hub checks GitHub's newest stable Cataly release once per 24 h (first check 10 min after start, 15 s,
  1 MiB) and posts one owner notice per new version, never for a version the owner rolled back from. The
  release repository also holds prereleases and releases of other software: the check reads the list of the
  30 newest releases and takes the highest `v<major>.<minor>.<patch>` that is neither draft nor prerelease and
  carries `SHA256SUMS` and `cataly-<v>.ts`; one that lacks this host's binary or the signature is refused by
  name. `install.sh` makes the same choice. It never downloads or installs by itself (IR-21, IR-22). When
  the owner asks Cataly to update, Cataly's `update.install` names his message (plan §7: a real owner
  hand-off) and starts `cataly update` once its reply is posted and Cataly is idle, as a process of its
  own (a transient user unit under Cataly's systemd service); a second update while one is under way is
  refused, and an update that ends without stopping the hub is reported to the owner.
  A switch-back or attention outcome after the hub stopped is read from the existing `update.log`
  by the next hub's release-notice task, through the same destinations and durable notice memory.
  Its normal tick also reads an ending appended after startup; a newer request's log is not followed.
- `cataly update [--restart]`, `cataly rollback [--expect V] [--restart]`, `cataly status --install`,
  `cataly check`, `cataly uninstall`. One exclusive lock; distinct exit statuses for done, held, switched back,
  needs attention (IR requirement 34).
- An update or rollback is held while the hub answers on its socket, unless `--restart`: ask the hub to shut down
  in order (it refuses while a session is working or has a pending dialog, and the update stays held after 60 s;
  it never kills busy sessions), switch, start the new hub the way the old one ran, wait 30 s for a status
  answer with the new version, else switch back.
- **Workers follow the hub.** Once the new hub answered with its version, it updates every configured
  remote worker to its own exact release, one at a time in the background, and `cataly update` ends with
  each worker's result (or says they are still running, after a bounded wait). Each worker runs its own
  `cataly update --tag v<hub version> --no-restart`, which verifies the release itself (11.4); the new
  binary applies only when the worker has no live work session, so no turn is cut. A worker that speaks another
  protocol, or an npm or Bun install, is named for a manual update; a worker is never updated past the
  hub. This is part of the owner's `cataly update`, not something that installs by itself
  (docs/design/workers.md 2.8).
- Successful updates remove obsolete version folders and keep exactly one previous version for
  rollback; its two files are re-hashed against its record before switching.
- Store compatibility across versions follows 7.2 (migrations, minimum reader version, backup).
- **Store gate before a switch.** `cataly version --json` reports `store_reader`, the newest schema the binary
  reads. Reports without it use an exact released-version table: 0.2.0–0.2.5 read schema 9 and 0.2.6
  reads schema 10; unlisted versions are unknown. Before anything is stopped or switched, `cataly rollback`, an
  update or install that switches versions, and `install.sh` over an existing install (through the installed
  binary's `cataly install --preflight <candidate>`) read the store's `meta.min_reader` read-only. A candidate
  that reads below it, or whose reader capability is unknown, is
  refused with exit status 6: the store was upgraded for conversation safety, so stay on the current version
  or restore the copy the hub made before that migration (`<state>/backup/cataly-v<N>.db`, named when one the
  candidate reads exists; conversation since then is not in it). Updates themselves keep no store copy; the
  only copies are those the hub writes before migrating. An npm or Bun update never goes back a version.
  Automatic switch-back also checks the current store floor against the old binary's schema support;
  if the new hub already migrated beyond that support, the new version remains selected and needs
  owner attention instead of switching to a hub that cannot open the store.
- **Limits of the gate.** An `install.sh` or a binary already published (0.2.6 and earlier) cannot be taught
  this check. When a downgrade goes through one of them, the older hub refuses to open the store and does not
  start: it fails closed, and the store and the conversation in it are kept, not lost. Recovery is to install
  the current version again, which opens the store as it was.

### 11.4 Release verification

- Releases come only from the tag workflow: tag equals `v` + Cargo version, tagged commit is on `main`, the full CI
  is green on the tag commit, each target builds twice on its native runner and the two binaries must be identical
  (reproducible build: pinned toolchain, `--locked`, remapped paths, `SOURCE_DATE_EPOCH`, one codegen unit).
  The tag gate requires and links an existing successful `ci` run on that exact commit from a push to `main`
  or a dispatch with `os=all`: targets, cargo deny, both feature builds, release build, both OMP contract
  jobs and signed release smoke on all five targets. With no matching green run, it fails before starting
  the native builds and never invokes CI itself. Each build job uploads its binary and
  notices as the artifact `binary-<target>` and reports the final binary's SHA-256 as the check-run annotation
  `sha256 cataly-<version>-<target>`. The macOS jobs sign with Developer ID Application, Hardened
  Runtime and a secure timestamp after the reproducibility comparison. Their designated requirement
  binds the identifier `dev.cataly.hub` to the Apple team, not to a per-build hash. They submit the
  signed executable inside a ZIP to Apple and require an `Accepted` result before hashing or uploading.
  The release still ships the original executable asset name and exact signed bytes so older
  updaters can read it. Apple does not support stapling tickets to standalone executables; Gatekeeper
  can look up the ticket online. See [CONTRIBUTING.md](CONTRIBUTING.md#releasing) for the required
  credentials. There is no ad-hoc fallback.
- The release key stays on the owner's machine (`~/.config/cataly-release`); the public key is compiled into
  the binary and pinned in the bootstrap installers. `scripts/publish.sh <version> [--prerelease] [--dry-run]
  [--notes <file>]`, run in a clean checkout of the tag, requires the tag's release run to have succeeded on
  that commit, downloads the five artifacts and checks the binaries and Windows setup wizard against their reported digests, signs them with
  `scripts/release.sh`, installs the folder with `install.sh` into an empty home and upgrades the newest
  earlier stable release to it (each under `env -i` with temporary `HOME` and `XDG_*`), creates or continues the
  draft, uploads only missing assets (never replacing one, never adding to a published release), reads every
  asset back and checks the hashes, the count and the signature, publishes, then publishes the npm packages
  (platforms first, then `cataly`; dist-tag `latest`, `next` for a prerelease) and waits until the registry
  reports them. Every step can run again; `--dry-run` prints each change to GitHub or npm instead.
- `install.sh` (POSIX sh, curl, sha256sum or shasum) checks hashes, then runs the downloaded binary's
  `cataly install --from <dir>`, which re-checks hashes, verifies the signature with the compiled-in key, checks
  the executable format and the candidate's `version --json`, and only then switches.
- The Windows `windows-x64-setup.exe` wizard runs the bundled `install.ps1` without asking the
  user to open a shell. That bootstrap pins the release key, verifies the manifest and payload,
  and calls the same native installer as the command line. Installation registers only its bin
  directory on the user PATH and preserves pre-existing entries. The setup executable's digest is
  included in the signed release manifest; this is distinct from Windows Authenticode.
- From then on every update is verified by the running, already-trusted binary, so only the very first download
  rests on HTTPS alone.
- `scripts/release.sh <version> --setup <windows-setup-exe> --add <target>=<binary>` (all five targets) only signs: clean tree, Cargo
  version, the key pair in `~/.config/cataly-release` matching `install.sh`. Each binary must show its target's
  executable format (`file`) and hold the build stamp of this version, commit and key; the linux-x64 binary also
  reports them in `version --json` and writes the extension. The notices beside each binary must be those of its
  target's triple. It packs the npm packages with `scripts/npm-pack.sh`, writes `SHA256SUMS`, signs it and
  verifies the signature.

## 12. Owner decisions, resolved conflicts and open assumptions

### 12.1 Decided by the owner

From `docs/decisions.md`. These rows record the original design decisions; see the earlier sections for current public names.

| Decision | Topic | What this design does | Replaces row |
| --- | --- | --- | --- |
| 1 | Licence | Written from `spec/`; reused code only under 10.7 (`docs/provenance.md`); every name in section 1 is designed here | — |
| 2 | Name | The product, binary, bridge, socket and paths are all `cataly` | — |
| 3 | Relays, voice, tern | Discord, Telegram, Slack (5.1), voice (5.2) and the tern runtime (4.3) are all built | — |
| 4 | Windows | Native Windows 11 x64 builds, CI and shared relay intake since 0.2.15 | A5 |
| 5 | Lane goals | Lanes use OMP goals over rpc `goal` (verified present in 19.1.1, against HOST req. 65) | C2 |
| 6 | Helper session | The lead is the only standing session | C5, part of A26 |
| 7 | Model fallback | On: overlay pins `retry.modelFallback: true` and `cooldown-expiry` revert; chains from the owner's config; resets, credits and overage refused in code, except one reset per account the owner requests in a message through the lead's `omp.reset` (plan §7); model job reports instead of repairing (4.2, 6.1, 9.2) | A1 |
| 8 | Stuck OMP exit | End input, 15 s, SIGTERM, 5 s, SIGKILL, own children only (4.2) | A4 |
| 9 | Hub restart | Running lanes resume their exact session only after writer-exit and free-lease checks. Explicit reopen continues its persisted episode, run, note and step. Owner-paused or held lanes without that intent stay down; no kickoff or reopen note is replayed (OPC-34). | A7 |
| 10 | Slack senders | Allowlist, default the owner only | part of A20 |
| 11 | Voice transport | WebSocket and WebRTC behind one `RealtimeLink` (5.2); a gated live test against the real API before release, at a cost the owner approves; CI uses a fake | A21 |
| 12 | Updates | Notice only; `cataly update` installs, run by the owner or started by the lead's `update.install` on the owner's own message, and then updates the enrolled workers to the hub's release; nothing installs by itself (11.3) | part of A28 |
| 13 | Weight | Two crates, one implementation per concern, dependency list cut (10.1, 10.2) | — |

### 12.2 Resolved conflicts and open assumptions

"If the owner says otherwise" names what changes. Rows marked **C** resolve a conflict between specs or between
a spec and the installed OMP; rows marked **A** record an answer the design assumed to a spec question. Row
numbers are kept from the first draft so references stay stable; decided rows moved to 12.1.

| # | Question | Default chosen | What changes if the owner says otherwise |
| --- | --- | --- | --- |
| C1 | Control of headless sessions: rpc or bridge (EXT Q1 vs LANE, HOST) | rpc for headless; bridge controls only tern (3.5) | Bridge-based control would add a command channel in `cataly.ts` and a second liveness rule; the `Runtime` trait would stay. |
| C3 | Lead events through the bridge's `sendMessage` (WS req. 5) vs rpc | Inbox in the hub; urgent = rpc wake, quiet waits for the next wake as part of one batch | None at the owner level; only a change of mechanism. |
| C4 | Typing indicator: DROP in DISC-OUT-26, OPC-07, MSG-10; MERGE in OJ-30 | Keep Discord typing driven by turn state (OJ requirement 57); no helper for other relays. Changed in 0.2.11: it also stops on a session fault or stop and after 30 minutes of one turn. | Typing and message reactions show different stages of the same request. |
| C6 | Quiet-lane nudges, stall alerts and Cataly ceilings | Removed; claim settlement, dialogs and held messages still run through one lane watch | — |
| C7 | Report relay to threads: at once (EVR-19) vs after 20 quiet minutes (WS-11) | Stuck, waiting-on-owner, stopped and finished post at once; progress posts by the quiet rule, at most one per 20 minutes | Policy lists in config. |
| C8 | Owed replies: OPC-14/15 (60 s reminder, any reply closes) vs DISC-OUT-09 (linked reply + read mark, stop gate) | DISC-OUT req. 33 settle rule; the stop gate's reminders have a cap of 3 and the 30-minute window. | Changed in 0.2.11: the 60 s wake is gone. |
| C9 | Seen mark timing: after hand-off (DISC-IN req. 44) vs on admission (DISC-OUT req. 30, OPC-13, MSG-04) | On durable admission, all routes, in parallel with hand-off. | Failure to react never causes redelivery. |
| C10 | Spend-guard setting `codexResets.autoRedeem` (OJ-33) | Does not exist in 19.1.1; the overlay sets `codexResets.autoRedeem5h/Weekly` and `claudeResets.autoRedeem5h/Weekly/Fable` to `no` | Nothing; correction of a name. |
| C11 | Auto-pick of a recommended form answer after 3 min (DISC-OUT-17) vs "never forward timed-out flags" (HOST req. 47) and "silence never authorises" (OPC-10) | Kept for OMP forms with exactly one recommended option: the hub submits that value explicitly (no timed-out flag), says so in the question; never for approvals or confirms | Turning it off makes unattended forms wait until answered. |
| C12 | Hand-off proof: user entry with room and message IDs (DISC-IN req. 48) vs `custom_message` with delivery ID (PATCH-01) | Headless: envelope line in the `user` entry; tern: `details` of a `custom_message` | None. |
| C13 | In-doubt handling differs across DISC-IN req. 50, COORD-20, EVR req. 62, PATCH-01 req. 11 | By kind, as in 9.3 | Owner confirmation for every owner-message resend (DISC-IN Q3) would fence the room instead. |
| C14 | Session capacity | One `[sessions] cap` (default 8, including the lead); workers keep their own caps | Host memory and disk are measured for alerts, not for startup. |
| C15 | Owner notes (COORD-34 to 37) vs owner profile (OPC-79) | One profile file with COORD format, checker, snapshots and OPC-79's evidence rule | Two files if the owner wants them separate. |
| C16 | Request log: lead adds (EVR req. 44) vs hub opens on admission (OPC-80) | Hub opens an entry per admitted request; lead keeps next step and closes | None. |
| C17 | Thread status: lead-set check-mark prefix (DISC-OUT-12) vs hub-set status words from work session state, no emoji (OPC-25, OPC-03) | Changed in 0.2.11: the hub derives one status from the stored work session state (in progress, needs you, done; done refused while another work session on the thread is open); it is the post's tag in the work-session forum (the watched forum with a status tag) and the ops panel's work-session line, never a title word; nothing is archived, and a word an earlier version put in a title comes off at the next change | Tag names are matched in either language. |
| C18 | Lane board vs ops panel | Lane-only board removed in 0.2.9; the panel retains the shared create/edit and uncertain-create recovery rule | None. |
| C19 | Extension loading: `-e <path>` (HOST req. 19) vs global link (IR-23, EXT-01) | Global link only; a missing link fails health and start | Passing `-e` with `--no-extensions` would disable the owner's other extensions. |
| C20 | TELE-15 merges into a "recall spec" that does not exist | Telegram turns feed the earlier-conversation store of DISC-IN-18 | None. |
| C21 | Voice spends money; the spend rules of decision 7 | Those rules cover OMP resets, credits and overage; voice is a separate owner-capped budget (VOICE-19) | — |
| C22 | Hub-driven return to the requested model (OJ-11, OJ req. 30-31) vs OMP's own `cooldown-expiry` revert | OMP's revert for a limit's fallback; the hub's `set_model` before the next turn only for a fallback OMP never reverts (a refusal) | OMP pins a refusal's fallback for good, so without the hub a refused message would keep the session off its model. |
| A2 | Personal-account Discord features (OJ Q2) | Dropped | — (DROP verdicts) |
| A3 | Quota hold scope and level (OJ Q3) | Dropped in 0.2.4 (owner decision): usage alerts only | — |
| A6 | Lead resume after an unclean stop (HOST Q4) | Resume when the lease shows the transcript free and it exists; else fresh, saying why | Always fresh after a crash. |
| A8 | Tern lifecycle (LANE Q2) | Full lifecycle except remote dialog answers | Restricting tern to open/observe/close shrinks the tern runtime. |
| A9 | Per-lane shell rules (LANE Q3) | Kept, fail closed | Relying on OMP approvals alone removes the shell veto round trip. |
| A10 | Queued launches (LANE Q4), auto close after 5 min (LANE Q7) | Kept; 5-minute window kept | Config. |
| A11 | systemd scopes per lane (LANE Q5) | Not in the first release | Linux-only addition in the `sys` module. |
| A12 | Worktrees without a list (LANE Q6) | No migration exists (IR-43), so unrecorded worktrees are always kept | — |
| A13 | Hosted tools and approval mode (HOST-05) | Owner decision 19 (`docs/decisions.md`): approvals follow the owner's OMP settings, with no forced `--approval-mode` or `bash.patterns`. One hosted-tool policy table renders `eval` from `[cataly] eval` and `[work] eval`: `on` (default) turns both kernels on and leaves eval's approval to the owner's OMP settings, `ask` also sets `tools.approval.eval: prompt`, so every cell waits for the owner (a lane's on an owner-only card in its thread; the lead may deny but never approve it), and `deny` hides and denies it (both kernels disabled), removing unavailable helper guidance; look-only lanes always deny, and `archive.enabled: false` holds each way. Each launch reads the stock variables bound to those pins (`PI_PY`, `PI_JS`) from the overlay file it names and sets them last in every launch environment, headless, Tern and worker, because they outrank `--config` and `.env` files refill an unset one. Debug and LSP remain offered when owner-enabled, without overriding approvals. Owner-installed MCP and extensions are trusted and their live non-stock tools reported at startup. Cataly's tools remain `loadMode: essential`, `policy: allow`; shell misuse points to direct calls. The shell veto is an accidental-command guard, not a sandbox; `NO_REDEEM` stops only OMP's automatic redemption. Hard no-spend needs credential isolation, which is not built (9.2). Dialogs go to the lead (LANE-31) and, when enabled, owner-only approval cards. Print reviewers keep `always-ask`. Latest-stock-OMP contracts gate PRs and releases alongside the minimum. | Forcing approvals duplicates the owner's OMP configuration; hostile-code containment requires a separate credential and OS boundary, not more tool bans. |
| A14 | OMP's automatic rotation between the owner's own logged-in accounts | Not controlled by Cataly (no documented switch); allowed like a configured fallback | If the owner counts it as "switching account", keep one login per provider. |
| A15 | Discord: all-channels mode, lookup, auto resend, busy lead, rejected intents (DISC-IN Q1-5) | Dropped; lookup opt-in and off; auto resend when the file is final; a busy lead is steered (its next tool boundary), the turn's final answer covering every request in it; intake stays down | Each is a small switch except REST polling, which stays out. |
| A16 | Hub posts final answers (DISC-OUT Q1) | Yes, lead and lanes | Model-driven replies need the stop-gate machinery as the main path. |
| A17 | Form timing (DISC-OUT Q2) | 3 minutes for a single recommended choice; no timeout otherwise | Config. |
| A18 | Remote approvals by button (DISC-OUT Q3) | Built, off by default, fail closed | Removing it deletes one card type. |
| A19 | Owner language, table rendering (DISC-OUT Q4, Q5) | One configured language; tables always rendered | Config. |
| A20 | Slack account role, Telegram send scope (TSV Q1, Q4) | The Slack app's bot user only; Telegram sends limited to the owner's DM and configured group/topic | Config. |
| A22 | Voice-note transcription (TSV Q5) | Not offered: the on-request command is removed | A transcription command per voice note. |
| A23 | Time and cost limits | Set in OMP, not per lane in Cataly | OMP's cost limit is not a provider billing firewall (9.2). |
| A24 | Auto report posting, PR events to threads, limit alerts, broken-off cron (WS Q2, Q4-6) | As C7; PR events to the lead only; quota job alerts on bands; broken-off jobs stay held until acknowledged | Config. |
| A25 | Personal watch scripts (WS Q3) | Covered by the job kinds of 6.1 plus `probe` and `stream` | A new kind if a script needs carried state. |
| A26 | Coordination questions (COORD Q2-5) | No usage counts or telemetry at all (owner, 2026-11-26); event commands kept (removed in 0.2.9, owner 2026-11-28); planner defaults kept; profile kept | Each of the rest is one feature. |
| A27 | Evidence questions (EVR Q1-5) | Published files kept; progress reports do not wake; PR policy check kept; caps as specified; request log kept | Each is one feature flag or one constant. |
| A28 | Release questions (IR Q1, Q3-5, Q7, Q8) | Signed checksum list; `--restart` never stops busy sessions; static musl; XDG paths on macOS; no OMP skill file (guidance comes from the hub); no notarisation | Unsigned releases drop 11.4's signature step; notarisation adds a macOS signing job. |
| A29 | Operating contract (OPC Q1-5) | Short neutral voice; the hub only wakes the lead after 60 s, never posts a holding line itself; lead may settle routine reversible choices; onboarding reads titles and metadata unless allowed more; profile distillation kept, simplified | Each changes guidance text or one rule. |
| A30 | OMP patch questions (PATCH Q1-3) | Detect and report misdelivery in tern; file the four upstream reports; minimum 19.1.1, newer majors allowed with an "untested" warning | Refusing untested majors adds an upper bound to the probe. |
| A31 | EXT Q2, Q4, Q5 | Form mirroring kept for tern; restricted second lead dropped; lane model pinned for its life, OMP-announced fallbacks excepted (6.1) | Config. |
| A32 | Who may call the hub's owner verbs from a shell | CLI = owner unless the peer descends from a hub-spawned session, whose role refuses owner verbs; the shell veto does not judge `cataly` commands (8, 9.1) | A stricter scheme would need a second OS user for sessions. |
| A33 | Provider standby for voice (rest of VOICE-12) | Not built; idle close plus wake on speech | A standby link adds one idle connection per call window. |

# Changelog

## Unreleased

### Fixes

- A long command no longer ends in "No command ran: Cataly did not answer within 2 s" while the
  hub is healthy. The extension dropped the rest of a line that the hub's socket took only in
  part, so the hub never saw a whole request: on macOS, where a Unix socket takes 8,192 bytes at
  once, every `bash` or `task` call above about 8 KB was blocked, most often in subagents. The
  extension now sends the rest in order before the next line.
- A turn that called no tool for over 45 s no longer loses its connection: the hub answers
  `bridge.ping`. A command or a model check that finds the connection down waits up to 5 s for it
  to come back, and a block names the lost connection instead of a hub timeout.

## 0.2.17 (2026-12-13)

### Changes

- `timer.cancel` requires either a confirmed follow-up in the original room since the timer
  was set or an explicit reason to cancel a timer linked to an owner message.
- The ops panel tells apart several accounts of one provider, such as two Claude subscriptions.
  Each account gets its own usage line, and the usage details, the amber reason and the quota
  alerts name it beside the provider: `anthropic (private2)`. The name is the account's
  `[ops.accounts]` entry (matched by email without regard to case, then by the exact OMP account
  ID), else `#` and its place in OMP's list. A configured name follows its account when
  OMP lists the accounts in another order. A provider with one account shows as before. Quota
  events gain `account_name` and `provider_account` fields; the default wording names the
  provider as `provider_account`. `quota.login_expired` uses the dropped login's configured name
  beside several reported accounts or beside one it is not of, and shows only the provider
  otherwise. Cataly does not publish the email or account ID reported by OMP.
  0.2.16 and earlier refuse a config with `[ops.accounts]` (an unknown setting) and a template
  that names either field.

### Added

- Windows can run local OMP sessions in Tern and open isolated empty SSH worker workspaces
  without a repository. Existing sessions keep their runtime.
- Windows Setup offers native model and optional voice provider lists, masked key input and
  daily call limits. Codex subscription voice uses the local Codex CLI on Windows, Linux and
  macOS without an API key. The sign-in service monitors the hub for crashes. Host and worker
  status show Windows CPU use. Global npm and Bun installations support package updates.
- Hosted sessions follow the existing OMP memory settings by default. Set `[sessions] memory_backend`
  to select Mnemopi or turn memory off. Idle SSH workers can transfer verified project facts
  to a separate chat memory bank when both sides opt in and their Git origins match an explicit
  `memory_repos` entry. A lost save reply never causes a second write.
- Cataly watches promised follow-ups by time, delay, repeat interval or work completion. A
  missed follow-up wakes Cataly with `promise.due`. Replies stay in the room where the promise
  was made, even if the room stops accepting posts. Rules run locally in Korean and English
  by default. Optional `[cataly] promise_jev` shares masked candidate sentences with TypeSafe.
- A decisions board, `[decisions] destination`: a Discord room where Cataly keeps one message per
  decision the owner still has to make (title, short summary, a link to the message it was asked
  about, how long it has waited) and deletes it once he has decided. Cataly's tool gains
  `decisions`, `decision.open` (an existing Discord message and a watched reply route; the same
  key updates the message) and `decision.close` (cites the original owner message that settles
  it). Open decisions are kept across restarts. The hub never closes one itself: when the owner
  writes where a decision was asked, its message is marked and Cataly gets one quiet
  `decision.replied` event. The ops panel shows the open count while the board is on. Discord
  only; off by default. 0.2.16 and earlier refuse a config with `[decisions]`: remove it before
  rolling back.

### Fixes

- New headless work sessions save the first request without waiting for a model reply.
  Previously, a missing first reply could leave no session file to reopen.
- Windows Setup isolates Windows PowerShell 5.1 from inherited PowerShell 7 modules.
- A hub restarted by a Windows update no longer inherits the updater's output pipes.
- Windows Setup offers a numbered list of OMP chat models when no default is set, finds
  the official per-user OMP installation even before PATH refreshes, and distinguishes the
  status panel from chat. Reopen Setup and choose Connect Discord to configure an existing
  panel-only install. A running hub picks up the new model and answers waiting messages.
- Resume a chat in its recorded folder even when the configured new-session folder is missing.
- As a release-specific exception, 0.2.17 is not Developer ID signed or Apple notarized.
  macOS may ask for renewed approval or privacy permissions.
- Accept `수퍼킷` and `수퍼키트` in standalone Superkit requests. The owner's words must
  still ask for the exact setting, and Slack messages addressed to someone else cannot authorize
  a change.

## 0.2.16 (2026-12-11)

### Changes

- The macOS login service requires Bun and starts Cataly through it. macOS checks Bun's
  Accessibility and Screen Recording permissions for headless OMP rather than Cataly's.
  Run `cataly service refresh` to switch an existing service to Bun (#716).

### Fixes

- Windows Setup now installs Cataly, connects Discord, starts the hub in the background, and opens
  the verified panel without a terminal. Reopen Setup to connect Discord on an existing install;
  start at Windows sign-in remains optional (#710).
- Discord invites include the permissions needed for panel artwork and embedded alerts. If
  posting is refused, Cataly tells the owner which channel permissions to check.
- Lead wake-time statistics include messages sent by the background delivery loop.
- The macOS hub runs from a stable path even when started with `cataly hub`. One previous
  version is retained for rollback; obsolete version folders are removed. As a one-time
  exception, 0.2.16 is not Developer ID signed or Apple notarized. macOS may show a security
  warning or ask for Accessibility and Screen Recording permissions again.

## 0.2.15 (2026-12-11)

### Added

- Native Windows 11 x64 builds, using stock headless OMP without WSL. Use the graphical setup
  executable, signed PowerShell bootstrap or npm. Native setup adds the command to the user PATH.
  An opt-in user sign-in entry starts the hub. Tern sessions and
  isolated empty worker workspaces remain Unix-only.
- GitHub-hosted Windows CI verifies the native binary, signed installs and stock OMP. The release
  includes a Windows x64 executable and its dependency notices.

### Changes

- A second work session opened from an owner message that already has a work session's thread
  gets a thread of its own in that channel, whose first post links the message, instead of being
  refused (Discord gives a message one thread). The thread creation is journaled per work
  session, so a restart never makes it twice; a creation from the message still in doubt is still
  refused. Cataly's guidance now says: independent work gets its own thread, sequential or related
  work shares the first session's thread.

### Fixes

- A work session whose goal is waiting for an answer no longer gives up on resuming just
  because another session change briefly keeps it from reading the goal. The goal is checked
  again before retrying, so an already active or budget-blocked goal is not resumed.
- Discord voice waits one second between failed connection attempts. A ready call still gets an
  immediate reconnect, and leaving the voice channel cancels any waiting retry (#697).
- A health file listed twice, in one health job or across two, is one check: it takes one strike per
  tick, so the default two strikes need two bad ticks before `health.problem`, and its shortest
  `max_age` applies.
- An update the owner asks Cataly for now gets the hub's `CATALY_RELEASE_KEY`, as `cataly update`
  in a shell does. A build without a compiled-in release key no longer stops such an update before
  it can check the release's signature. Only the update gets the key; other child processes do
  not, and a published release still uses its compiled-in key.
- A chat-requested hub restart checks existing work and replies to the original message even
  without an explicit follow-up. A service restart that recovers work sessions also reports
  the recovery counts and wakes the lead, without restarting paused work. An update that changes
  the running version wakes the lead even when work was idle, without adding a second update notice.
- Discord voice calls start again. Discord now sends the voice endpoint with a path after the port
  (`host:443/<channel id>`); Cataly dropped it and the voice server answered the handshake with
  404, so the call never started (#692).
- A form question shows the label wrapped around a textarea, just as it does for an input or a
  choice list. Prefilled text remains the field's value.
- Discord intake stops and reports an out-of-order history page instead of retrying the same
  protocol fault indefinitely.

## 0.2.14 (2026-12-11)

### Added

- `cataly work subagents <key>` shows the owner which subagents OMP is running in a live headless
  work session.
- Headless work sessions forward OMP's cost warning through the existing work-alert route without
  stopping work.
- The Ops panel and its work-session list show the TODO counts and context use reported by OMP.

### Internal

- The headless session's OMP event filter no longer lists completion, approval and command output
  frames that OMP always sends outside the filter. Cataly still handles all of them.

## 0.2.13 (2026-12-10)

### Upgrade notes

- OMP 19.4.8 is still the newest tested release; 19.1.1 is still the minimum. The contract
  suite also passes on OMP 19.4.10.
- The 0.2.10 command spellings, kept with a warning in 0.2.11 and 0.2.12, are gone. `cataly lead …`,
  `cataly lane …`, `slot`, `limits`, `stats`, `pr follow|unfollow`, `job enable|disable|list`,
  `voice restart|status`, `worker list`, `lane list|board|status`, `discord|telegram|slack status`,
  `status lead|lanes`, `setup --lead-model|--lead-cwd` and `worker add --lanes` are refused like
  any unknown command. Use `cataly chat …`, `cataly work …`, `cataly status <area>`,
  `cataly setup --model|--cwd`, `cataly worker add --work` and `omp usage`. Following a pull
  request, holding or resuming a job and lifting a voice hold are done by asking Cataly; the
  command line no longer does them. The voice tools no longer take `pass_to_lead` or the `lanes`
  status part. Settings, tool inputs and the control protocol are unchanged: a config file, a
  worker and a session of 0.2.11 or 0.2.12 work as they are.
- A hold reason written by 0.2.11 or 0.2.12 can still name `cataly lead start` or
  `cataly lead status`; the commands are `cataly chat start` and `cataly chat status`. What is
  written from now on names those.
- A release supports an update straight from the two releases before it, and a rollback to them
  (`CONTRIBUTING.md`). For this one those are 0.2.11 and 0.2.12; 0.2.10 is no longer among them.
- The cleanup of an ops panel posted as an embed before 0.2.9 is gone, and with it one store read
  on every panel pass.
- `cataly rollback` no longer rewrites the config into 0.2.10's setting names (`[lead]`, `[lanes]`,
  `lane_threads`) or leaves a `config.toml.before-rollback-*` copy. The supported targets, 0.2.11
  and 0.2.12, read the current names. A config the target rejects is refused as before, and
  rollback never edits the file.

### Changes

- Phone calls. Cataly can phone you through your own Twilio account, or 한국AI통신 (a Korean 070 number, `provider = "koreaaitel"`), and OpenAI's GPT-Live when a
  question that stops work goes unanswered, and talk it through. It asks in the channel first and
  calls after `escalate_after` (30 minutes by default); a reply in that room cancels the call. You
  set call hours in three tiers (call, avoid, never) and can edit when it calls with `call_for` and
  `skip_for`. Say "set up phone calls" to Cataly: it asks for the hours and conditions, saves the
  keys into owner-only files, and offers a test call. It can also set up the accounts in your
  browser, asking before every step that costs money. It is off by default (`[phone]`,
  `enabled = false`); see `docs/phone.md`. With 한국AI통신 and `inbound = true` it also answers
  when caller ID matches your configured phone, but only to take an unverified message for review
  in trusted chat. Otherwise nothing runs between calls: with Twilio each call starts a
  local listener and a `cloudflared` quick tunnel and stops both at the end; with 한국AI통신 every
  connection goes out from your machine, with no tunnel and no `cloudflared`. On your request it can also call someone else for an errand (`phone.call` with a number): it
  needs a single-use `APPROVE PHONE` message in trusted chat naming the exact number and purpose.
  Cataly says it is your AI assistant, keeps to the
  callee's quiet hours (`others_quiet_hours`), a short limit (`others_max_call`) and a daily cap
  (`others_daily_calls`), and keeps only the last four digits of the number. Records are kept in the state
  folder for `keep_days` (30), audio is not recorded, and Cataly never hangs up first. New
  operations: `phone.status`, `phone.setup`, `phone.call` and `phone.cancel`.
  Phone calls make the binary about 2.4 % larger with voice and 3.5 % without; CI's size limits
  follow (about 2 % above the new figures).
  Incoming calls don't disclose status or history or connect to Cataly in chat live. The caller's
  message goes to Cataly after the call as unverified data (`[event phone.intake]`). A call record
  for an outbound call names which side ended it, as 한국AI통신 reports it.

- A new Cataly chat session without `[cataly] cwd` works in its own folder, `~/cataly-lead`
  (made owner-only the first time), instead of your home folder, so its files, and what keys on
  the working folder (project rules, memory tools), no longer mix with everything else started
  from your home folder. A conversation Cataly already has still resumes in the folder it
  recorded, the home folder included, and `~/cataly-lead` is not made for it; only a new
  conversation (the first one, or `cataly chat start --fresh`) starts there. A set `cwd` wins as
  before; set it to your home folder to keep new conversations there. Cataly's stream jobs
  follow: without `cwd` they run in the folder of the conversation Cataly resumes (your home
  folder for one started there, as before), else in `~/cataly-lead`.
- If a work session's turn has already ended, the reply to a steering request tells the caller
  to send the message without steering. The caller can reuse the same request ID.
- A work session whose goal is still active but that has stopped taking turns is no longer missed.
  After 15 minutes settled idle, with no dialog open and no message waiting undelivered, the owner
  gets one alert in its thread, else the room it started from, else the home room; a new turn
  starts a new idle stretch. A work session without a thread no longer drops the last words of a
  turn that made no report: Cataly hears them with its next wake, marked as not posted.
- Cataly answers questions about itself from the reference of the version that runs: its
  guidance tells it to read `docs/config.md` at the running version's tag instead of answering
  from memory. A work session's proof names what it did not check, in its `evidence`, so you see
  that on the proof card. Both are guidance only; no setting, tool input or stored field changes.
- A work session checks a tool call that a restart cut short before repeating it. When the session
  comes back, OMP gives such a call a result saying its outcome is unknown (or "No result
  provided" when OMP could not record its exit), though the call may have run (a push, a message
  sent); the work session's guidance now says to check what it did first, as it already did for a
  push, merge or deploy whose outcome is unclear. Guidance only.
- A quota job warns when a limit is on its way to run out before it resets. The level alerts
  say how much is used; they do not say that a weekly limit at 60 % with four days to go will not
  last. Once in a limit's window, when the average rate of the window so far uses the limit up
  before its reset, the job sends `quota.pace` with the share used, the time to the reset and the
  time until it runs out, and the ops channel posts it under `alerts.quota`. It comes only while
  the limit is below every alert level (their alerts tell the rest), waits until a quarter of the
  window has passed, needs no setting, and skips limits that do not report their window and paid
  extra usage. A config that names the new event is one 0.2.11 and 0.2.12 refuse.
- A closed work session's worktree that only build output keeps can be removed by asking. A
  close has always kept a worktree with ignored files, so every session that built something
  left its worktree behind for good, with a reason that did not say why. The close now says when
  ignored files are all that keeps a worktree and names them, and Cataly asks you; on your own
  message it removes the worktree with them (`work.clean`). Nothing else changes: the close
  itself still deletes no ignored file, and uncommitted, untracked or unpushed work, uncertain
  input, and a session that is open or was stopped keep their worktree whatever you say. So do
  a worktree with a Git repository of its own inside and one where another work session runs,
  was stopped, or finished and kept it. A work session's record no longer lists a worktree once
  it is removed (`cataly status work` showed the old path).
- A quota job says when OMP dropped a login. OMP removes an OAuth login by itself when its refresh
  fails or the provider revokes it, and until now only failing sessions showed it. `omp usage`
  already lists such logins; the job now sends `quota.login_expired` once for each (provider and
  how long ago, never the account), and the ops channel posts it under `alerts.quota`. Signing in
  again with `omp login` ends it; a login lost again later is reported again. A job's first tick
  only records what is listed, as it does for levels. Nothing is stored that 0.2.11 or 0.2.12
  cannot read; a config that names the new event (a template or a route for it) is one they
  refuse, so take that line out before rolling back.
- `cataly status stats --json` shows where an answer's time goes, per relay (`discord_answer`,
  `telegram_answer`, `slack_answer`): one read of the waiting answers, one lookup of the room an
  answer goes to, one part's post, and an answer stored to its first part's post stored. Nothing
  else about answers changes.
- Smaller release binaries. The bundled SQLite is built without the parts Cataly's store never
  uses (full-text search, R-trees, SOUNDEX, the `dbstat` table, STAT4), and Cataly's own code is
  compiled for size (`opt-level = "z"`): on linux-x64 the binary with voice goes from 23,528,312
  to 21,827,096 bytes (-7.2 %). A wake costs the hub about 0.2 ms more (p50 2.8 to 3.0 ms; the
  target is 5 ms). The store's file format and every query are as before.
- With `[ops] banner` or `thumbnail` set, the panel no longer reads and hashes both files (up to
  8 MiB each) every 30 seconds: it reads a file again only when it changed on disk. A replaced
  image still reaches the posted panel at the next pass.
- Following pull requests (`github` and `pr` jobs) starts far fewer `gh` processes. Each tick asks
  GitHub once which open pull requests changed (state, head, comments, reviews, review threads,
  checks) and reads only those in full; before, every open one was read with six `gh api` calls on
  every tick (192 calls and 32 s of CPU an hour on a hub following one or two). What is reported,
  and when a change is first seen, is as before; an unchanged pull request is still read in full
  every 30 minutes, and every one on each tick while that one call fails.
- Discord answers start sooner. Before its first part, an answer read the owner's message again to
  see whether a thread had been started from it: one more round trip to Discord. That read is left
  out when the Gateway already proves there is no thread: the message arrived live, no thread
  event has named it, and the Gateway session has lost nothing since. On the owner's hub an
  answer's first part is posted 463 ms after the answer is ready, where it was 889 ms (p50). After
  a new Gateway session, for a message read from history or after a restart, and once any thread
  event named the message, the read is made as before; where an answer goes is unchanged. A thread
  started while the connection is dead without the hub knowing (at most until the next heartbeat,
  about 41 s) is not seen: that answer is the reply in the channel, as when the read fails.
- The hub reads OMP's session files without building the entries it does not use. Tool results
  and compactions, which can be megabytes, are passed over by their type alone; a session resumed
  or checked is read by the few fields that name its model; and a request waiting for its answer
  is read again from the places of the lines that spoke plus what the file gained, not from the
  request to the end each time. On the owner's 14.6 MB session file a reply read during a long
  turn takes 11 ms where it took 105 ms and grows the reading process by 3 MB where it grew it by
  11 to 15, and the read before Cataly wakes or a work session is reopened takes 26 ms where it
  took 240 ms (the reading functions run on that file; the hub itself was not timed with them).
  What is found is what reading every entry whole finds; a line in a shape OMP does not write is
  still read whole.
- `work.open` names every fault of its arguments in one refusal, joined with "; and " (for
  example `note must be one line of 1 to 300 characters; and no model: give one or set [work]
  model`), where it named the first only and Cataly found the next by calling again. A call with
  one fault is refused in the same words as before, and a refused call still opens nothing.
- While Cataly is asleep or stopped and no work session is open, the hub reads OMP usage every
  15 minutes where it read it every 5 (12 runs of `omp usage` and about 20 s of CPU an hour on a
  hub nobody is using), and the ops panel reuses that answer the same way. The first tick after
  Cataly wakes or a work session opens reads at once; `cataly job run` and the panel's refresh
  read as before. A quota alert can come up to 15 minutes later while the hub rests.
- The Discord relay no longer takes off the 👀 mark 0.2.10 put on a request: one store read less
  for every answered request. A request 0.2.10 marked and that is answered only now keeps its 👀
  beside the ✅.
- `cataly status stats` tells the hub's own data apart in its memory (`anon_bytes` in `--json`):
  most of an idle hub's resident memory is pages of the program file, which nothing the hub keeps
  can change. Linux only; macOS does not tell.
- Less memory held. The store's page caches are halved (1 MiB for the writer, 256 KiB for each
  reader; long use ends with about 1.4 MB less of the hub's own data, at the same speed). And for a
  hub built from source, whose glibc kept every large buffer it had once freed (18 MB after the
  backup job read one 15 MB file), the service unit pins glibc's two thresholds
  (`MALLOC_MMAP_THRESHOLD_`, `MALLOC_TRIM_THRESHOLD_`) beside the one arena it already set: the
  same tick now leaves 3 MB. The released binaries are linked against musl and were not affected.
- The release binary is smaller again: on linux-x64 with voice, 20,960,920 bytes where `main`
  built 21,878,424 (-4.2 %). Store reads, supervised hub tasks and the part of the relay pipeline
  that does not depend on the relay are each built once, where every caller, task and relay had
  its own copy. Nothing they do changes.
- `cataly status work` shows how far a work session has got: its todo list (tasks done of all,
  and the one in progress) and how full its context window is, as OMP last reported them
  (`progress` in `--json` and in `work.status`; absent while OMP reports none, and for a session
  in the terminal runtime). `cataly status chat` shows the same for Cataly's own session. It
  costs no model call and no Discord post or edit, and nothing new is stored.
- Posts, cards, thread text, log lines and the recall store mask the secret values the hub holds
  wherever they appear as written, whatever their shape: its relay tokens and voice key once
  read, and the environment variables it started with whose name ends like a secret's
  ([Tokens and keys](docs/config.md#tokens-and-keys)). A token replaced in its file stays masked
  until the hub restarts.

### Fixes

- Attempt receipt cleanup no longer stops at a receipt it cannot remove. It keeps that receipt,
  logs why, and goes on with the rest.
- Replacing a one-line configuration value now keeps its trailing TOML comment.
- A work session's report keeps its line breaks and blank lines in its thread post, so a list or
  several paragraphs read as written instead of as one long line. Paths, links and secret-shaped
  text are cleaned and masked as before; a report whose secret-shaped text spans a line break (a
  `Bearer` at the end of one line and the credential on the next) still posts on one line, so it
  is masked. Long reports are split across posts at line breaks as before.
- A submitted work session no longer fails Cataly's close on checks it already passed.
  `work.close` ran every check again and counted an owner check as failing, so a work session
  waiting for your confirmation could never be closed that way, and one whose checks passed could
  fail later, for example a check of an open pull request once you merged it. Now the recorded
  proof stands: while your confirmation is pending, the close says so and names the proof card's
  button or your own message, and a proof that passed closes with only unsent work checked again.
  A work session that never submitted runs its checks as before, and your word still overrides
  failing checks. A pending owner item reads `owner confirmation: …` (`주인님 확인: …` on the
  card) instead of `owner owner confirmation: …`.
- A work session's report is no longer refused with `unknown field` when the model fills the
  tool's other fields with empty values (`"evidence": ""`, `"path": ""` or `null`). A report that
  sets `evidence` or `path` to a real value is still refused, with the operation the field
  belongs to, and nothing is stored.
- When a headless work session is busy, a refused model change now tells the caller when to
  retry. The request is not queued and does not change the current model.
- Rule 0 now also refuses the spend behind `doas`, in an `env -S` (`--split-string`) string, and as
  a `find -exec`, `-execdir`, `-ok` or `-okdir` action. Before, these let it through; other `find`
  words and `env` options stay text.
- The bridge link is placed and looked for where OMP reads it when `PI_CONFIG_DIR` names OMP's
  profile folder: `~/<PI_CONFIG_DIR>/agent/extensions`, as OMP 19.1.1 and later resolve it. Cataly
  passed the variable on to OMP but kept the link in `~/.omp/agent/extensions`, so a hub started
  with it ran OMP without the bridge while `cataly health` reported the link as fine. A hub
  started with the variable now makes the link there by itself; `PI_CODING_AGENT_DIR` still wins,
  and a hub with neither is unchanged. The hub's own `cataly` children and a worker's
  `cataly update` get the variable too, so they resolve the same folder.
- A pull request Cataly follows for a work session now reports in that session's thread too, as
  the spec has it (WS-24). `pr.follow` took only the PR and the job, so new feedback, failed checks,
  a push by someone else, merge, close and reopen of a PR a work session opened went only to the
  `pr` job's destinations, never to the thread where you follow that work. `pr.follow` now takes
  `key` (an open work session) and `thread` (`discord:<thread>`, or `none`; by default the
  session's own thread, else the room it started from, as its alerts). Those events go there as
  well while the session is open, and every event of the PR names the session; following again
  replaces both and keeps the start, and `cataly pr list` shows them. A PR followed without a
  work session, or for one that is closed or gone, reports as before. 0.2.11 and 0.2.12 read a
  linked follow as a plain one.
- With `[cataly] work_threads = "cataly"`, Cataly's answer to the message a work session's thread
  was started from (`work.open` with `thread_from`) goes into that thread, after the kickoff,
  instead of into the channel as the reply. The thread is Cataly's in that mode, so its answer
  there is no longer split from the rest of the conversation (an answer naming no room went to
  the channel while everything after it went to the thread). The thread is known from the
  creation journal, with no read of the message. An answer ready while `work.open` still runs,
  also one Cataly gives in the same step as the open, waits until the thread is made and, with
  a kickoff, until the open is done, so the kickoff stays first; Cataly's tool says it waits.
  A launch queued for its worker posts its kickoff only when it starts, so there the answer
  comes first. A thread made beside a message in another thread, or as a work-session forum
  post, is not started from the message: the answer stays the reply where the owner wrote. With
  the default `work_threads = "work"` nothing changes.
- A cost cap set in OMP no longer silences Cataly unnoticed. `docs/config.md` told owners to put
  `--max-cost` or `--max-time` in `[sessions] extra_flags` as if they limited work sessions only;
  those flags, like OMP's `session.maxCost`, reach every session Cataly hosts, its own chat too,
  which lives for days. Once a session reaches its cost cap, OMP refuses every later request of it
  until the cap is raised, and Cataly treated that as an ordinary failed turn. Now the hub tells
  you once per session, until the model answers again or the session starts again: in your
  home room when Cataly's chat is capped (event `session.cost_capped`), as an urgent alert in its
  thread when a work session is, its own goal turns included. Each says how to go on: raise OMP's
  `session.maxCost` (no restart), or change `--max-cost`, run `cataly config reload` and restart
  the session. `cataly config check` warns once when `extra_flags` holds `--max-cost`,
  `--warn-cost` or `--max-time`, by flag name: it names them, says they reach every hosted session,
  Cataly's chat included, and that only the cost cap stops requests (after `--max-time` OMP runs
  no more model turns). Values are left to OMP, which refuses an invalid one at start; the file
  stays valid. A session in the terminal runtime
  shows the cap in its terminal only.

### Internal

- `DESIGN.md` 9.1 states that another OMP extension can replace a bash call's input after
  Cataly's shell veto judged it, and that Cataly cannot refuse or detect that through OMP's public
  surfaces: extensions are trusted code, outside the veto's accidental-command boundary.
- New tests: a new lead without `[cataly] cwd` works in `~/cataly-lead` (owner-only); a lead
  started in the home folder resumes there without making that folder, and only a fresh one
  moves; stream jobs run in the set folder, else the anchored session's, else the new default.
- New tests, with `[cataly] work_threads = "cataly"` against the fake Discord: Cataly's answer to
  the message a work session's thread was made from goes into that thread after the kickoff; an
  answer given while Discord still makes the thread, or before the kickoff is out, posts nothing
  until the open is done; a thread made beside a message in another thread leaves the answer the
  reply there. The test bridge can send a tool call and read its answer later, as OMP runs tool
  calls side by side.
- The hosted contract test against the latest OMP passes on OMP 19.4.10, where the `task` tool
  always runs its subagent in the background and answers with a spawn receipt: the structured
  child's result is read from the completion notice that follows. 19.1.1 and 19.4.2 still answer
  in the tool result, and the test reads it there.
- Unit tests and the npm package test no longer fail now and then with "Text file busy" when
  they run a script or binary they just wrote: `cp`, a child process, writes the file they run.
- `docs/measurements.md` records the 0.2.12 baseline: the idle hub's own CPU and that of the
  programs it starts, store commits, real wake and answer latencies, the release binary by part
  and four build settings tried.
- New tests: the lane record 0.2.12 stored still reads, and one stored now reads in 0.2.12 after
  a rollback; the hub's first store maintenance pass prunes the store and removes the pruned
  files; a reload gives a running job its new command and period; a tick's `gh` calls are counted
  with its pull requests unchanged, with one changed and with the change probe failing.
- `DESIGN.md` 2.3 states the idle memory check CI runs (a limit per target), in place of a
  comparison with `main` that was never built.
- The event kind `config.cleaned`, which nothing has emitted since 0.2.10, is gone from the
  table of kinds; stored events of that kind still read.
- Discord: a live message that is not the owner's moves its room's position without the
  Gateway's read loop waiting for that commit.
- The size limits CI holds the release binaries to follow the figures `main` printed after the
  smaller build, for the three targets that still had the 0.2.12 limits.
- `docs/measurements.md` has the answer path on the owner's hub by stage, before and after the
  source message's read was left out, and what one call to Discord's API costs from there.
- `docs/measurements.md` has one hour of real use by stage: where the time of a message and of a
  work session went, what waking Cataly costs, and the session-file reads before and after.
- A work-session record is read without the ten fields that are written only for a rollback
  (`ceilings`, `deny`, `allow`, `grants` and six old watch counters). They are still written:
  0.2.11 and 0.2.12 refuse a record without them. Their writes can stop once those two are out of
  the supported range.
- `CHANGELOG.md` keeps the supported releases; 0.2.0 to 0.2.10 and 0.1 moved, unchanged, to
  `docs/changelog/`.
- Helpers that were byte-identical copies are one: `enabled()` and `installed_omp()` of the
  contract tests, and `short()` of the voice crate.
- `docs/measurements.md` has the soak run on 0.2.12 and on `main` the same day (the same rise,
  no descriptor, thread or task kept) and what wakes the idle hub, thread by thread.
- The hub's status reply no longer carries `quota_gate`, which only `cataly update` of 0.2.3 and
  older read; 0.2.11 and 0.2.12 default it when it is absent.
- `docs/measurements.md` has the hub's memory on the released (musl) build and on a glibc build
  under three allocator settings.
- CI's idle-memory step prints the hub's anonymous memory beside its resident memory and holds
  the Linux targets to a limit for it (half again above the first figures: 3,140 kB on linux-x64,
  3,488 kB on linux-arm64). `DESIGN.md` 2.3 names it as the figure to judge a change to what the
  hub keeps by.
- `docs/measurements.md` has the binary after each of those three changes, why the panel images
  were left as they are, and what removing AWS-LC from the voice build gives (2.1 MB) and waits on
  (a `dimpl` release).
- CI's size limits for the two Linux targets follow the smaller binary (about 2 % above what the
  run printed: linux-x64 21,080,984 bytes with voice and 12,384,656 without, linux-arm64
  17,190,712 and 10,636,976), and for the two macOS targets what `main` printed after it
  (darwin-arm64 16,140,688 and 9,560,992, darwin-x64 19,564,488 and 11,213,624).
- The hub soak runs every week on one linux-x64 runner (`.github/workflows/soak.yml`), with the
  service unit's allocator settings and a budget for the anonymous memory's slope
  (`CATALY_SOAK_ANON_KIB`, measured in `docs/measurements.md`); a soak over it fails the run. It
  never runs on a pull request.
- CI's `cargo deny` job counts the packages the default and the voice release build depend on,
  proc macros included, on each release target (88 and 256 on linux-x64 today), and fails when a
  count differs from its line in `scripts/dependency-ceilings`. A pull request that adds a
  dependency sets the new count and says why; one that removes some sets the lower count, so the
  room is not filled later unnoticed.

## 0.2.12 (2026-12-08)

### Upgrade notes

- A fix-only release for 0.2.11: no setting, store schema or command changes, and a rollback to
  0.2.11 needs nothing. OMP 19.4.8 is still the newest tested release.

### Fixes

- The ops panel updates again with three or more open work sessions. Discord refused its "All
  sessions" button because the button's symbol `≡` is not an emoji, and with it the whole panel
  edit (`board edit failed`, Discord error 50035) from 0.2.11 on. The reload and list-page buttons
  had the same problem; all four now use emoji Discord accepts (#645).

## 0.2.11 (2026-12-08)

### Upgrade notes

- Managed hubs from `install.sh` now run from a fixed executable, `~/.local/share/cataly/runtime/cataly`
  by default. The next service refresh moves an earlier install to that path. macOS may ask for
  privacy permissions once after the move, and on every upgrade if the release does not carry the
  same Apple Developer ID signing identity.
- Your main conversation is Cataly; separate repository conversations are work sessions.
  Use `cataly chat ...`, `cataly work ...`, and `cataly status chat|work`, with `[cataly]` and
  `[work]` settings. Setup uses `--model` and `--cwd`; worker capacity uses `work`.
  Tools use `cataly`, `cataly_work` and `work.*`.
  The old command, operation, argument and setting names still work with warnings for one version.
  Older extensions keep their executable tool names until restarted with the new extension.
  The control protocol stays compatible when updating the CLI without restarting the hub.
  Rollback checks the previous binary's config parser before switching. When it needs old setting
  names, Cataly keeps a private copy of the original and changes only those spellings.
  Existing saved sessions, queued work, database fields and recovery paths are kept.
  New conversation and work-session events use `chat.*` and `work.*`; old event records stay readable.
- A work session now starts from your own message. Cataly names it in `work.open` (`origin`, or
  `thread_from`), and the session gets its text as Cataly received it, plus at most one line of
  Cataly's (`note`). Cataly no longer writes a request for it; `request` and `request_file` from
  Cataly still work with a warning for one version, and `cataly work open` still takes the request
  you type.
- Status is in the ops panel and `cataly status [area]`; choose `chat`, `work [key]`, a messenger,
  `voice`, `jobs`, `workers`, or `stats`. Work-session rows share the panel's renderer.
  `work.status` replaces `lane.list` and `lane.board`. Separate status/list commands are now
  `cataly status` areas; their 0.2.10 spellings (`lane list`, `discord status`, `job list`,
  `worker list`, `stats` and the others) still run for this version with one warning on stderr,
  as do `pr follow`/`unfollow`, `job enable`/`disable` and `voice restart`; ask Cataly instead.
  Recovery commands, including `chat status`, `chat accept-model`, and work interrupt/answer, remain.
- Events are stored once in SQLite. Use `cataly events --follow` and `cataly events --body <id>`;
  long event messages link to that exact body instead of a copied file. Existing event logs stay
  untouched. Home backups stop tracking `logs/` without deleting local files or old commits.
- `cataly limits` is replaced by `omp usage`; for this version it runs `omp usage` with a
  warning. Quota alerts and the panel's usage view remain. `[limits]` is accepted with one
  warning and ignored.
- A 0.2.10 `[fallback]` still reaches OMP for this version, written into the overlay as
  `retry.*` as before; `cataly config check` names the four OMP keys to move it to. Without it,
  hosted sessions use your OMP `retry.*` settings unchanged. Setup's `--fallback-*` flags and
  `model.set` fallback arguments are gone; model checks and spending guards remain.
- A headless Cataly chat or work session no longer stops for its model. When OMP runs another
  model than the one set, or the model cannot be checked, the session keeps working on what OMP
  runs, you are told once, and `cataly chat status` or the work session's status shows the check.
  Terminal (Tern) sessions keep their model hold and `cataly chat accept-model`, unchanged.
- Rust reconnect and restart paths share one capped backoff implementation, with their existing
  delays and reset windows preserved.
- Questions use OMP's `ask` tool and Cataly's existing form cards. The separate question and
  request ledgers are gone; their old database rows remain. The ops panel shows unanswered messages.
  On the first updated hub start, the requests a 0.2.10 lead left open go to Cataly once, with its
  restart notice.
- A question card goes to the thread your request came from, and its heading follows
  `[hub] language`. A recommended choice is no longer used on its own: set
  `[discord] form_default_after` to keep the old timed default (it was 3 minutes).
- Memory follows your OMP `memory.backend` setting. On the first updated hub start, existing
  `profile.md` contents are copied once into `[cataly] instructions`; the original and archives stay.
  If no instructions file was configured, Cataly creates one and records its path automatically.
  Profile tools and daily refresh are gone; `notes_hour` is accepted with a warning and ignored.
- Restart resumes the same OMP conversation and records only the resumed-work and unanswered-message
  counts. Model-written recaps and the onboarding conversation are gone. The digest when you come
  back after `[discord] away` stays. Stored onboarding consent is preserved.
- A completed Discord setup posts the ops panel and one fixed greeting in your home channel,
  in your configured language. It does not ask the model to greet you.
- Work-session cards and the ops panel now have an owner-only Stop button. Stopping interrupts
  OMP and keeps the conversation and files; an explicit reopen continues that conversation.
  The lead uses `work.stop` on the owner's message. The old pause/resume/park/abandon operations
  and step-receipt tools are gone; existing database records remain readable.
- Uncertain delivery no longer blocks later messages or idle sleep. A replay is attempted at
  most once with the original ID only when duplicate prevention or proven absence makes it
  safe. Telegram, Slack and an unconfirmed write to a live headless OMP session are not replayed.
  An uncertain ops-panel create is reconciled against the bot's history before another create.
  Manual delivery confirm/release commands and `lane.board-found` are gone.
- A new Discord setup enables voice when your private OpenAI key file is ready. Setup shows the
  call costs before you apply. Without a key you still get text chat, and so you do when the key
  file is open to others or the bot cannot speak in the voice channel: setup says why voice was
  not enabled. Existing installations keep their voice settings, and `--voice off` keeps calls off
  even if a key is present.
- Cataly is now licensed under the MIT License. Releases up to 0.2.10 stay available under
  AGPL-3.0-only. Contributions are licensed under MIT as well; the contributor licence agreement
  (`CLA.md`) and its pull request check are gone.
- A lead or lane started by an older Cataly extension refuses a model change from the ops panel
  ("update the extension and restart the session"); restart the session after updating.
- Browser and computer use are on by default. Cataly and work sessions now have OMP's `eval` tool
  (where OMP's `browser` and `computer` helpers run), and it asks you first only when your own OMP
  approval settings ask (under OMP's default it runs without asking). Set `eval = "ask"` under
  `[cataly]` or `[work]` to approve every run, or `eval = "deny"` to turn it off again. The
  setting takes effect when the hub restarts.
- The lead now does most work itself, with OMP's subagents for parallel parts. It opens a lane
  in its own thread only when you want the work in a thread, when it needs another PC, or for long
  repository work that should outlast a restart. Ask for a thread and you get one as before.
- The README is now in English and Korean only; the German, Italian, Japanese and Chinese pages
  are gone.
- The ops panel shows this computer's load, memory and disk as numbers only; they no longer turn
  the panel amber or red. You get one alert when the computer is low on free memory or disk and
  one when it has room again (`host.low`, `host.cleared`, under `[ops] alerts.pressure`), from the
  `health` job, or from the `pressure` job when no `health` job is enabled. A pressure alert card
  open when you update closes when the host has room again. The "ready for heavy work" and "busy
  again" notices and the high-load alert are gone. The `pressure` job's `alert_load`,
  `ready_load` and `max_sessions`, and its `pressure.alert`, `pressure.clear`, `pressure.ready` and
  `pressure.busy` templates, are ignored (`cataly config check` names them; delete the lines).
- New `pressure` defaults: memory is low below 10 % free, disk below 16 GB free; low memory
  clears at 5 points above that, low disk at 8 GB above. A `min_free_memory` or
  `min_free_disk_gb` in your file still applies.
- `cataly slot` is deprecated: for this version `cataly slot <name> -- <command>` warns and runs the
  command at once, without a slot; it goes in the next version. Run heavy commands directly, or
  one at a time with `flock <lock file> <command>`. `[coord.slots]` is ignored.
- `cataly transcribe` is gone; `[transcribe]` is ignored.
- Slack works only as the app's bot user. `[slack] role` is ignored, and the Slack token file
  needs `api=xoxb-…` (a member's `api=xoxp-…` token is refused). `cataly setup --slack-role` is
  gone.
- The hub no longer reminds lanes or tells you a lane is stalled or stuck. Instead, when a lane's
  turn ends without a report, what the lane last said in that turn is posted to its thread, once.
  A turn that made a report posts only the report.
- A lane posts text and attachments immediately. It names the owner or lead only when it needs
  a reply. On submission the thread shows each proof result and a masked excerpt; failed proof
  goes back to the same session. When every item passes there is no waiting period. Only the
  owner can confirm items that need a human or send them back for more work. A progress report
  0.2.10 still held back for 20 quiet minutes when you update is posted once when the hub starts
  again.
- `[lanes.oversight]` no longer does anything: `enabled`, `first_reminder`, `second_reminder`,
  `stall`, `busy`, `quiet`, `sweep` and `thread_quiet` are accepted and ignored, and
  `cataly config check` warns once for each. `objection`, `post_kinds` and `post_raw` are also
  ignored: a lane's reports and last words always post in its thread, and a 0.2.10 file with
  `post_kinds = []` or `post_raw = false` gets a warning saying so. Use command proof (30
  seconds by default, adjustable per item) or owner confirmation rather than the old issue, pull
  request, file, or web checks; a lane open at the update keeps its stored `file` check (a bare
  path passes when it exists, one with a hash or field waits for your confirmation).
- With `owner_alerts = false`, the alerts you are not told go to the lead, and
  queued launches are told to the lead again. A lane without a thread no longer posts its proof
  result in your home room; the lead hears it, and only a card you must answer goes there.
- With `[cataly] work_threads = "cataly"` a work session's thread is Cataly's: the hub posts none
  of the work session's reports or last words there (the report shows `held: Cataly's thread`);
  each wakes Cataly, which can include the report's local files in its answer or leave them unpublished.
  Every work session alert, urgent ones
  included, reaches Cataly too. The default (`"work"`) posts as above. (#487)
- Low memory or disk still raises an alert, but no longer stops the lead or a work session from
  starting. `[sessions] cap` limits session starts; workers keep their own caps. `[lanes] max`
  is ignored.
- Work sessions use the lead's fixed startup timing: 60 seconds per attempt, one notice at
  15 seconds, and retries on the same conversation within five minutes after a timeout and
  confirmed exit. `[lanes] start_budget` is ignored.
- Cataly no longer sets per-lane time, token or cost ceilings. Use OMP's cost or time limits if
  you want them. Lane priority, launch previews, close lessons and the pull request policy check
  are gone. Use a command check if your repository needs a policy check. `cataly config check`
  warns once about each retired setting (`ceiling_minutes`, `ceiling_tokens`, `ceiling_cost`,
  `[lanes.identities]`) that is still present.
- Your home folder now shows as `~` everywhere Cataly masks secrets (replies, posts and logs).
  Lane thread posts and claim evidence now mask secrets too.
- Discord and Slack now mark your message ⏳ when Cataly receives it and replace that mark with
  ✅ once the answer is posted. A Discord message 0.2.10 marked 👀 loses its 👀 too when it is
  answered. Discord also shows Cataly typing. Telegram marks a received message ✍ instead of 👀
  and still replaces it with 👌.
- The lead no longer gets a reminder a minute after your message is still unanswered; the answer
  posted at the end of its turn, and the reminder when a turn ends without one, stay.
- Work-session threads no longer carry `[working]`, `[waiting]` or `[done]` in their titles and
  are never archived. Run `cataly setup` once: it makes the forum `#cataly-work` in the Cataly
  category, and each new work session opens there as a post tagged 진행, 확인 필요 or 끝남. Without
  the forum, a work session's thread opens on your message as before, and the ops panel's lanes
  line shows where it stands. An older thread loses its status word the next time its status
  changes.
- Messages from other people are no longer reported to the lead after a while.
  `[discord] others`, `others_alert` and `others_drop` are ignored; `cataly config check` warns
  about them and they can be deleted.
- A rollback to 0.2.10 needs no config change: `#cataly-work` stays in `channels`, and 0.2.10
  treats it like any watched forum, reading your messages in its posts. It puts its status words
  back in front of a work-session thread's title at its next status change and archives one that
  finishes. One exception: the channel picker leaves `[discord] others` as it is, and 0.2.10
  refuses a file whose `others` names a channel missing from `channels`. If you stopped watching
  such a channel, delete the `others` line before you roll back.
- The store moves to schema 18 with three additive migrations (delivery retries, restart
  follow-ups and an index for the arrival-queue byte sum). The reader floor stays 11, so 0.2.10
  and earlier still open the store after a rollback.
- OMP 19.4.8 is now the newest tested release. 19.1.1 is still the minimum.

### Models

- The Discord ops panel's Models button lets the owner change the running lead or a lane to a
  suggested model or an exact `provider/id`, with an optional thinking level such as `:high` or
  `:auto`. Cataly checks the change with that session's OMP before it reports it, and saves it for
  the next start: the lead's `[lead] model` and `thinking`, a lane's saved model.
- Model selectors may name an upstream route (`provider/model@vendor`); the lead and lanes keep it
  across fallback and resume, and a lane's saved model keeps it too.
- A fallback now ends only when OMP is back on the configured model and route, not on the model
  alone. An explicit thinking level, `:auto` included, is kept through selection, fallback and
  resume.

### Browser and computer use

- `[cataly] eval` and `[work] eval` (`on`, the default, `ask` or `deny`). With `on`, eval's
  approval is your OMP settings', as for any other tool; a work session's subagents can run it
  when those settings let them. With `ask`, each eval cell asks you first, in every OMP approval
  mode; no approval covers the next cell. Approval cards show the cell's code in a code block. A
  work session's eval approval is posted as a card in its thread that only you can press (with
  `[discord] remote_approvals`; otherwise answer it with `cataly work answer`). Cataly may deny a
  work session's eval approval but never approve it. Under `ask`, a work session's subagents
  cannot answer an approval, so their eval calls are refused. Look-only work sessions never have
  eval. With `deny`, eval is hidden and refused as before, and Cataly and work sessions know to
  tell you how to turn it on. `cataly setup` shows the setting in its summary.
- Each launch now reads its `PI_PY`/`PI_JS` pins from the overlay file it names, so the pins always
  match that overlay, also on Tern and workers.
- Cataly's and work sessions' rules now say that they never spend, merge, deploy, publish or
  destroy data on their own through any tool, eval included; a work session's rule lists what
  spending covers (a saved reset, credits, paid overage, another account, provider or model).
  Their subagents, which OMP gives none of their parent's rules, now get a short rule of their own
  saying the same. A subagent started by an older Cataly extension does not get it until the
  extension is updated.

### Fixes

- `cataly status --install` now reads the install records only once to report the current
  and previous versions.
- Ops panel recovery no longer looks up the bot's ID again for every page of Discord history.
- Retrying an uncertain steering request now returns its saved receipt even after the work
  session's process exits, without sending the instruction again.
- When Cataly starts a new conversation after rollover, its handoff includes the newest 12
  unanswered owner messages even when more than 200 replies are owed.
- The OMP extension now selects the same hub socket as the CLI for relative environment paths
  and runtime paths containing multibyte characters near the Unix socket length limit.
- A full service-manager notification queue no longer hangs the hub at startup, shutdown or
  during watchdog pings.
- GitHub watches no longer scan the full list for each followed PR when checking closed or expired entries.
- The OMP extension's offline event buffer now stays within 1 MiB even for messages with multibyte text.
- Long Discord, Telegram and Slack posts no longer repeatedly scan the whole unsent text while
  splitting it into parts.
- Long runs of backticks no longer slow table rendering in Discord, Telegram and Slack posts.
- Message previews now stay within 2 KiB without splitting emoji or other Unicode characters,
  so long messages in any language reach the hub as valid text.
- When an OMP probe fails, session refusals show the time left until the next probe, not the
  original retry delay.
- A local OMP that closes its output early now gets the full 15 s to finish saving its
  conversation after its input closes, instead of being sent TERM after 1 s.
- npm can install the static Linux binaries on musl systems as well as on glibc systems.
- Voice status stays closing until the session summary is finished, instead of showing idle early.
- When an account usage refresh fails, the ops panel keeps the newest successful reading,
  including one from another refresh that finished in the meantime.
- `cataly events --follow --since` no longer replays older events when none match the requested
  time range, and keeps following new events.
- `cataly config check --file` reports an error for a missing file instead of validating defaults.
- Storing messages for earlier-conversation lookup reads only their own room's parent, so many
  watched rooms no longer slow down every saved message.
- The README on npm now links to the right documentation sections, including the 0.2.11 upgrade notes.
- A PR follower with no watched pull requests no longer fails when it cannot read the `gh` login.
- Closing a worker connection immediately after it starts no longer loses the close notification.
- Worker connections now queue at most 16 channels waiting to be accepted, rather than up to 33.
- Discord away digests now identify capped room and event listings instead of implying complete counts.
- The away digest lists Cataly's chat status changes under Sessions again, with older session
  records still shown and no duplicate chat warnings.
- Jobs with many remembered items do less work when looking up and listing their saved conditions.
- Worker bridge connections now recover from temporary socket accept errors; a permanent error
  ends the worker connection so the hub can reconnect.
- Proof commands that exit unexpectedly or time out now show complete stderr diagnostics ahead of
  stdout progress messages.
- Earlier-conversation recall now keeps the most relevant messages when the context line exceeds
  3 KiB, rather than dropping a distinctive match in favour of more common words.
- The ops panel reports unreadable work-session records as errors, without counting them as waiting for you.
- The ops panel and alerts use their embedded artwork without scheduling a blocking task on every
  refresh when no image files are configured.
- The ops panel now shows when cached usage was last read if refreshing it fails.
- `cataly setup` now says when a health or pressure job cannot be added because another job
  already uses its name, and keeps that job unchanged.
- Captionless Telegram stickers now reach Cataly as file attachments instead of blank messages.
- `cataly setup` now rejects `--approvals` and `--profile` for Telegram- or Slack-only setups
  instead of silently ignoring these Discord-only flags.
- Forms whose choices or text limits cannot be shown in Discord now stay local, with the command
  to answer them on the machine, instead of presenting unusable controls.
- Discord proof cards overtaken by a newer submission or work run now say they were superseded,
  rather than showing ongoing work or implying that the earlier proof passed.
- `cataly config check` now rejects event templates with a missing closing `}`, such as `{job`,
  and explains how to write a literal brace.
- Discord files whose attachment names would collide now get distinct names, also in captions and
  notices about files that could not be attached.
- Worker registration reports read errors without overwriting existing `known_hosts` or
  `authorized_keys` files.
- Opening a work session on a worker now warns when the hub checkout's local edits cannot be
  inspected. The worker still starts from the pushed commit.
- The follow-up session recovery notice after a rollback no longer calls it an update; if
  recovery is still unresolved after the last wait, the notice shows how to check its status
  instead of promising another result.
- `cataly worker update --json` now exits with status 1 when any worker's update fails, just
  like the text output.
- New unanswered messages and unfinished restart follow-ups are reminded even when older ones have
  used all three reminders; Cataly no longer sleeps while a reply reminder is still due.
- Short context previews of channel details and earlier messages no longer build a full one-line
  copy before truncating.
- A reconnected Tern session no longer takes input based on its old idle or working status while
  waiting for the bridge to report its current state.
- Slack now catches up missed group-DM messages on reconnect once it has recorded an explicit
  group-DM event, without reading unclassified private channel history.
- A work-session report recovered after restart keeps its request for a reply from you or Cataly.
- Health no longer marks an interval job stale just because a dry run or execution error
  followed a recent good live run.
- Message intake checks queue capacity without reading queued payloads, reducing delays when
  many messages are waiting.
- An acknowledged work-session reopen that retries and then fails posts one hold notice with
  its reason, rather than two notices in the work session's thread.
- Removed an unused internal work-session reopen flag; reopening still preserves the session history.
- Reopening or switching to a known work session in the terminal no longer reads every open work
  session's record to find it.
- Checking whether a session's mailbox needs attention is faster and uses less memory: wake and
  delivery-confirmation checks no longer load queued message texts.
- Short event and log previews are produced without scanning the full text of long messages.
- Routing incoming messages to work sessions no longer loads unrelated work-session records.
- `cataly events --follow` now exits cleanly when its output pipe closes, including with `--json`.
- On macOS, `cataly events --follow` now ends cleanly when the hub closes the stream, instead of
  reporting that the hub closed the connection.
- A saved timer that no longer parses after a restart can now be cancelled, freeing its name for reuse.
- Linux container memory headroom uses one usage and cache sample per cgroup level for both limits.
- The worker-disconnect test for an unconfirmed delivery now waits for the fake OMP to skip the
  session entry before dropping the connection, avoiding spurious CI failures.
- Refreshing or reloading settings while a scheduled probe or periodic job is running no longer
  counts that same run as a skipped overlap.
- Home backups no longer pair a stale config with a fresh store snapshot when the live config is missing or unreadable.
- `work.status` now tells you to reopen a running work session that was lost, rather than
  leaving its next step blank.
- Work-session status counts uncertain deliveries without loading queued message bodies.
- Voice shows only reports from the current run of a work session, not stale reports after reopen.
- Work-session status no longer shows a startup model mismatch after a live model change is
  confirmed.
- Delivering a job event to several destinations now reads its stored output once per batch,
  reducing database work and memory use.
- Stopping a stream job prevents its buffered output from producing events under a replacement job
  with the same name.
- Checking the OMP bridge no longer reads an oversized extension file in full.
- Work-session status now identifies a failed report read instead of saying there is no report, while
  still showing the other work sessions.
- Adding a new table to `config.toml` now preserves existing whitespace and line endings,
  including CRLF.
- Startup and model-check notices skip unnecessary session and recovery lookups, without changing
  when Cataly tells you about a hold or slow start.
- Rollback refusals now name the rejected settings in both your original config and the
  rewritten compatibility copy if the previous version rejects both.
- Setup now switches voice providers in configs with quoted TOML keys without rewriting
  unrelated settings.
- First Discord setup still sets up text chat when voice tuning flags are given but the default
  key is missing, unless `--voice on` explicitly enables voice.
- Cataly now recognizes `rc.10` as newer than `rc.2` when checking or installing a prerelease.
- A rate-limit delay too long for a `Duration` (for example `retry_after: 1e20` from a server or
  proxy) no longer panics the task that made the call: a Discord, Telegram or Slack relay, or a
  release check against GitHub. Such a delay now counts like any other wait over 60 s: the call
  reports a rate limit, and a Discord route or global limit holds until it runs out.
- A work session's report shown in its thread, in Cataly's wake line or in status no longer keeps
  pieces of terminal escape sequences other than colours: a window title, a hyperlink (OSC 8,
  which `ls`, `git` and `cargo` can print) or a character-set switch now goes whole. Before, only
  the ESC went, so `\e]0;title\a` read `]0;title`, and a hyperlink's address, query included,
  reached the thread. A link in a thread post also loses its user name and password:
  `https://bob:secret@example.com/r.git` is posted as `https://example.com/r.git`. A link with a
  `?` or `#` before its `@`, where a raw one in a password cannot be told from an `@` in the
  query, is posted as `[link removed]`.
- A setting you wrote over several lines in `config.toml`, such as a `[discord] channels` array
  with one channel per line, is now replaced whole when Cataly writes it (the ops panel's 📡
  Watched channels, setup's channels step and setup's other writes), on one line that keeps a
  comment you wrote after its last line. Before, only its first line was replaced and the rest
  stayed behind, so the file no longer parsed and the change was refused.
- A cron job whose hub was down long enough to miss 1,000 runs (about 17 hours for a job every
  minute) now still runs the occurrence due when the hub is back, as it does after a shorter stop.
  Before, the count of skipped runs stopped at 1,000 and the run due right then was lost too.
- A consumed one-shot job stays on hold after edits, including changes to its time or kind. To
  schedule another run, use a new job name.
- The shell rule against spending a saved reset now also catches the command behind a leading
  redirection such as `2>/dev/null` or `2>&1`. It no longer refuses a command that only quotes the
  refused one in single quotes or escaped backquotes, such as a commit message describing it,
  except in a value assigned to a variable or a line with a here-document or `$'…'` quoting, which
  it still reads as written.
- More of what Cataly tells you is in `[hub] language`: the result of an op it ran on your message
  (`chat.restart`, `update.install`, also when the update is finished by the next hub), a work
  session's updates in its thread and their `needs` mark, the files left out of a post, the
  pass/owner/fail marks on a submission proof card, the note on a message that held a room, and the
  refusals of question, stop and work-session buttons. Keys, IDs, ops, commands and the system's own
  error details stay as they are. Job event templates you did not reword stay English.
- Cataly's own tool calls no longer give up after 5 s. `work.open` took 7 to 14 s on a busy host,
  so the bridge said "Cataly did not answer in time: nothing was recorded or started" and "Retrying
  is safe" while the work session kept starting; a retry has a new call ID, so it was not
  deduplicated. The `cataly` tool now waits 60 s (`answer`, `hub.restart.result` and `avatar.set`
  keep their longer waits). The hub records every call of its run by its tool call ID, errors
  included: the same call ID again gets the first answer and runs nothing twice, and the new
  `call.result` op (`call`: the tool call ID) returns a call's own answer, waiting up to 50 s while
  it still runs. A call the bridge stops waiting for now says so with its call ID and
  `call.result`; the work-session tool, which has no such op, says to check before repeating.
  A stop word or `cataly chat interrupt` during any Cataly or work-session tool call now ends its
  wait at once instead of waiting for the hub's answer, so the longer wait never holds up a stop.

- A subagent's own bridge connection can no longer run its parent's Cataly or lane tool. The hub
  answers its tool calls with "a subagent has no Cataly tool"; its shell and model checks are unchanged.
- When the owner asks Cataly to check or report something after `hub.restart`, it can keep that
  follow-up across the restart and post the result back to the original request. The restart
  acknowledgment and the final result have separate delivery records. The restart runs even when
  the follow-up cannot be kept (the owner is told), and Cataly is reminded to post the result.

- A process a new Cataly or work session starts in its first moments (before the hub had saved its
  startup record) is now recognised as inside that session on the control socket. Before, the hub
  registered the session's OMP only after that save, so such a process could be taken for an
  outside caller: refused with its launch token, and without it treated as the owner.

- A global `[sessions] runtime = "tern"` no longer refuses work sessions on workers: remote sessions
  always run headless, and close/reopen or a hub restart keeps the runtime stored with the session.

- A new Cataly chat in Tern is no longer closed while it starts. Startup-record cleanup (run by
  work-session passes and worker reconnects) could come after Tern opened the block but before the
  bridge's hello, take that start for an abandoned one and close its block; the start then failed
  at its 60 s deadline. Records of starts this hub is still running are now left alone.

- An unpinned Cataly chat changes conversations at 56 MiB, once its current turn finishes. It
  saves a handoff naming the messages still awaiting a reply, keeps the original transcript, and
  takes new messages in the new conversation without replaying old input. This also brings back a
  chat whose transcript was already over 64 MiB. A finished automatic reply can still be read from
  the old transcript.
- Starting and stopping stream watches now reserve and return slots in the same order as their
  saved records. Exhausted watches stay listed without occupying one of the 16 active slots.
- Repeated uncertain deliveries to your chat share one notice. A failed notice cannot raise
  another one, and Cataly can review and verify deliveries through its own tool (`inbox`,
  `inbox.confirm`, `relay.recover`) instead of using commands its shell cannot run.
- `cataly setup --lead-model`, the owner's `model.set` and the ops panel's Models now change
  `[lead] model` through one writer. Setup and `model.set` keep the file's comments and spelling
  and an existing `[lead] thinking`, and they work on a lead written as an inline table or with
  dotted keys; before, such a file got a second `[lead]` table and the change was refused.
- A message to the lead or a lane that is in the middle of a turn now reaches it at its next tool
  step instead of when the turn ends. Before, a lane that worked for hours in one turn got the
  lead's messages only at the end, all at once, and after 6 hours the hub wrongly called a message
  "in doubt" and fenced the lane. Now a message is never called in doubt just because a turn runs
  long; only a real sign (the turn ended without it, OMP stopped, the session changed) does that.
  Nothing is sent while the session waits on a question to you, so a message never answers it.
- When you write to the lead again while it is still working on your last message, its one answer
  covers both: it is posted as the reply to your latest message, and the earlier one is marked done
  with no reminder about it.
- Lane alerts now reach you where you follow the lane: in its own thread, or in the room it
  started from when it has no thread. Your home room gets one only when the lane has neither, or
  when that post fails. `[lanes] owner_alerts` keeps its meaning: off, only urgent alerts reach
  you. A report, kickoff or recovery result that could not be posted in the thread is still told
  in your home room.
- Lane alerts read as one or two plain sentences in your `[hub] language`, like the hub's other
  notices: for example `lane-alerts: 확인 창의 답을 기다리고 있습니다.` Times, counters, the
  session and the reasons stay out of your copy; the lead still gets them.
- A question the lead records with no room or thread now goes to its request's room, or to the
  lane it names (`source: "lane:<key>"`): that lane's thread, else the room it started from. In a
  lead turn that lane events woke, OMP's questions and approval requests go to that lane's thread
  instead of the home channel. Home is used only when no room is known; an approval with no room
  is still denied. A lead turn started only by Cataly's own notices posts no text by itself, by
  design: the lead answers with its tool.
- After Claude refuses one message, the lead (or a lane) goes back to your configured model for
  its next turn. Before, OMP's fallback for a refusal stuck for good, so the lead stayed on the
  fallback model for a day although Claude was fine. A fallback because the model hit its usage or
  rate limit follows your OMP retry settings. The fallback notice distinguishes
  a return at the next turn from OMP-controlled recovery, the hub tells you
  when the configured model is back, and while a fallback lasts the panel and `cataly lead status`
  name your configured model first: `리드: 대기 · claude-opus-5-5 (대체 중: deepseek-v4.1-flash,
  Refusal (cyber))`.

### Timers

- Cataly can leave itself a timer: ask "remind me at 9 tomorrow to check the CI" and it sets one
  with its tool's `timer.set` (a note, and `at` as an instant with its offset or a delay such as
  `20m`, or `cron` with `zone` for a repeating one). When it comes due, the note comes back to
  Cataly as an urgent `timer.fired` event, waking it if it sleeps, and Cataly answers your
  message with a follow-up. `timers` lists them and `timer.cancel` removes one. Timers are kept
  in the store, so they survive a restart; one that came due while the hub was down fires once
  when it starts, saying how late it is. A timer naming your message keeps that message
  answerable past the usual seven days while the timer lasts.
  The event says the note is Cataly's own, not your word, and when it was set.
- Cataly's `answer` takes an optional `id`, only the one a timer's event names for that message:
  such an answer is a follow-up of its own, so the same text posts again for the timer's next
  occurrence and once for the same one.

### Stop words

- `[cataly] stop_words` (off by default), such as `["/stop", "멈춰"]`: send only one of them, on
  Discord, Telegram or Slack, and the turn under way stops at once instead of the message reaching
  anyone: in a work session's thread that work session's, elsewhere Cataly's. A reply says what
  was stopped, or that nothing was running. The conversation stays; only the current turn ends.
  It stops only a turn that was already running when you sent it, and only when it reaches
  Cataly within a minute of your sending it; otherwise it stops nothing and asks you to send it
  again.

### Discord

- Typing shows while the lead works on your message, renewed every 8 seconds, and stops when the
  turn ends, when the lead's session fails or stops, and after 30 minutes of one turn.
- Work sessions open in the work-session forum: the first watched forum that carries a status tag
  (`#cataly-work`, made by `cataly setup`). A work session opened from your message becomes a
  post there, starting with a link to your message; its status is the post's tag (진행 / 확인 필요
  / 끝남, or In progress / Needs you / Done), found by name in either language, and tags you added
  yourself stay.
- The ops panel's lanes line uses the same words as the tags (`레인: 진행 2 · 확인 필요 1`), taken
  from the stored work-session state.
- `[ops] banner` and `[ops] thumbnail` put your own PNG or JPEG images on the ops panel and its
  alerts instead of the embedded artwork (1024×341 banner, 512×512 thumbnail, up to 8 MiB each).
  A file that cannot be used falls back to the embedded image and is logged once; `cataly config
  check` names it. An image changed while the hub runs is uploaded to the panel already posted.
- `[discord] presence = "auto"` (default `"online"`, unchanged) makes the bot's presence follow
  Cataly, with its state as the custom status (`Cataly: 작업 중`): online while it runs, idle while
  it starts or sleeps, do not disturb while it is held or failed. A turn starting or ending shows
  within about 15 seconds; a change with no turn behind it (held, starting, asleep) can take up to
  about 45 seconds while the hub is otherwise quiet. Everyone who can see the bot sees the status.

### Voice

- Discord voice can run on Google's Gemini Live API (`[voice] provider = "gemini"`, default
  `"openai"`), set up with `cataly setup --voice on --voice-provider gemini`: `gemini-4-live`, the
  voice `Kore`, and `gemini-3.5-flash-lite` for the session summary, on a Gemini API key in
  `secrets/voice-key`. The speech model calls `read_status`, `leave_note`, `pass_to_cataly` and
  Google Search itself; there is no backend model. Gemini's token usage counts toward the
  spending cap at `live_prices` (audio and text apart, every turn's report added up, as Gemini
  bills), and each search query at `search_price`. A connection Gemini ends after about ten
  minutes is resumed on a new one without a break, and a sliding context window carries a call
  past Gemini's 15-minute session limit. A refused setup or key holds voice with Gemini's reason.
  `--voice-provider openai|gemini` on a later run switches the models, voice and prices and
  drops the other provider's keys; `cataly voice status` names the provider.
- Discord voice works through Vercel AI Gateway and other gateways that serve GPT-Live (#476):
  the OpenAI model keys take `provider/model` names (`openai/gpt-live-1`), and
  `[voice] delegation = "client"` (default `"responses"`) has voice run `backend_model` itself
  through the gateway's `/v1/responses` when GPT-Live announces a delegation, with the same tools
  and caps, then hands the answer back for GPT-Live to say. Set `api_base` to the gateway and put
  its key in the key file.

### Workers on the ops panel

- A worker no lane keeps connected is checked every 10 minutes (`[workers.<name>] check`, jittered,
  one at a time): the hub connects, reads its Cataly, protocol, OS and OMP versions and its load,
  free memory and disk, and closes the connection again. A lane's connection is never checked over
  a second one. The panel shows such a worker as "쉬는 중 (연결 가능)" with its figures, its details
  show when it was last checked, and pressing its details button checks it at once.
- A worker whose connection ends while nothing runs on it stays idle instead of turning offline; a
  worker is offline only when its connection or check failed, or its connection dropped under a lane.

### Workers

- `work.open` takes `workspace: "empty"` with a named `worker` (and no `cwd` or `worktree`)
  for a work session that needs no repository. It runs in `<worker root>/lanes/<key>/work` with
  the worker's OMP setup, and its proof commands run in that directory on the worker. The directory,
  its files and the session are kept after close, and reopening resumes them there. The worker's
  state filesystem needs user extended attributes. With `workspace` omitted, a work session on a
  worker still uses a worktree at a pushed commit.

### Setup

- `cataly setup` now creates `#cataly`, `#cataly-ops` and the forum `#cataly-work` inside a
  `Cataly` category (#278). The category is made once and found by its name on every later run.
  Channels that already exist stay where they are: setup moves nothing, renames nothing, and makes
  no category when there is no channel to create. When Discord refuses the forum, setup says so and
  carries on. A channel you deleted is made again in the category its partner channel sits in, so a
  category you renamed is kept and not doubled by a new `Cataly`. When the bot may not create
  channels in that category, setup stops, names the category and says where to grant Manage
  Channels.
- A work session opens in `#cataly-work` only when that forum shows it to exactly who sees the
  message it started from: the same server and the same channel permission overwrites. From a
  channel whose permission overwrites differ from the forum's (a private channel, say), a DM, or
  when the forum is gone or lacks one of its three status tags, the thread opens beside the
  message. When only the forum is missing, setup makes it beside your home channel, so a server
  with two categories named like Cataly's still sets up.
- The npm packages name [cataly.dev](https://cataly.dev/) as their homepage, and every README links
  to it.

### The owner's word now does it

- The new `persona.set` op of Cataly's tool sets Cataly's name and a few lines of personality
  from chat (#278). It runs only on the owner's own message, once per message. The name must be a
  word of that message and the personality text whole sentences or whole lines of it, copied word
  for word (a fragment such as the part after a comma is refused, since it can mean the opposite),
  so Cataly adds nothing of its own, and its answer shows you the saved words. Both go into one marked block of the `[cataly] instructions`
  file, so no new setting exists: the rest of the file stays as you wrote it, and without
  `instructions` the first `persona.set` makes `lead-instructions.md` in the state directory and
  points the key at it through the same config writer `cataly setup` uses. They reach Cataly
  when its session next starts.
- The new `avatar.set` op of Cataly's tool sets the bot's avatar and the application's icon from
  an image the owner attached to his own Discord message (#278). Cataly names no address: the
  hub reads that message from Discord, accepts it only as the owner's own, and downloads the one
  JPEG, PNG or GIF attachment only from Discord's CDN. The address of the first request and of
  every redirect is checked, and the whole operation has one deadline (90 s) that cancels the
  download. A change Discord may have made but did not confirm is told as uncertain, with no
  advice to repeat it. The image is recorded in `discord-profile.json` as the owner's choice, so
  `cataly setup` keeps it.
- Looser rules (owner decision of 2026-12-07). Cataly, work sessions and their subagents may
  clean up what they made themselves for the task (scratch files, build output, their own
  branches and worktrees once merged or dropped); anything else still needs your word. One
  message of yours to merge, deploy or post covers every target it names or that meets a
  condition it sets ("merge these when CI is green"), never more. Cataly follows and unfollows
  the PRs it opens or works on by itself (`pr.follow`/`pr.unfollow` no longer need your message),
  so their feedback and checks reach you. Someone else's question that reaches Cataly (a Slack
  member you allowed) may be answered with what is not your private matter; Cataly still acts
  for no one but you.

### Gemini through the Antigravity CLI (optional)

- `docs/gemini/` holds an OMP reviewer agent (`reviewer-gemini`), an OMP skill (`gemini-task`) and
  the script they call (`agy-run`), for owners with a Google AI Pro or Ultra plan. Each call hands
  one whole job to the unmodified Antigravity CLI in headless mode (`agy -p`) and takes back only
  its result, which the Antigravity terms allow; agy is never used as a model behind OMP's own
  loop. Reviews default to Gemini 4 Carbon and move to Gemini 4 Neon only when Carbon cannot be
  used; tasks default to Gemini 4 Neon. Reviews run in a throwaway clone of the repository. Every
  run keeps shell commands inside agy's terminal sandbox, turns off AI credit spending and denies
  publishing commands; on Linux with bubblewrap, agy runs inside it, which also lets agy's sandbox
  work where AppArmor restricts user namespaces. Nothing in Cataly changes; see
  `docs/gemini/README.md` to install the files.

### Prompts and front page

- The lead's and lanes' guidance is shorter. Rules the hub already enforces (who may speak to
  you, pausing, look-only lanes, saved resets) and rules OMP already follows are gone from it; the
  spending and quota rule is one line. A lane's guidance is now only how to use its tool, eval
  approvals, and the owner's-word and quota rules. Messenger setup is explained by `cataly setup`
  and `docs/config.md` only.
- The README and its diagrams are written anew: what Cataly gives you, how it fits together, and
  what it does not do.

### Performance

- Confirming that a running session took a written batch looks for the batch's marker in its
  session file without also proving the marker absent, which read and parsed the whole file; the
  full search runs once that process is gone, when absence decides. The marker scan also uses the
  standard library's substring search. On a 45.8 MB lead transcript a check while the marker is
  not there yet takes 268 → 41–46 ms of CPU, one that finds it near the end 46 → 8 ms (checks repeat
  every 5 s, and shortly after each user message, until the batch is confirmed); a full search for
  a session that is gone 268 → 94 ms.
- A work session's turn start and end no longer rewrite its record when nothing in it changed:
  with the fake OMP, a message to a running work session took 6 store commits (each a durable
  `fsync`), now 2; its record was rewritten 4 times unchanged, now not at all.
- The work-session pass (every minute and on every work-session change) finds the lane that
  keeps a startup receipt through the existing handle index instead of reading every lane record
  once per receipt, which grew with the square of the hub's history. On a copy of a hub with 42
  lanes and 24 receipts: 1,200 → 623 store pages read and 5.0 → 0.3 ms of SQLite CPU a pass.
- The work-session pass (every minute and on every work-session change) looks for lanes to bring
  back after a worker drop among open lanes only, instead of reading and parsing every lane ever
  opened: on a copy of a hub with 42 lanes, 3 open, 233 KB → 14 KB of records a pass.
- A Discord answer other than a 429 is no longer parsed a second time to look for the global rate
  limit flag: one parse less for every REST answer, about 0.55 ms of CPU for a 100-message history
  page (catch-up reads at least one per room).
- Each headless session asks OMP for the events it acts on only (`set_event_filter`), so OMP no
  longer sends the streamed `message_update` and `tool_execution_update` frames, each repeating
  the message or output so far, which the hub read, parsed (about 5 ms of CPU per MB) and dropped.
  One answer of 2,000 characters in 8 deltas on stock OMP 19.1.1: 28 frames and 37,641 bytes on the
  pipe → 12 frames and 6,892 bytes. An OMP that refuses the command keeps sending everything.

### Removed

- Named slots: `cataly slot`, its queue, the `lane.slots` op and `[coord.slots]` (accepted and
  ignored with a warning).
- `cataly transcribe` and `[transcribe]` (accepted and ignored with a warning).
- The Slack member role and `--slack-role`; `[slack] role` is accepted and ignored with a warning.
- The pressure job's load alert, ready and busy notices and session maximum: `pressure.alert`,
  `pressure.clear`, `pressure.ready` and `pressure.busy` are no longer emitted, and their templates,
  `alert_load`, `ready_load` and `max_sessions` are accepted and ignored with a warning. A low host
  is told as `host.low` and `host.cleared` by the `health` job's `host` check, or by the pressure
  job when no `health` job is enabled.
- Any key under `[coord.planner]` other than `notes_hour` and `queue_expiry` is accepted and
  ignored with a warning, whatever its name.
- Per-lane ceilings (`ceiling_minutes`, `ceiling_tokens`, `ceiling_cost`), the `lane.ceiling` op,
  lane priority, launch previews, close lessons, `[lanes.identities]` and the `pr_policy`
  completion check. Retired settings are accepted and ignored with a warning; a lane record keeps
  the old fields for one version. A launch 0.2.10 queued with a `pr_policy` check is held as
  refused with the reason, and the lead is told once to queue it again with a command check.
- The memory and disk hold on session starts and `[lanes] max`; `[sessions] cap` is the one start
  limit. `[lanes] start_budget` is ignored; lanes use the lead's start timing.

## Older releases

0.2.0 to 0.2.10 are in [`docs/changelog/0.2.0-0.2.10.md`](docs/changelog/0.2.0-0.2.10.md), and 0.1 in
[`docs/changelog/0.1.md`](docs/changelog/0.1.md).

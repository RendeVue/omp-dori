# Changelog

## Unreleased

### Fixes

- While the lead had a background job running (such as an `async` bash job waiting until
  midnight), its answers reached Discord or Telegram only when the next message arrived, and
  `cataly lead status` showed `working` the whole time. OMP ends such a turn with a non-terminal
  `agent_end` (`awaitingAsyncWork`) and settles only when the job ends; the relay now posts the
  turn's answer at once, and a later turn the job starts is posted as before.

## 0.2.10 (2026-11-30)

### Upgrade notes

- The store gains two indexes (schema 15). They are additive: after a rollback, 0.2.9 and 0.2.8
  still open the store.
- Workers are updated by `cataly update` from this version on. The update from 0.2.9 itself runs
  0.2.9's `cataly update`, which does not do that yet: once you are on 0.2.10, run
  `cataly worker update` once.
- A lead whose transcript already names a temporary directory such as `/tmp` needs one
  `cataly lead start --fresh` after updating (#422).
- OMP 19.3.0 is now the newest tested release. 19.1.1 is still the minimum.

### CI

- CI now follows each new OMP release. After the nightly run on main, a release newer than the
  newest tested one (`TESTED`) that passed the contract suite on all four targets gets a pull
  request that marks it tested, so `cataly health` stops calling it untested. One that failed on
  any target gets the issue "OMP vX.Y.Z breaks the contract suite", with the failing tests,
  targets, run link and log excerpts. An open pull request or issue for that release is updated,
  never duplicated. All targets of one run now test the same latest OMP release.

### Workers

- `cataly update` now updates your other PCs too. Once the new hub is up, it has each enrolled
  worker run its own `cataly update` for exactly the hub's release, one at a time, and the command
  ends with each worker's result. A worker running a lane keeps its turn: the update is installed
  and applies once the worker is idle. A worker on another protocol, or installed with npm or Bun,
  is named with the command to run there. A worker is never updated past the hub. The new
  `cataly worker update [name]` does the same on demand.
- The ops panel shows each worker's Cataly version, with a "자세히" button beside it: state and
  reason, version, a pending update, the last update result, protocols, OS, OMP, lanes, last seen,
  repositories and Tailscale. Workers past the first four are picked from a list.

### Fixes

- A headless lead or lane showed `unknown` for its whole turn, so a message sent mid-turn waited
  for the turn to end, steering was refused, and `cataly lead stop` and update did not see it as
  busy. The session now reads its state back when a turn starts and shows `working` (#334).
- On macOS, `cataly service refresh` (which update runs) no longer leaves the hub's launchd agent
  removed when launchd refuses the rewritten one: the previous agent is put back and loaded, and
  the error says so. If that fails too, the error gives the command that loads it (#408).
- A lead or lane started in the home directory now resumes its own session; OMP had moved it to
  a temporary directory, so the resume check refused it (#422). A lead whose transcript already
  names a temporary directory needs one `cataly lead start --fresh`.
- Telegram now shows the lead's markdown as formatting (bold, italic, code, code blocks, links)
  instead of raw asterisks and backticks, in answers and in posts. A long message is split without
  breaking its formatting, and a part Telegram refuses to format is sent again as plain text, so
  nothing is lost (#421).
- `cataly setup` made new `#cataly` and `#cataly-ops` channels when the ones in the config had been
  renamed, and moved the lead and the ops panel there, leaving the old channels and their history
  behind. It now keeps the channels the config names by their IDs, whatever their names. It makes
  one again only when Discord says it was deleted, and says so; when Discord cannot be read, setup
  stops and changes nothing (#418).
- A lead held for its model (or a session with its goal paused) no longer gets a new wake
  recorded and dropped over and over, which could add thousands of database rows a minute until
  the hold was lifted. Its messages now wait without any retry, and go as soon as it can take them
  again, for example after `cataly lead accept-model` (#409).

### Removed

- A quota job's old `hold` line is still accepted and `cataly config check` still warns about it,
  but the hub no longer deletes the line at start and `cataly health` no longer lists it (#303).

### Performance

- The shell veto, model checks and session hellos find their lane through a new store index
  instead of reading and parsing every lane ever opened, so they no longer slow down as lane
  history grows: with 10,000 lanes, 350–680 ms → under 2 ms a lookup (debug build) (#306). The
  index is added on upgrade; a rollback to 0.2.8 still opens the store.
- A delivery round no longer loads every queued owner message (up to 256 MiB a relay) before it
  starts: it reads the queue's order, then each message when its turn comes, so a held room's
  backlog stays on disk and the round holds one message at a time. Checking whether anything is
  queued no longer reads the messages either. A message that left the queue while the round ran
  is no longer handed off (#306).
- A session's status no longer copies the text of its last 40 output entries each time it
  changes: status updates share one list of them until new output arrives, and even then the
  entries' text is shared, not copied. With 40 full entries, 22.9 µs → 43 ns a status update
  (debug build). `status` and the lane read show the same entries (#306).

## 0.2.9 (2026-11-29)

### Upgrade notes

- `cataly setup --service off` now writes `[setup] service = false`, so a later plain
  `cataly setup` leaves the service off until `--service on` or `cataly service enable` (#346).
  A 0.2.8 or older hub refuses a config with this key: before you roll back, delete the line.
- `[lead] lane_threads` is new (#318). A 0.2.8 or older hub refuses a config with this key: before
  you roll back, delete the line.
- `[lead] answers` is new (#407). A 0.2.8 or older hub refuses a config with this key: before you
  roll back, delete the line.
- New setting `[lanes] owner_alerts`. A 0.2.8 or older hub refuses a config with this key: before
  you roll back, delete the line.
- Stopping the hub's systemd user service now stops the hub alone first (`KillMode=mixed`, as
  launchd already did). The hub closes the lead, lanes, jobs and stream jobs itself; whatever is
  left once it exits is killed. Before, they all got the signal at once and could end before the
  hub knew it was stopping. `cataly update` and `cataly rollback` rewrite the unit before they
  start the hub. After `cataly update --no-restart`, or a switch through install.sh or npm, run
  `cataly service refresh` once.
- Settings of removed features are accepted and ignored: `[lanes.shell]`, `coord.board`,
  `[[coord.publish]]`, `[coord.review]`, `[coord.events]` and the planner's `enabled`,
  `interval`, `max_open`, `max_starts`, `import_label` and `decision_label`. `cataly config check`
  warns once for each ("belongs to a removed feature: it is ignored and can be deleted"); the
  config still passes. `[coord.planner] notes_hour` keeps working.
- A stream job's over-long line no longer shows the saved file's path in the event line. The
  event names the file as its body instead: `(body in …)` in the line, `body:` in
  `cataly events`. Anything that read the path from the line must read the body. The file is now
  removed with its event when store maintenance drops it (after 7 days, keeping the latest
  1,000 events); before, these files were never removed.
- `[lanes.oversight] enabled = false` now turns off only the reminders, the stall alert and the
  stuck alert. It also used to stop lanes closing after the objection window, dialog notices, cost
  and time ceilings, delivery of held messages and progress posts to the thread; those now run.
- Cron jobs with a step in a day field, like `0 0 */2 * *` or `0 0 * * */2`, ran every day; they
  now run only on the stepped days. The two day fields combine as in standard cron: when either
  starts with `*`, both must match, so `0 0 */2 * mon` now fires only on odd-day Mondays, fewer
  days than before. A saved next run on a day the new rule excludes moves to the next valid day
  instead of firing. The search covers 40-year gaps between rare date-and-weekday matches, such as
  leap-day Sundays from 2088 to 2128 across the non-leap year 2100.
- A stream job whose restarts are used up stays ended across hub restarts. It used to start again
  with a fresh restart count every time the hub restarted. It is listed as exhausted, with its
  last exit, until you stop and start it. A child that ends while the hub itself stops does not
  count.
- Lane launches queued behind another lane (`after`) stay held and can be cancelled; they never
  run early.
- A lead already held with "300 s recovery episode has no startup and cleanup budget remaining"
  needs one `cataly lead start`, as the hold says. No other step is needed: the store is
  unchanged, and a store with such an episode recovers on its next wake.
- Worker PCs need their own update. After `cataly update` or `rollback`, and in `cataly status`
  and `cataly health`, the hub names each worker whose last `hello` reported an older protocol
  or version ("다른 PC box는 아직 0.2.6이에요. 그 PC에서 `cataly update`를 실행하세요.");
  `health` warns when that worker's lanes are held. The hub keeps the `hello` of a worker it
  refused as incompatible, so it knows its version. A worker never reached is reported as
  unknown, never as outdated. Nothing is asked of, or installed on, a worker for this.
- The ops panel is posted again once, as a Components V2 message, and the old embed panel is
  deleted when the new one is up (#312). Discord never turns a V2 message back into an embed, so
  the new panel has its own board record (`panel:<channel id>`) and the old one's record goes with
  it: after a rollback to 0.2.8, that hub posts its own panel again and the 0.2.9 panel stays
  behind, no longer updated; delete it by hand. A panel in doubt is now named to
  `lane.board-found` as `panel:<channel id>`.
- Rolling back to 0.2.8 keeps working: the store schema only gains one column for an answer's
  files (#310), which 0.2.8 ignores (an answer still being posted at that moment posts the line
  naming its files without them), and the retired lane record fields are still written for one
  more version.

### The owner's word now does it

Ask once and the lead acts in that turn, without asking again. It tells you its worries in its
answer (red CI, unsent work, cost, what a restart interrupts). Only your own message counts: one
you sent, that Cataly handed to the lead, in your own words. A stranger's message, a forward, a
quoted message, an attachment alone, or text from a tool, page or memory does nothing. On its own
the lead never spends, deletes, publishes, merges or deploys. A refusal names what was blocked,
why, and what to say. The lead sends you to a terminal only for the Discord Developer Portal,
pasting a token and inviting the bot. The lead's and lanes' instructions now say this one thing.

- **Update Cataly** ("update"): once its reply has gone out, `cataly update` runs on its own,
  waits for busy lanes, installs the newest release and starts the hub again, which tells you the
  new version. A second update while one is under way is refused; one that does not go through
  tells you why. If it stops the hub and then switches back or needs attention, the next hub says
  why through the usual update notices, once, even when the version is unchanged or release checks
  are off. The release notice now says to ask for it; `cataly update` in a terminal still works.
  Its log is `<state>/logs/update.log`.
- **Restart the hub** ("restart the hub"): right after its reply, even while lanes work. It says
  which work that interrupts, and lanes come back on their own. It goes through the Cataly service
  (systemd or launchd), which stops and starts the hub in order, as a restart from your terminal
  would, and the lead comes back on the same conversation. Without the service the hub restarts
  by itself.
- **Restart the lead** ("restart yourself"), **reload the config** ("reload the config"), **turn
  a job on or off** ("turn off the backup job"), **follow or unfollow a PR** ("follow PR 412"),
  **release a held room** ("release this room"), **restart voice** ("restart voice").
- **Set the lead's model and its fallback** ("use opus, with sonnet as the fallback").
- **Add a worker** ("add my laptop as a worker").
- **Use a saved usage reset** ("use a usage reset"): `omp usage reset`, at most once per message.
  The lead never spends one by itself.
- **Show a secret as is** ("show it as is"): the lead masks secrets in replies; this sends the
  unmasked text to you alone in a Discord direct message, never in a shared room.
- **Show files** ("show me the mockup", #310): the lead's answer attaches files from its working
  folder or an open lane's, on Discord, right after its text: up to 10, 24 MiB together, posted
  once like the answer. Hidden, secret-named and dependency folders, other file kinds and text
  holding a secret are refused. Lanes attach their own files (screenshots, mockups) to their
  reports in their Discord thread.
- **Create your owner notes**, and **let the lead pick** ("you decide"): it chooses for an open
  question and records that you said so.
- **Lane overrides**: close a lane despite unsent work or failed checks ("close it, I merged it
  myself"); open one past the lane count or a pressure hold ("open it anyway"); restart a live
  lane now ("restart that lane"); raise or remove its cost ceiling with `lane.ceiling` ("raise its
  ceiling to $20"), after which its conversation reopens with the new OMP cap. Work stays safe:
  the new cap and the restart are saved before the old process stops, and its worktree, session
  and spending limits hold. Without your word each limit holds as before. A clean local-only
  repository no longer blocks closing just because it has no remote.
- Voice requests for these are answered through the lead's own tool instead of a blocked shell
  command.
- Fewer refusals for small things: work you ask for during onboarding (lanes, questions, jobs)
  runs, and onboarding only keeps the lead from reading a tool's data before you allow it. The
  lead can ask a question without options and take your free answer. A lane's claim with a local
  path in its evidence masks the path instead of being refused; a lane whose goal OMP refuses
  starts anyway with a warning; answers to a lane's dialog over 64 KiB are accepted.
- The lead and lanes can run `cataly` commands in their shell, such as
  `cataly slot build -- cargo test` and `cataly health`; a session's owner-only commands are still
  refused. Shell rule 0 now refuses only spending a saved usage reset (`omp usage reset`, or
  turning on auto-redeem with `omp config set`), and only where the line really runs it: a `grep`,
  a commit message, `find` or an `if` that merely mentions it passes. Its refusal says why and
  what to tell the owner.

### Options

- `[lead] lane_threads = "lead"` (#318): your messages in a lane's Discord thread go to the lead
  like any other message, with a line naming the lane, instead of straight to the lane. The lead
  answers you there, the reply is owed like any other, and it passes the lane its part with
  `lane.send`, so a lane busy with a long task no longer leaves you unanswered until its turn
  ends. Two lanes claiming one thread no longer hold the message in this mode; the lead is told
  both. Replies and presses answering the lead's questions go to the lead as before. The default,
  `"lane"`, keeps today's routing.
- `[lead] answers = "tool"` (#407): the lead posts its answers itself. Cataly then posts no turn
  text on its own; each message handed to the lead says to answer it with `cataly_lead` op
  `answer`, which posts it like an automatic answer (masked, split, once only, into the thread
  started from your message or a room the lead names) and settles the owed reply. The same answer
  again posts nothing new; later calls add follow-ups where the answer went, also after a restart.
  A late answer still settles a message let go, and a message in doubt can still be answered.
  Reminders and the stop notice name the op. A change applies from your next message. The op also
  works with the default, `"final"`, which keeps posting the turn's final message. Discord,
  Telegram and Slack (on Slack only where your message is). Known limit: an approval the lead's
  run asks for after it has answered your message goes to an earlier message still unanswered, or
  is refused when there is none.
- `[lanes] owner_alerts` (default `true`) chooses whether every lane alert also posts to your home
  room. With `false` only urgent ones do (held starts and turns, reached ceilings, waiting dialogs,
  deliveries in doubt, stalls); the rest reach only the lead, which decides what to pass on.

### Removed

Nobody used these; the core (your message, the lead, its result, your approval) does not need
them.

- Lane shell deny/allow patterns and one-attempt grants. OMP's own permissions and the built-in
  spending rule stay. Shell checks no longer fail just because a lane is busy.
- Lane launches after another lane (`after`). Waits for an offline worker still start when the
  worker returns.
- The separate lane board posted to chat rooms. The ops panel, lane status reads and voice reports
  stay.
- Published files (`lane.publish`, `lane.files`) and learned rules (`lane.rule-*`). The lead
  shares files as you ask, and OMP's memory keeps lessons. A worktree that holds a file published
  earlier is still kept when its lane closes, so its public link keeps working; the check now
  resolves a worktree opened through a symlink and keeps it when the path cannot be resolved.
- The hourly planner and work items (`lane.item-*`, `lane.plan*`). It woke every hour and never had
  work to do; the lead plans with you instead.
- The paid PR review (`lane.review`), the merge check (`lane.merge`) and lane event commands. When
  you tell the lead to merge, it merges with `gh` as OMP does and tells you about red CI or a
  missing review in its answer.
- Fixes made earlier in this release to those features went with them: the board's path and link
  cleaning, the review's 5-second bridge timeout, the planner's reuse of a finished lane key, and
  the merge check's paging of check runs.

### Fixes

#### Lead

- A quota-blocked lead stays blocked after its sleep or a restart. The block was kept only in the
  running session, so after a sleep or restart hub notes and other automatic input reached the
  model again without your decision. It is now stored; only your messages reach the lead until one
  of its turns completes.
- A lead held after too many crashes stays held across hub restarts and updates, even with
  autostart. Only an explicit `lead start` clears the hold and resumes its conversation.
- Lanes could fill the session cap while the lead slept or was stopped, so the lead then ran past
  the cap. The lead's slot is now reserved while `[lead]` is configured; the cap never refuses a
  lead start or wake.
- A lead whose hold was lifted without `cataly lead start` (as 0.2.8's repair of the false
  "ambiguous lead binding history" does) could be held again by the first message that woke it,
  with nothing tried: the wake reused a recovery episode an earlier start had left open. A start,
  wake or restart now continues an episode only while its 300-second window is open; otherwise it
  begins a fresh one, resumes the conversation and delivers the message. A held or cancelled
  episode still waits for you. Lanes follow the same rule; a reopen fenced for its model ends its
  episode, so a later exit gets a fresh retry window.
- A refused resume no longer uses up the 300-second recovery window. The wake used to open the
  window, check the conversation again, and retry every 30 s after a refusal, until the lead was
  held after 211 s with nothing tried. The conversation is now checked once, before the window
  opens, and a refusal holds with its real reason.
- Hold texts (the hold notice, the update result, `cataly lead status`, `cataly health`), the
  last-attempt line of `cataly lead status` and the model-unverified notice no longer quote
  internal reasons. Each says in plain words, in `[hub] language`, what happened and what to do;
  the raw reason stays in the log and in `--json`.
- The lead's answer is no longer lost when its turn runs past 30 minutes (subagents, long tool
  calls), nor is a message waiting behind such a turn. While the lead's turn runs or waits on a
  dialog, a message keeps waiting for its answer. A message is given up only once it and the end
  of the lead's last turn are both 30 minutes old, also across intake and hub restarts. A lead
  that faulted, or whose goal is blocked by its budget, keeps nothing waiting. Discord, Telegram
  and Slack alike.
- The lead's answer no longer lands in the lane thread made from your message, ahead of the
  kickoff, when the lane's record is saved at that moment. Open lanes are now read in the order
  `lane.open` writes them, so the answer stays in the channel.
- An approval the lead raised while your message was being handed to a lane in its thread could
  reply to the lane message; typing and answer bookkeeping also counted lane messages. Only
  messages handed to the lead now wait for the lead's answer.
- Request notes over 16 KiB are refused instead of silently cut while reporting success; automatic
  question notes are skipped when the notes are full. Open request and question lists no longer
  stop at 200 items, and recovery summaries count every omitted item in "and N more".
- Resuming another session in a Tern lead could keep the lead's tools. The bridge now checks the
  destination's identity, revokes unrelated sessions' tools and role, and restores terminal control
  on returning to a known session. New sessions, forks and branch/btw continuations keep their role
  and save their new identity; lost continuation replies are replayed on reconnect; returning lanes
  reconnect by their session marker. Transcript aliases, copies with a new path and OMP transcript
  moves that link back to the stored path are recognized.
- A session whose first bridge hello timed out or lost its connection could stay disconnected for
  good. It now retries with backoff, keeping its launch identity until the hub answers. An
  explicit refusal leaves it inert, and so does a refused reconnect (a session the hub no longer
  knows), instead of retrying for the life of the process; a reconnect that times out or loses its
  connection still retries.
- Korean or other multi-byte text could reach the OMP extension with U+FFFD in it when a character
  was split between two socket reads. The extension now decodes across reads.

#### Delivery and relays

- The hub no longer stops with "store: database is locked" when something else touches its
  database for a moment: its own readers, a checkpoint, or you reading it with `sqlite3`. It
  waits up to 5 seconds for the lock, as SQLite expects; a lock held longer still stops it.
- Stopping the hub no longer starts new Discord, Telegram or Slack posts. A post already under
  way finishes, and the rest of an answer goes out after the next start, instead of being cut off
  by the exit and left "may already be posted".
- A background job's result that arrived after the lead's answer was posted could be lost when the
  lead's turn for it was still being written. Cataly now waits for that turn and posts the result
  after the answer, also after a restart.
- A message to a busy lead or lane (a long tool call, a subagent, a dialog) is no longer in doubt
  after 30 s. While the session works the delivery waits; the 30 s count once it is idle, and a
  session busy for 6 hours without the entry still ends in doubt. Lanes check an unconfirmed
  message every 5 s, as the lead does; idle lanes are not polled.
- A message in doubt no longer holds its Discord, Telegram or Slack room. The room's next messages
  go on, and the lead is told once which message it was (with its text when the transcript could
  not be searched). Rooms held that way are released when the hub starts. A hand-off that
  definitely failed (two lanes claim the thread, the lane is closing, the message changed) still
  holds the room, and `release` gives up only such hand-offs.
- A message in doubt is now written once more, under the same ID into the same conversation,
  before it is given up: it may arrive twice, but is no longer lost. A write OMP never answered is
  checked the same way. The resend is recorded first, so a hub stop never sends it a third time.
- Two inbox flushes at once (a turn end and a new message) could both write or resend the same
  messages. A lane's inbox now takes one flush at a time, as the lead's does.
- An inbox could get stuck retrying a batch over 256 KiB. Batches now count their envelope in that
  limit, and an older oversized message fails alone instead of blocking later ones.
- Relay answers are no longer lost when more than 8 MiB of transcript follows their request. The
  reader searches beyond the tail and remembers where it looked.
- Relay answers and later turns are masked for credential-shaped strings before they are stored,
  so retries stay masked too.
- Owner messages with no answer on Telegram and Slack now get the reminder and keep the lead from
  stopping or sleeping, as on Discord; the reminder names the message's relay.
- Telegram or Slack intake restarts (a config change, `release`, `reset`) left the old poller or
  socket running: Telegram got two long polls and Slack kept admitting senders removed from
  `allow`. The old source is now stopped first. Slack finishes an envelope it already read and
  gives its acknowledgement up to 500 ms before closing a stalled connection.
- Telegram could lose an owner message when its arrival queue was full or a store write failed. It
  now stops that batch, keeps the offset and retries after a minute.
- Slack no longer acknowledges messages it could not queue (queue full, write failed, admission
  timed out), so Slack redelivers them. An older redelivery is still admitted; a message already
  handed off is not admitted twice; a hand-off given up by a room release is not queued again.
- Slow Slack catch-up reads no longer delay Socket Mode acknowledgements. Live messages are queued
  durably meanwhile; a permanently unreadable room is held without delaying the others.
- Slack: a long answer to a request at the top of a channel, and the lead's later turns, now go
  into the request's thread instead of partly at the channel's top level.

#### Discord

- Discord could skip your message after a restart, reconnect or queue overflow when a newer message
  from someone else or a bot arrived during catch-up. Ignored live messages no longer move the
  room's read position until its history has been read, overflowed rooms recover even if the
  thread leaves the active list, and your newer messages wait for history.
- An open confirmation or choice question no longer swallows an ordinary message: a plain message
  (not a reply to the card) that does not answer it reaches the lead as a new request. A plain valid
  answer (`1`, `yes`, a choice label, or free text where allowed) still answers, and a reply to the
  card that does not parse still gets a correction.
- Form options with an explicit empty value keep that value instead of sending their label to OMP.
- Disabled select options are left out of form choices, defaults and answers; OMP refused them.
- A form with an optional radio group or select left unanswered was refused and posted again. The
  unselected field is now left out of the answer, as OMP does.
- Questions could show credential-shaped strings in their text and choice labels. They are now
  masked, including waiting notices, approval reasons and details, the approval card's command
  block and closing edits; answers and the command that runs keep the original values.
- With an interactions endpoint URL set, remote approvals posted without working buttons and waited
  forever. They are now denied before posting; ordinary questions still accept text replies.
- A question could still take its recommended answer on the old timer after intake restarted.
  Removing the card or ending intake now cancels the timer; a restarted intake uses the new time.
- The ops panel is redesigned as a Discord Components V2 message (#312, @tknmaxxer). The banner
  sits at the top of a container whose accent colour shows the state, under a large headline such
  as "🟢 All fine"; when it is not green, the reasons follow on the line below. Host, lead and
  lanes, usage, jobs and recent events each get their own titled part between dividers, the usage
  details button sits next to the usage, Refresh is the highlighted button, the unmute button is
  green while alerts are muted, and the version moves to a small last line. The usage details
  reply uses the same layout. Alerts stay embeds.

#### Lanes

- A lane thread made from your message in a watched thread asked Discord for a thread inside a
  thread, which Discord refuses. The new thread now sits beside it in the thread's watched parent:
  a forum or media channel gets a post whose first message is the title, an announcement channel
  an announcement thread, and a forum that requires a tag on every post is refused before anything
  is sent.
- Closing a lane could remove a worktree another open lane on the same machine used. It is now kept
  when another lane works or has registered a path inside it (symlinks resolved), and the close
  receipt names that lane. Concurrent registration is checked and stored before it reports success.
- A lane closing on a thread another open lane still uses now leaves the thread alone; it used to
  rename it `[done]` and could archive it. The last lane on the thread marks it done.
- A lane open busy setting up (a `git worktree add`, or preparing a worktree on a worker) held up
  every other lane's open. Opens now run side by side; only removing a worktree waits for them.
- A lane could cite a build or test OMP had moved to the background after 60 s, and the
  still-running call counted as evidence. It is now refused until OMP reports the job finished;
  a finished job counts with its final result, and a failed or cancelled one stays refused.
- Repeating a recorded lane step could fail when its evidence file was gone. Identical steps now
  return unchanged. A step with new evidence starts a new progress round, so a lane moving on only
  through steps is reminded and alerted again when it stalls.
- Retrying a steering message with the same caller ID no longer steers twice; the same ID with
  other text is refused. The receipt is stored before sending, so a crash blocks further messages
  until released, and release never resends the original.
- A lane's pull-request policy check could pass after reading only the first 100 commits or files.
  It now reads every page within one 120-second deadline, refuses incomplete lists, and refuses
  pull requests with over 3,000 files or over 250 commits (GitHub lists only the first 250).
- A slot waiter started without `--timeout` waits until granted or cancelled. It gave up after an
  hour with no change in its queue place, so a heavy job held for over an hour failed every
  command queued behind it.
- A slot request granted while the hub was still writing its queue place now runs at once instead
  of waiting for some other slot event or its timeout. A request for a free slot could hit this.
- macOS: free memory and load are read from the kernel instead of running `sysctl`, which could
  miss its two-second limit on a busy Mac and hold lane starts.

#### Jobs

- Stream jobs: output without line ends (a `\r` progress bar, binary data) no longer grows the
  hub's memory. Past 64 KiB the line goes to its private file as it arrives (at most its first
  4 MiB), synced before the event reports it saved. CRLF endings do not count and are not saved.
- A backup interrupted after committing could leave that commit local forever. An unchanged tick
  now pushes commits missing from the configured backup remote and branch, without needing a
  branch upstream; a missing remote-tracking ref also triggers a push, and a repository with no
  commit is left alone.
- Cron and one-shot command jobs could run 60 s or more late after waiting for a command slot.
  They now recheck the time after the wait and count the run as skipped; a skipped one-shot stays
  consumed and on hold. Manual dry runs still wait and run fully.
- More than 256 job-event destinations at once could leave the rest waiting for another event. The
  router now drains every page, keeping its concurrency limit, and a restart keeps queued ones.
- Large event bodies could make `events` fail with "bad reply". Pages now fit the control-socket
  limit, keep the newest events, and print an `--after` cursor for the rest.
- Owner regular expressions and stream filters accept common patterns such as `\d+`, `\w` and
  `(?i)secret`; the reduced regex build rejected them.
- Each owner-job tick saves its events, state and next run time in one commit. A crash before it
  rechecks the job; a crash after it keeps the saved next run time.
- GitHub checks no longer fetch a PR again when it was closed and still is in this check's list.
  Reopened PRs and open PRs outside the list are still checked.

#### Workers

- Adding a worker at an IPv6 address no longer fails when saving its config; the brackets are kept
  for validation and SSH.
- Removing a worker keeps the SSH host-key pin while another worker uses the same host and port
  (any letter case); the last one's removal drops every case variant. Enrolling replaces case
  variants instead of adding duplicates.
- Cancelling a worker request no longer keeps its SSH connection busy forever. A cancelled lane
  start closes its unclaimed OMP channel, even one that arrives later.
- A worker lane's report or step with `files` read them on the hub: a file only on the worker was
  missing, and a hub file at the same path was recorded instead. They are now read on the worker
  (at most 8 MiB each).
- After a worker reconnect, an earlier OMP that ended just as the hub asked about it could be
  reported as unknown ("No such process"), which held its lane. It is now reported as ended, so the
  hub reconciles it. The hub's own lead recovery uses the same check.

#### Voice

- Voice builds use curve25519-dalek 5.1.0 for str0m's DTLS keys (RUSTSEC-2026-0620). The 4.1.3
  copy under DAVE's MLS stays, because its faulty AVX-512 code exists only on nightly compilers.
- Switching voice to a Discord channel created while the hub runs no longer fails with "not a guild
  voice channel"; the channel cache follows creations, updates and deletions.
- Voice setup no longer rejects a channel whose overwrites grant Connect or Speak when the bot's
  roles lack them; it checks the effective channel permissions first.
- `cataly update` or `rollback` during a call failed after 60 s while the call wound down (up to
  90 s). The update now waits for the call's bound plus a margin and says so once ("음성 통화를
  정리하는 중이에요 (최대 90초)"); past the bound it holds with nothing changed and says why.

#### Setup and install

- Setup can update settings under a table header with a trailing comment, such as `[lead] # main`,
  without adding a duplicate table; the header and comment are kept.
- `cataly setup` no longer resets a `[destinations.cataly-ops]` you pointed elsewhere to
  `#cataly-ops`, and no longer creates that channel when the destination is set.
- The user service keeps absolute `XDG_CONFIG_HOME`, `XDG_STATE_HOME` and `XDG_DATA_HOME` from the
  shell when enabled or refreshed, and OMP child processes follow them. The Linux unit carries
  `XDG_CONFIG_HOME`, but the shell and the systemd user manager must agree on it to find the unit.
  Service commands refuse non-UTF-8 XDG homes rather than silently using defaults.
- `cataly update` and `cataly rollback` speak `[hub] language`: the result, the held,
  switched-back and needs-attention outcomes (`보류:`, `되돌림:`, `확인 필요:`), the busy wait naming
  the busy session, and every refusal you act on. Developer errors stay as said, inside those
  sentences. Their `--help` follows `[hub] language` when a config is readable; other help stays
  English.
- OMP 19.3.0 added a `gitlab` tool that Cataly did not know, so Cataly's checks against the newest
  OMP failed. It is now known as an optional tool like `github`: off unless you turn it on in OMP.

### Performance

Measured on Linux x64 (16 cores); figures and commands in `docs/measurements.md`.

- Smaller binaries, built with whole-program optimization (fat LTO) and the regular-expression
  engine without its optional speed-ups: default 17,589,624 → 16,918,648 bytes (−3.8 %), voice
  27,550,456 → 25,938,808 bytes (−5.8 %), stripped, Linux x64. Patterns match as before; a
  stream filter takes a few microseconds a line instead of tens of nanoseconds (0.4 % of one core
  at 1,000 lines a second).
- A message to a busy lead or lane is confirmed 0.1–0.7 s after OMP shows it, instead of at the end
  of the turn: with 4-second turns, p50 3,532 ms → 124–133 ms. The hub looks again 100, 300 and
  700 ms after OMP announces the message, and a second message no longer waits behind the first.
- The database gives back WAL disk space after a checkpoint, keeping at most 1 MiB: retained WAL
  5.8 MB → 1.0 MB. Commit durability (`synchronous=FULL`) is unchanged.
- Fewer copies on the busy paths: OMP replies are handed over instead of copied (a 100 KB reply
  183 µs → 0.5 µs, 3,005 → 0 allocations), a Discord, Telegram or Slack request is no longer
  copied for each retry, a reply's body and headers are kept as received, and an event reaches
  the lead router and `cataly events --follow` without a copy for each of them.
- Voice stays on but no longer wakes its audio loop every 20 ms while waiting for a call: idle
  context switches 109 → 52 a second. Call audio and the end-of-call summary keep their timing.
- GitHub checks: 7 → 1 `gh` calls per tick with six closed PRs.
- Owner jobs: 17 → 8 store commits over eight ticks.
- The ops panel no longer edits its Discord message every minute for moving numbers (load, free
  memory or disk, a usage share): 59 → 4 edits an hour. A real change (a state, a reason, the
  colour, a count, a job, a recent event) or 🔄 still updates it within a minute; moving numbers
  catch up at least every 15 minutes.
- A `cataly config reload` (or SIGHUP) that sets up or moves the ops room posts the panel at once
  instead of within 30 s; other panel changes from a reload show right away too.
- CI now fails when a release binary (with or without voice) or the idle hub's memory grows past
  its limit for the platform; it used to print the figures only. New tests keep Telegram and Slack
  off, with no calls, until their owner is set, and keep a real 0.2.6 config passing
  `cataly config check`.

## 0.2.8 (2026-11-28)

- The upgrade to 0.2.7 could hold the lead as "ambiguous lead binding history" when its working
  directory had changed at some point, leaving only `lead start --fresh`, which abandons the
  conversation. 0.2.8 resumes the newest conversation, and a store already held that way is repaired
  at start (schema 13, additive; the reader floor stays 11).

## 0.2.7 (2026-11-28)

### Upgrade notes

- **Worker update required:** protocol 2 refuses protocol-1 workers. Run `cataly update` on each
  worker PC; until then its lanes are held, with their conversation and work retained.
- Conversation-safe stores require schema reader 11. Older hubs must not open them and bypass
  the resume anchor; retain the new version, or explicitly restore the pre-upgrade store backup
  before a compatible downgrade. The store moves to schema 12: `0011_lead_anchor` (raises the
  reader floor to 11) and `0012_outbox_turns` (additive: a later turn's parts, the floor stays 11).
- **Going back a version can no longer strand the hub.** `cataly version --json` reports
  `store_reader`, the newest store schema the binary reads. `cataly rollback`, an update or install
  that switches versions, and `install.sh` over an existing install (through the installed binary's
  new `cataly install --preflight <binary>`) read the store's `meta.min_reader` read-only and refuse
  a version that cannot open it, before the hub is stopped or any file switched (exit status 6). A
  version without the field uses an exact released-version table: 0.2.0–0.2.5 read schema 9;
  0.2.6 reads schema 10. Unlisted versions fail closed. The message, in `[hub] language`, says the store was upgraded for conversation
  safety and which version cannot read it, and offers staying on the current version or restoring
  the store copy the hub made before that upgrade (named when one exists; updates keep none of their
  own). An `install.sh` or binary already published cannot be taught this check: going back with one
  of them leaves the older hub refusing to open the store, with nothing lost; installing the current
  version again brings it back.
  An unreadable candidate report also refuses an install over retained state; an empty home
  remains installable without a store-reader capability.
  Preflight uses a query-only reader with a 250 ms busy limit; an unreadable floor refuses
  rather than waiting on or changing a running hub's store.
- Automatic update switch-back refuses an old reader after the new hub migrated the store beyond
  its support, leaving the new version selected with an owner-attention explanation.
- After an update, sessions still recovering are reported as recovering, not as a final state,
  by the hub's message and by `cataly update`; a second `update.sessions` message gives the final
  result once they settle.

### Lead resume and startup

- Retain the lead's proven conversation independently of failed launch attempts and history
  retention. Pins select their exact earlier binding; missing, unsafe or unverified transcripts
  hold rather than silently starting fresh. After a failed explicit fresh start, use
  `lead start --fresh` to retry fresh or `lead start` to resume the retained old conversation.
- Bound headless startup from spawn through exact binding by one 60-second deadline, with a
  15-second notice, verified process cleanup, and a durable 300-second recovery episode.
  Retain pre-binding ownership evidence across hub crashes; input stays fenced until the
  validated identity is committed.
  Duplicate same-target starts leave the owned attempt running; a refused busy stop leaves
  recovery intact. Worker termination receipts must match the exact persisted attempt token.
- Recover the lead on its existing session after a transient rpc-ui ready timeout. Retries use the
  lead's existing backoff after verifying the child exited and the session lease is free. Failed
  resume attempts keep their diagnostics without superseding the last bound session
  ([PR #299](https://github.com/vntrevx/Cataly/pull/299), @Momentum96).
- Explicit fresh intent clears a migrated anchor hold. Ordinary A-to-B conversation histories
  resume their newest proven binding, and an owner retry of a first failed start needs no
  `--fresh` when no conversation ever bound. A 0.2.6 binding recorded with a model-mismatch
  fault (as a suffixed model such as `x:high` left on every start) migrates as a binding with
  its model unverified; the model is checked again at the next start. A 0.2.6 start left
  `starting` by a crash, with no startup journal, is failed as 0.2.6 did, not held. Startup
  model mismatch keeps the process open and input fenced until `lead accept-model` durably
  commits the accepted identity; the fenced start ends its recovery episode, so a later exit
  gets a fresh retry window. A model fence also prevents idle sleep, so the session stays
  available for that decision.
- The owner hears directly, in `[hub] language`, when the lead is still starting at 15 s (once
  per recovery) and once per hold, with the reason, what is kept, `cataly lead start` after the
  fix, and that an update does not lift the hold. A hold found again after a hub restart or an
  update is not announced again. `cataly lead status` and `cataly health` show the target, the
  startup phase and elapsed time, attempts and next retry, the last cleanup and lease evidence,
  the inbox counts, and the same hold text; the ops panel shows a recovering lead.
- **A lead woken from sleep or restarted after a crash no longer gets a second start recap.**
  The recap goes in front of a new conversation and of the lead's first connection after a hub
  start; the extension's hello on a resumed or woken session is a connection, not a new
  conversation, so it adds none.
- Tern startup journals retain the block ID and process birth identity; confirmed block close
  or disappearance of that exact process proves termination. Unknown exits remain held.
  A stopped Tern lead or lane is confirmed only once its OMP process is gone: OMP gets 5 s to exit
  after it shut down, then Tern closes the block, and the stop answers when that process has
  ended (5 s more at most; a process still running stays unconfirmed). Before, `lead stop`
  answered while OMP still ran, and a `lead start` right after it could find the session held.
  A hub stopped during a Tern start before the bridge's hello, with no process recorded yet,
  reconciles that attempt by a confirmed close of its recorded block, or Tern's answer that it
  has no such block, instead of holding the lead for good. The block ID is read from what Tern
  prints (`"block": 3`); before, it was never recorded with Tern 0.9.36, so neither this nor the
  block close at a stop could happen.
  Settled startup receipts are pruned only after no anchor, recovery episode or lane references
  them; current and uncertain attempts are never discarded merely because they are old.
  Maintenance collapses only superseded duplicate binding tuples, retaining the current anchor
  and latest evidence for every pinnable identity. A crash before receipt pruning leaves a
  harmless retained receipt that the next prune can remove.
- `lead start` right after `lead stop` is no longer refused with the stop's own reason ("stopped:
  clean") when the hub's supervisor was just checking the lead; only a start that actually ran
  meanwhile answers a waiting one.
- A written message is resent after a restart only when the whole transcript proves it absent.
  The marker search now covers the entire file instead of its newest 8 MiB, and a partial,
  unparsable, oversized or unreadable transcript (or a search out of time) leaves the message in
  doubt for the owner instead of writing it again. A resend still happens at most once, under
  the original delivery ID, into the same session; worker deliveries are never resent
  automatically. Protocol 2 workers answer the hub's search with `absent` or `unknown`.

### Model selectors

- **No more false "model mismatch" for thinking suffixes.** A configured model such as
  `anthropic/claude-opus-5-5:high` is checked against what OMP itself resolves it to: the base
  model at that thinking level. The hub asks the session's bridge with a read-only query within
  the startup deadline; an ID with a colon part of its own (`ollama/qwen:14b`) stays whole, and a
  level OMP clamped is still a mismatch. The lead, lanes, the lane model barrier, `lead model`,
  `lane model` and terminal sessions all use the resolution; neither a terminal `lead model` nor
  `lane model` splits the selector at its first colon, and `lane model x:high` keeps its level
  for the lane's next start. The lane model barrier moves to a new model only once the change is
  confirmed; a refused change leaves the old model flowing. A bridge older than the hub cannot
  answer: the session stays open and fenced
  as "model unverified" at once. A session whose extension never connects is not a failed start
  either: at the end of the startup deadline it binds, fenced the same way. The owner hears once
  (not on every restart) to run `cataly update` or restart the session, or to keep the model with
  `cataly lead accept-model`.

### Lanes

- Failed lane resumes (hub restart, worker reconnect and explicit reopen) keep the exact session,
  run, mailbox and worktree ownership, held with diagnostics rather than rolling back prior work.
  Fresh launch rollback is limited to the attempt's own proven unused allocation.
- Worktree removal now requires a durable close/rollback intent, confirmed writer exit and a fresh
  preservation check. Tracked, untracked and ignored files, unpushed commits, uncertain input,
  published files and unknown checks all keep the worktree; removal failures retain the record
  and appear in its receipt. Remote EOF is not a worker reap acknowledgement. Ignored cache
  disposal is a separate explicit owner action, not part of close or recovery.
- Reopen answers with `resumed`, `recovering` or `held` after its first definite outcome instead
  of blocking the caller for the whole recovery episode. Continuing recovery retains ownership,
  reports its final result to the owner and lane thread, and is cancelled by close, park or hub stop.
- `cataly lane status <key>` shows the named lane. Lane alerts and recovery recaps reach the
  owner's home room directly, even while no lead is available.
- Legacy lanes without startup journals may resume only with their saved identity, no recorded
  attempt ownership and a fresh free-lease check. Recorded unknown ownership still holds.
- Explicit reopen records its recovery episode, run, note and completed step durably. A hub stop
  cancels the live attempt; restart continues that same intent without repeating its run or note.
  Owner-paused or held lanes without a reopen intent stay down. Failed reopen preflight changes
  nothing, and holding an already-held lane preserves the first reason.
- In-doubt input prevents destructive worktree removal, not a safe park or close. The message
  ledger and kept worktree remain available for inspection; uncertain input is never replayed.
- Your answer in a headless lane's thread now reaches a lane that paused its own goal while
  waiting for you. An owner or lead message resumes that goal before delivery only when the
  lane is not owner-held, reopening or in doubt. Reminders and budget blocks never resume it.
  Tern cannot prove who paused its goal, so it stays paused and reports how to continue explicitly
  in the terminal or with `lane.pause` followed by `lane.resume`; no automatic answer-resume
  ([PR #311](https://github.com/vntrevx/Cataly/pull/311), @tknmaxxer).
- A delivery set aside now records the check that refused it (`not ready: the goal is paused`)
  instead of only the session status. While a paused or budget-blocked goal still keeps your or
  the lead's messages out, the lead gets one `messages undelivered` alert naming the reason.
- A terminal (Tern) lane keeps its `cataly_lane` tool when the hub sets its goal right after the
  lane connects. Stock OMP's goal mode reads the enabled tools before it switches and sets them
  after, so a goal entered while the extension was still activating its tool dropped it, and the
  lane could not report. The extension now finishes activating its tools before it runs any hub
  command.
- The lead's answer no longer lands in a lane's new thread before the kickoff when it is ready
  while `lane.open` is still making that thread from your message (on a worker, during the push).
  The thread is the lane's from the moment its creation is recorded, not only once the lane's
  record is saved, so the answer stays in the channel as the lead's pointer.

### Answers and messages

- A background job that finishes while the lead answers you no longer replaces the answer. The
  answer is the lead's final message of the turn your message started; a turn OMP starts by itself
  afterwards, as for the job's result, never takes its place, so the real answer is the reply again
  instead of a one-line "the backup finished". That later turn's text is still posted, after the
  answer and where the answer went (the channel or its thread), as its own message that replies to
  nothing and settles nothing. It is stored before it is posted, like the answer, and a restart
  finds it. Discord, Telegram and Slack alike. An older version posts such stored text like the
  rest of an answer ([PR #313](https://github.com/vntrevx/Cataly/pull/313)).
- A lead with `[lead] idle_sleep` no longer sleeps through the reminders for a message of yours it
  has not answered: while such a message still has a reminder to come (1, 4 and 16 minutes after
  it arrived), the lead stays awake. Once the message is answered or no reminder is left, it may
  sleep as before (from #290, @betive37).
- The 👀 on your message shows while the lead works on it; once the answer is posted a done mark
  replaces it: ✅ on Discord (also when the answer went into a thread), `white_check_mark` on
  Slack, and 👌 on Telegram, as ✅ is not a reaction Telegram lets bots set. The done mark is added
  before the 👀 is removed, so your message never shows neither. An answer in doubt, given up or
  not delivered keeps the 👀. The swap comes after the answer and never holds it up, once per
  message: a restart right after the answer finishes it then, never twice, and a failed step is
  logged once and not tried again. A later turn's text still to follow the answer (a background
  job's result) never holds the done mark up.
- Cataly addresses the owner as "주인님" in Korean and "Master" in English instead of "보스",
  "주인" and "boss"/"the owner": the update notice and message, the closing line of an approval
  card ("주인님이 허용했습니다"), a typed answer ("주인님이 채팅으로 답했습니다") or an answered
  question ("Answered by Master: …"), the refusals of other people's presses ("이 버튼은 주인님만
  누를 수 있어요."), and the lead's and lanes' guidance.

### Hosted-tool policy

- One hosted-tool policy hides and denies `eval` and its unavailable helper instructions, keeps
  debug/LSP offered, and reports trusted owner-installed MCP/extension tools at startup. Stock-OMP
  contracts gate PRs and releases against both the minimum and latest versions; the documented shell
  and reset guards prevent accidents, not arbitrary spending. Thanks to @Momentum96 in
  [PR #300](https://github.com/vntrevx/Cataly/pull/300) for finding the eval mismatch.
- Every hosted OMP launch now sets `PI_PY=0` and `PI_JS=0` last. Stock OMP refills unset or empty
  variables from project, agent and home `.env` files, so a `.env` line could turn the eval
  kernels back on. The variables come from a table derived from OMP's settings schema, and a stock
  contract fails when OMP adds or renames a binding for a pinned setting.
- The OMP probe keeps reading OMP's output until OMP exits. With an MCP server configured, stock
  OMP 19.1.1 could still write after the probe's last request and then exit with an error on the
  closed pipe, so the probe failed and the lead never started.

### Ops panel

- The ops panel names why it is not green after its summary, the most serious first
  (`🔴 확인이 필요해요: 디스크 여유 3 GB`, `🟡 Worth a look: anthropic limit 100%`). The host
  line names the alert's cause ("과부하"/"overloaded" for load only, "메모리 부족"/"low memory",
  "디스크 부족"/"low disk"), and so do the alert post and its recent line: a low disk at 20 % load
  showed as "과부하" and "서버 부하가 5분 넘게 높아요". `pressure.alert` carries a `cause` field.
  A cause that has passed shows as recovering until the pressure job's next tick clears the
  alert, and the load margin now applies only once the load itself was over the line. A lead
  restarting on its kept conversation is named too ("리드 복구 중"/"lead recovering").
- The ops panel's pictures are sharper: the banner is 1024×341 and the thumbnail (also on job
  notifications) 512×512, cut from the same originals with the same framing, instead of 768×256
  and 160×160 at heavy compression.
- A channel dropped with the Watched channels picker is out from the moment the picker answers.
  Before, a message sent there within the next moment, while the running intake had yet to follow
  the new list, could still reach the lead and be answered.
- A hub stopped during a voice call waits for the call to finish its accounting before it exits.
  Before, a ledger write cut off by the exit held voice ("ledger write failed: … was cancelled"),
  so voice stayed off after the restart or update until `cataly voice restart`.

## 0.2.6 (2026-11-27)

- The npm/Bun `cataly` launcher now takes signals before it starts the binary. On a busy machine a
  stop signal sent right after the start (as a service manager or a terminal's Ctrl-C may do) could
  end the launcher by default, leaving the binary running without its parent (#297, @betive37).
- The lead can create the owner notes with `profile.create` when the owner asks for them. The op
  takes the owner's message and is refused without one; the message becomes the first change-log
  line of the new file. The notes check refuses email or token-shaped citations before any file
  is created. Creating them twice is still refused (#295, @tknmaxxer).
  Before, `profile.save` refused until the owner ran `cataly lane profile-create` in a terminal,
  even after asking the lead to make them.
- The lead's `question.ask` posts in the Discord thread it names (`thread: "discord:<id>"`) when
  no `room` is given, instead of the home channel. A `room` that is not a Discord channel ID is
  refused instead of silently posting in the home channel, and so is a definitely rejected post.
  An uncertain post stays in the ledger and is reported as in doubt, never as a reason to post
  again. The owner's reply to the lead's open question goes to the lead even in a thread an open
  lane owns (#281, @betive37).
- A question the lead records (`cataly_lead` op `question.ask`) now has one button per option
  on Discord, labelled with its number; the recommended one is highlighted but never chosen by
  itself. Your press answers the question exactly like a reply with that number: the ledger
  records it and the lead is told which question and option (event `question.answered`). Anyone
  else's press, and a press on a question already answered or withdrawn, gets a private refusal.
  However the question is settled (button, reply, or the lead's `question.answer`, `choose` or
  `withdraw`), its message then says so and loses its buttons. Replying with a number or free
  text works as before. Buttons come only when presses reach Cataly over the Gateway (the same
  condition as for OMP's questions); otherwise the question is text only, as before (#292, @betive37).
- The Watched channels picker accepts readable channels again: its single bounded permission
  check now requests two archived threads, Discord's minimum, instead of one (which Discord
  rejects with HTTP 400 / error 50035). The fake Discord enforces archived-thread limits of
  2–100 and message-history limits of 1–100 so invalid page sizes fail in CI.
- Discord voice now joins when you enter the configured voice channel and leaves when you leave,
  including after hub starts, updates and voice restarts. Silence closes only the paid session
  while you remain; status and the ops panel distinguish waiting for you, in the call and held.
- Answers go into owner-started Discord threads and lead work threads outside lanes, with typing
  in the same destination. Lane-owned threads keep the kickoff first and the lead's pointer in the
  channel. Each part's destination and uncertainty are durable before posting: restart resumes at
  the current destination, and an uncertain part never moves even when its thread closes. Only a
  definite refusal permits fallback, with a continuation note for a partially moved answer
  (#284, @betive37).

## 0.2.5 (2026-11-27)

- The lead can open lanes again: `cataly_lead` now declares every parameter its operations read,
  with its real JSON type, so a model that follows the schema sends `checks` as a list of signal
  objects, `worktree` as `{path, branch, base}`, `ceilings` as an object and the lane fields
  (`key`, `brief`, `brief_file`, `thread_from`, `kickoff`, `cwd`, `model`, `origin`, `look_only`,
  `worker`, `priority`, `after`, `expires_hours`, `preview`, `request_id`) typed. One table in
  `src/params.rs` builds both tools' schemas and every operation reads its input through it, so the
  schema cannot fall behind the operations; a test walks each tool's operations from its entry and
  fails on a parameter that is read but not declared, declared with another type, or offered and
  never read. Onboarding's consent and tool answer is now `reply`, because the lane dialog's
  `answer` is an object and one name cannot be two types. The bridge's facts about a report's calls
  travel under `facts`, so they no longer overwrite a step's `evidence`.
- **Remote workers, phase 1 (enrolment and connection).** `cataly worker add user@host[:port]`
  makes one ed25519 key for that machine and prints the `cataly worker init --hub-key '…'` line
  to run there. `worker init` writes a `restrict,command="… cataly worker serve --hub <id>"` line
  into the worker's `~/.ssh/authorized_keys` (with `from=` when given), checks `omp`, `git` and the
  bridge link, says plainly that lanes run tools with that user's rights, and prints the host-key
  fingerprint. `worker add … --host-key SHA256:…` pins that key in Cataly's own `known_hosts`,
  connects with `ssh -F none` (no agent, no forwarding, no config file, no ProxyJump), refuses a
  worker where the forced command did not apply (the marker command `cataly-worker-v1` ran), and
  writes `[workers.<name>]` through the shared config writer. `--tailscale` resolves the machine
  with `tailscale ip` and refuses addresses off the tailnet. `worker list`, `worker doctor` and
  `worker remove` ask the hub; `cataly status` and the ops panel show each worker's state. A
  worker with another worker or bridge protocol is refused as incompatible, naming
  `cataly update` on that machine.
- **Remote workers, phase 2 (lanes on workers).** `lane.open` takes `worker` (a configured
  name) and the lane record keeps it; `lane.workers` lists each worker's platform, state, lanes in
  use and repositories. The lead sets `worker` only from evidence: the owner names the machine or
  a platform only it has, or the repository's origin is listed for that worker; never by default.
  The worker keeps its own bare clone per Git origin under its root (never a folder of its user),
  fetches, checks that the commit is on the origin ("push it first, or open the lane here") and
  adds a worktree per lane at that commit. Uncommitted edits of the hub checkout stay behind; the
  open's reply and the thread's kickoff line say where the lane runs, at which commit, and that.
  The worker's own OMP runs the session over the worker stream (no hub credentials, its own
  logins), its session file stays on the worker, and delivery and resume checks of that file run
  there with the hub's parsers. `command` and `file` checks run on the worker, `pr_merged`,
  `issue_closed`, `web` and `pr_policy` on the hub; a worker lane's receipt names where each ran.
  Bridge connections travel as channels of the worker stream and are accepted only for lanes on
  that worker: never the lead, never another worker's lane, never the control protocol. A lane
  whose worker drops is lost; its OMP ends there, and the lane comes back by itself on the same
  session file through the hub-restart path once the worker answers. A message the drop left
  unconfirmed is then found in that file or ends in doubt: never resent (a local lane's message
  whose process ended is resent once; a worker's process ends out of the hub's sight), the lane's
  `lane.send` fenced until the lead releases it, and the lead and the owner told once. A lane for
  an offline worker is queued and starts by itself once the worker is reachable. The ops panel's
  worker line shows each worker online, idle, offline, reconnecting (lost lanes wait for it),
  refused or incompatible, with its lanes in use. Remote lanes are headless only and count toward
  `[lanes] max` and the worker's `lanes`, not toward `[sessions] cap`; their spend is not read on
  the hub yet.
- A lane message that ends in doubt after it was written (no session-file entry within 30 s, or
  an unanswered write) now fences the lane and tells the lead and the owner; before, only the
  delivery record said so.
- One base64 encoder and decoder (`sys::base64`) replaces the two copies.
- A Telegram, Slack or Discord message read live is no longer handed to the lead by a round that
  finds it queued before its arrival finished. Such a hand-off lost the message's wake from
  `cataly stats` (`*_wake_latency`) and left its read time in the hub's memory for good. The
  round now waits for the arrival, and no read time outlives its message, also when the message
  leaves the queue without a hand-off (a reset, a channel leaving scope).

## 0.2.4 (2026-11-27)

- The ops panel has a **📡 Watched channels** button. It opens a private Discord channel picker
  with the watched channels already chosen. On submit the hub checks that the bot may view and
  read the history of each newly picked channel (one call each) and refuses the whole pick,
  naming the channel and the missing permission, if not. Then it writes `[discord] channels`
  into the config file as it is at that moment (keeping your other lines, moving `home` to a
  watched channel when needed, dropping unwatched channels from `others`), checks it as
  `cataly config check` does and applies it as `cataly config reload` does. Only
  `[discord] owner` may use it, from `[discord] guild`; an invalid result or a failed write
  changes nothing. Channels past the picker's 25 are kept.
- A change of `[discord] channels`, `home` or `others` alone, from the panel or
  `cataly config reload`, now applies on the running Gateway connection: a new channel is read
  from the moment the change was applied and catch-up after a reconnect covers it; a dropped one
  stops being read at once. Before, any `[discord]` change restarted intake and opened a new
  connection.
- A watched channel the bot cannot read no longer stops Discord intake for every channel: it
  leaves intake alone with one `relay.held` notice naming the missing permission, at start, on a
  channel change or when a catch-up read meets it.
- The lead sleeps when it has been fully idle for `[lead] idle_sleep` (default `2h`; `0s` turns it
  off): no turn, no message waiting or in doubt, no open card or owner question and no open lane
  (quiet notes wait through the sleep and go with the first turn after it). The hub
  stops its OMP the orderly way and keeps the session; an owner message (typed or spoken), an
  urgent event, a lane report or `cataly lead send` resumes the same session, and the message is
  delivered once it is accepted. `cataly status`, `cataly lead status`, `cataly health` and the
  ops panel show `asleep`; an update keeps a sleeping lead asleep.
- The lead hands work to lanes. It does work likely to take 5 minutes or less itself in the
  channel; longer work, development in a repository and work worth running beside other work go
  to a lane in a thread under the owner's message, with a brief, done checks and a one-line
  kickoff (`lane.open` `kickoff`, posted first in the new thread), and the lead answers with one
  line naming the thread. An owner message in a lane's thread that asks to split a task out
  becomes a second lane in a new thread beside the first (Discord nests no threads, so
  `thread_from` a message inside a lane thread starts the thread in its channel).
- A lane opened with `worktree` now works in that worktree. Before, its session, its done checks
  and its brief's directory were the repository it was cut from, so lanes meant to edit in
  parallel all edited the main checkout.
- `cataly setup --voice on` turns on Discord voice calls in one command. It fills in every
  `[voice]` key the config does not set yet: a voice channel (`--voice-channel <id|name>`, else
  the server's only one, else `General`/`일반`, else a `Cataly` voice channel found or created),
  the lead's home channel for the text, the models, voice and prices the live voice test uses, the
  system time zone, the caps (30 minutes and 3 USD a day unless `--voice-daily-minutes` or
  `--voice-cap-usd` say otherwise) and the key file (`--voice-key-file`, else
  `secrets/voice-key`; without one setup stops before enabling anything). Keys you set are kept.
  The summary says that calls cost money on your OpenAI key and shows the caps. `--voice off` turns
  voice off and keeps the other keys. `cataly config check` now warns when voice is enabled but
  would stay off, and names why. Before enabling voice, setup checks that the bot may view, connect
  and speak in the voice channel; if not, it stops and prints a fresh invite link or names the
  channel overwrite to fix.
- The bot's invite link now also asks for Connect and Speak, which voice calls need
  (`permissions=2252126234414160`). A bot invited before keeps its old role until you open the new
  link.
- Usage no longer holds session starts. The `quota` job keeps its alerts (one warning per level,
  `levels` default `[70, 85, 95]`, and one note when a limit falls back below every level), and
  the ops panel keeps its usage bars and turns amber at 90 % for a provider a live session uses.
  `cataly quota`, `cataly quota lift`, the `quota.hold` and `quota.released` events and the
  held-lead lines of `cataly lead status`, the panel and the update message are gone; `cataly
  limits` shows usage. `alerts.quota` now posts a usage alert (`quota.level`).
- A quota job's `hold` setting no longer does anything. The hub removes its line at start, keeps
  the file as it was in `config.toml.before-0.2.4` and records a `config.cleaned` event; a file it
  cannot write keeps the line, ignored, and `cataly health` and `cataly config check` name it.
- An owner job's one-off server or network failure (HTTP 5xx, 429, a timeout) is retried on the
  next tick and becomes a `job.failed` event, and so a note for the lead, only when it happens
  twice in a row; a 404, 401 or bad setting is reported at once as before.
- The planner no longer logs "planner pass failed" when it skips a pass that is not due yet.
- On macOS the CLI now reports a control connection the hub closed without an answer as "the hub
  closed the connection", as on Linux, instead of "Invalid argument (os error 22)". macOS can
  report such a close as EINVAL or ENOTCONN rather than end of stream; these, like EPIPE and
  ECONNRESET, count as closed without an answer on every platform, so `cataly update` and
  `cataly rollback` count the stop once the hub has ended.
- An OMP that is slow to exit after end of input on a loaded host no longer fails the OMP probe
  when it ends at TERM; only a failed exit or one that needs KILL does. At hub shutdown each lane
  now gets the same 27 s as the lead, so a slow exit keeps its full TERM grace before any KILL.
- Voice no longer fails and holds itself right after a pass to the lead with "provider error
  unknown_parameter: Unknown parameter: 'delegation_id'". Continuing the backend after a tool
  result sent `delegation_id` on `response.create`, which takes only `type` and `event_id`. The
  fake realtime server in the tests now rejects every field the Live API does not document for an
  event, with the API's error shape.
- Lead replies are now spoken in a live call, and a quiet call closes after the idle time. The
  provider streams output audio all the time, silence included, and every chunk counted as
  output, so voice never saw a pause: no reply piece was offered and idle close never came. Only
  audible audio (at or above -55 dBFS) now counts as output.
- After a provider failure or a voice cap, the summary post says what the owner and the
  assistant said and what the tools did, instead of only "no summary: the session failed". No
  model call is made, and voice stays held until `cataly voice restart`.
- A quiet owner no longer logs "voice receive stalled; stream restarted" every 10 to 15 s. Discord
  sends no audio during silence and reports speaking once, so silence was taken for a stall; a
  stall is now owner audio that keeps arriving but does not decode.

## 0.2.3 (2026-11-27)

- `cataly update` and `cataly rollback` no longer report a stopping hub as held. A hub that
  accepts the orderly stop now writes its acceptance before it begins to stop; before, a hub
  that stopped quickly could close the connection first, and the update said "held: the hub did
  not stop ... nothing changed" while the hub ended and was not started again. A connection
  closed without an answer now counts as a stop only once the hub has ended within the minute,
  and the new hub is started only once the old one has released its lock.
- Installing or updating with `install.sh` no longer fails when Linux briefly refuses to start
  the staged binary for its version report ("Text file busy"); the start is retried for up to
  1 s.
- A lead in a Tern terminal no longer has a message put in doubt ("the bridge did not answer
  deliver within 10 s") when its session starts or compacts while a message is on its way. The
  hub handed the lead its recap on the bridge connection itself and read nothing more from it
  until then, so the bridge's answer waited behind a recap that waited for that answer. Seen on
  the first message after a start on slow Intel Macs.

## 0.2.2 (2026-11-26)

- The source and the releases now live together in vntrevx/Cataly.
- Releases for macOS and Linux on arm64 and x64: `linux-x64`, `linux-arm64`, `darwin-arm64`
  (Apple Silicon) and `darwin-x64` (Intel Macs). `install.sh`, `cataly update` and the npm and
  Bun packages (`cataly-<target>`) pick the binary for the host. Windows is not supported.
- On macOS, `cataly setup` makes a launchd agent (`~/Library/LaunchAgents/dev.cataly.hub.plist`)
  where Linux gets a systemd user unit.
- The store's bundled SQLite is 3.54 (rusqlite 0.41), past RUSTSEC-2026-0459.
- Cataly sends no telemetry. The opt-in usage counts and the `[usage]` config table are gone; a
  config that still has a `[usage]` table is refused, so delete it.

## 0.2.1 (2026-11-26)

- Cataly is now open source under AGPL-3.0-only, with commercial licences available from vntrevx;
  the source is public at https://github.com/vntrevx/cataly-core.
- The quota gate holds new sessions only, as documented. Resuming an existing session no longer
  waits for it: the lead's last session and parked or live lanes come back after a hub restart,
  `cataly update` or `cataly rollback`, and `cataly lead start` without `--fresh` resumes. A
  fresh lead (`lead start --fresh`, or a first lead with no session yet) and new lanes still wait.
- When the gate holds the lead, the hub says so: the `lead.refused` alert, `cataly lead start`,
  `cataly lead status`, the ops panel, the `cataly update` line and the update message (Korean
  and English) name the provider, the limits with their reset times and `cataly quota lift`.
- `cataly update` and the update message no longer wait out the full minute when the hub does
  not start the lead: a refused start is reported at once with its reason, and a hub that does
  not answer in time is reported instead of said nothing about.

## 0.2.0 (2026-11-26)

The first public release. Releases now come from `github.com/vntrevx/Cataly`, for Linux x64
(macOS arm64 follows once its build is published).

- Install with npm or Bun as well as `install.sh`: `npm install --global cataly` or
  `bun add --global cataly`. The package runs the same binary; the hub links its OMP extension
  when it starts, and `cataly setup` makes the user service as before.
- `cataly update` on an npm or Bun install updates through that package manager, with the same
  ordered stop, restart, wait and lead resume as an `install.sh` install; if the new version does
  not come up, the earlier one is installed again. The service it runs keeps working across
  upgrades. `cataly rollback` and `cataly uninstall` say which package-manager command to use.
- `install.sh`, `cataly update`, `cataly check` and the daily release notice take the newest
  stable Cataly release: prereleases, drafts and other software's releases in the repository are
  skipped, and a release without this host's files is refused with its name and what it lacks.
- Everything from 0.1.x carries over: one-command `cataly setup`, the lead and lanes resuming
  across updates and restarts, the `#cataly-ops` status panel and alerts, watch jobs, Discord,
  Telegram and Slack rooms, and Discord voice.

## 0.1.5 (2026-11-26)

- A held provider that no live session uses no longer turns the ops panel amber, and its spent
  limit no longer counts as a high limit: with nothing else wrong the panel is green, with the
  held-provider line and the per-provider ⛔ marks still shown.
- A usage limit turns the panel amber only at 90 % or more, not 70 %. `[quota] levels` alerts
  are unchanged.

## 0.1.4 (2026-11-26)

- The ops panel, `cataly limits` and quota events name every provider as OMP reports it, an
  extension provider such as `devin` included, instead of "unknown".
- The panel's session count includes the lead, and the `max_sessions` check on a lane start now
  counts the lead too, so both use the same number.
- A held provider that no live session uses turns the panel amber, not red, and a line under the
  summary names the held providers and says sessions on other providers start normally. The
  panel turns red when a live session's provider is held or the lead is held.
- The panel says when it was last updated as a relative time under the summary; the footer shows
  the version with the update time beside it.

## 0.1.3 (2026-11-26)

- The ops panel tries again to pin itself when a pin fails: right after the hub starts, then at
  most once an hour until it works, so granting the bot Pin Messages later is enough. While the
  bot may not pin, the panel footer says so. Once pinned, an unpin by hand is left alone until the
  hub restarts.
- A failed OMP probe is tried again by itself after 5 s, 15 s and 45 s, then every 5 minutes,
  instead of waiting until the OMP executable changes. Just after an OMP update the first start
  can take longer than the probe allows; the lead now starts as soon as a later probe works.
  `cataly status` and `cataly health` say when the next try runs.
- The limits a Discord form checks (number ranges, text lengths, required fields) are worded in
  your language (`[hub] language`), in the Fill in placeholder, a refused Fill in and a refused
  Submit, like the rest of the question card.
- Voice over WebRTC no longer stops at the start of a call. Setting up a WebRTC session takes the
  provider a few seconds, and voice used to give up as soon as more than 3 s of your audio was
  waiting; it now keeps the newest 3 s until the session is up and sends them then.
- `cataly update` and `cataly rollback` rewrite the user service Cataly created (systemd unit or
  launchd agent) with the definition of the version they switch to, and have the service manager
  read it again before they start the hub, so a new definition (such as the single malloc arena)
  needs no `cataly service enable`. The new `cataly service refresh` does this; a version from
  before it keeps the definition as it is.

## 0.1.2 (2026-11-26)

- The lead resumes after an update or restart even when its session was started in another folder
  than today's default: it reopens in the folder its session recorded. OMP's per-session folder
  next to the session file never blocks a resume.
- The message after an update and the `cataly update` line say how the lead came back: resumed, or
  started fresh with the reason. Lanes that run again are named.
- `#cataly-ops` is a status panel instead of a stream of one-line notices: one pinned embed in
  your language with the host, usage per provider, the lead and lanes, job health and the last
  three events, edited in place at most once a minute. Owner-only buttons refresh it, show the
  full usage table and mute alerts for an hour. Alerts are separate small posts only for what is
  worth a ping (the host over the alert level for five minutes, a quota hold, a job failing twice,
  a refused backup, GitHub news, new mail), at most one per kind an hour, edited to "resolved"
  when the condition clears. `[ops]` sets the room, the mute length and which alerts post.
- The pressure job raises its alert after five minutes over the line, and ready, busy and alert
  states change only once the load crosses back 10 points, so a load near a line no longer
  flips them every tick.
- Setup also gives the Discord application Cataly's avatar as its icon, under the same rule as
  the bot's images: an icon you set yourself is kept until `cataly setup --profile`.
- No more approval requests for Cataly's own tools: the lead and lanes call them directly, and
  OMP runs them without asking. A shell line that names them is refused at once with a pointer
  to the direct call, instead of asking you.
- Approvals follow your own OMP settings (decision 19): Cataly no longer forces OMP's
  `always-ask` and keeps no list of its own, so OMP asks exactly when your OMP configuration (or
  its default) says so. Read-only shell commands run without a prompt under OMP's default, and
  every dialog OMP does open still reaches you in Discord.
- The Discord approval card speaks your language (`[hub] language`): "권한 요청", the tool and the
  command in a code block, long commands cut cleanly, buttons "이번만 허용" / "거부".
- On a Discord question card, the option OMP marks as recommended says so in your language
  ("(추천)" or "(recommended)") on its button or menu option and in the card text; a long option
  is cut to fit, never the mark. Nothing is added when OMP recommends none.
- Typed answers to question cards: the hints and replies around them follow your language, and a
  card with several questions or fields takes a typed reply to one question's part (or to the
  only part still open), as an option number, a label or, where OMP allows, your own text; the
  other parts stay open and the menus still work.
- Setup's Discord invite asks for Pin Messages, so the ops panel can pin its message; without it
  the panel still posts and edits in place, unpinned.

## 0.1.1 (2026-11-26)

- One-command setup: `cataly setup` runs the whole first run (owner-only folders, the Discord
  steps, defaults, the home backup, the user service) after one summary and one yes; a re-run
  changes nothing, and a home backup you turned off stays off.
- Bot avatar and banner: setup gives the bot Cataly's images and keeps ones you set yourself.
- Per-provider quota gate: a provider near its quota holds only the work that uses it.
- The lead's tool is `cataly_lead`, so OMP's tool command no longer shadows the `cataly` CLI and
  the lead can record through it from its shell.
- Update notice: a newer release is announced once in your Discord home room, in your language
  (`[hub] language`, `ko` or `en`), with an optional `[update] template`.
- Plain `cataly update` works while the hub runs: it stops the hub in order (never a busy
  session; after 60 s it says which session it waits for), switches, starts the new hub the way
  the old one ran and switches back if it does not answer within 30 s. The lead and lanes resume
  on their own session files with their history and goals. `--no-restart` installs without
  touching the hub; `cataly rollback` restarts the same way.
- After an update or a rollback the hub says so once in your home room, with the sessions it
  resumed (`[update] updated_template` changes the update's wording).

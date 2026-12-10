# Configuration reference

Everything the owner can set lives in one TOML file. This page lists every section and every key
the hub accepts. A complete example you can copy is in
[`config-example.toml`](config-example.toml); a test parses it with the hub's own parser, so it
always matches this build.

## Files and folders

| What | Where | Override |
|---|---|---|
| Config file | `~/.config/cataly/config.toml` | `$XDG_CONFIG_HOME/cataly/config.toml` |
| State folder (store `cataly.db`, `logs/`, `files/`, `backup/`, `hub.lock`) | `~/.local/state/cataly` | `$XDG_STATE_HOME/cataly` |
| Control socket | `$XDG_RUNTIME_DIR/cataly/hub.sock` | falls back to `/tmp/cataly-<uid>/hub.sock` when `XDG_RUNTIME_DIR` is unset or the path is too long for a socket |
| Token files | `secrets/` next to the config file | the `token_file` / `key_file` key of each section |
| Provider keys for the service | `secrets/service.env` next to the config file | none (see [`cataly service enable`](#cataly-service-enable)) |

`HOME` must be set to an absolute path. An `XDG_*` variable that is not an absolute path is ignored,
as the XDG rules require. `cataly setup` shows which of these came from the environment.

The config file must be a regular file owned by you, with no access for group or others
(`chmod 600`), not a symlink, not hard-linked, UTF-8, and at most 1 MiB. A missing file means
built-in defaults for everything. `cataly setup` applies the same rule: it refuses an existing file
that breaks it and names the fix (for example `chmod go=`). The folders it owns (the config folder,
`secrets/` and the state folder) it creates with mode `700` and its files with mode `600`, whatever
your umask; one of those folders that is yours but open to group or others is tightened to `700`.

Event records live only in `cataly.db`. Read them with `cataly events --follow`, or read an exact
event's stored text or submission proof with `cataly events --body <id>`. Run output and stream
spills represented by `body_path` remain at their original artifact paths; the command does not
copy or read those files. Older `logs/events.jsonl` files are left untouched.
Home backups stop tracking `logs/`; local log files and older backup commits stay.

### Status and recovery

The ops panel and `cataly status [area]` show the same state. Areas are `hub` (the default),
`chat`, `work`, `discord`, `telegram`, `slack`, `voice`, `jobs`, `workers`, and `stats`.
Use `cataly status work [key] --all` to include closed sessions, and `--json` for structured data.
`cataly health` diagnoses problems; `cataly status --install` checks the installation.
A work session's line also shows its todo progress and how full its context window is, as OMP last
reported them (`progress` in `--json`); `cataly status chat` shows the same for Cataly's session.
The Ops panel and its work-session list show the same TODO counts and context percentage when
available. The panel uses its normal refresh interval.
`cataly status work <key>` shows original pending dialog IDs and short titles. Read one complete prompt
with `cataly status work <key> --dialog <id>` (JSON, read in bounded pages), then answer with
`cataly work answer <key> <dialog-id> '<JSON answer>'` when a question card is unavailable.
If the prompt changes during a paged read, the read is refused rather than mixing versions.

Run `cataly work subagents <key>` to see the IDs, agent names and states OMP reports for
active subagents in a live headless work session. Use `--json` for structured output.
Only the owner can run this command. It does not start or cancel any agents.

Separate relay status, job/worker list, and stats commands became `cataly status` areas. Ask
Cataly to manage jobs, follow pull requests, restart voice, or manage a work session. The `cataly chat`
commands are `start`, `stop`, `status`, `send`, `inbox`, `interrupt`, `model`, `accept-model`,
`answer`, and `events`. Use `cataly work interrupt` or `cataly work answer` to recover a work
session when chat cannot reach it or its question card is unavailable. Relay reset, worker diagnostics, update,
and rollback commands remain. For tools, `work.status` shows work sessions, replacing the former
separate list and board operations.

### Names in 0.2.11

Use the names on the right for new configuration and tool inputs. Legacy configuration names and
tool inputs are still accepted with a deprecation warning (tool input warnings are recorded in the
hub log). The command line takes only the names Cataly's help shows: `cataly chat …`,
`cataly work interrupt/answer`, `cataly status chat|work …`, `cataly setup --model … --cwd …` and
`cataly worker add --work …`.

| Previous | Use now |
|---|---|
| `[lead]`, `[lanes]` | `[cataly]`, `[work]` |
| `lane_threads = "lane"` or `"lead"` | `work_threads = "work"` or `"cataly"` |
| `[workers.<name>] lanes`, `worker.add` argument `lanes` | `[workers.<name>] work`, `worker.add` argument `work` |
| Authenticated bridge tool names `cataly_lead`, `cataly_lane` | `cataly`, `cataly_work` |
| Tool ops `lead.restart`, `lane.*` | `chat.restart`, `work.*` (`work.stop` is unchanged) |
| `brief`, `brief_file`, `needs: lead` | `request`, `request_file`, `needs: cataly` |

Rename a setting in place; don't declare its old and new names together. An existing file using
only old names still works. New extensions offer the canonical tool names; older extensions keep
their executable names until upgraded. Saved OMP `deny` and `prompt` policies under the old tool
names still apply unless a policy is explicitly set under the new name.

New chat lifecycle and work-session event names use `chat.*` and `work.*`. Previously stored
events remain readable. Version-1 control methods, status areas and response fields keep their wire
names, so a CLI update without a hub restart still works. Sessions and on-disk state do not move.

Rollback checks the target binary's own config parser before stopping the hub or switching files.
Rollback never edits the config: a file the target rejects is refused with the settings it names,
and a concurrent edit is refused, not overwritten.

### Tokens and keys

Tokens never go into the config file. Each one sits in its own owner-only file (same rules as the
config file: yours, mode `600`, regular file, one link, at most 64 KiB, surrounding whitespace
trimmed, must not be empty). Default locations, next to the config file:

| Secret | Default file | Key that moves it |
|---|---|---|
| Discord bot token | `secrets/discord-token` | `[discord] token_file` |
| Telegram bot token | `secrets/telegram-token` | `[telegram] token_file` |
| Slack tokens, one per line: `app=xapp-…` and `api=xoxb-…` | `secrets/slack-tokens` | `[slack] token_file` |
| Voice provider key | `secrets/voice-key` | `[voice] key_file` |
| Twilio account, lines `account_sid=AC…` and `auth_token=…` | `secrets/twilio` | `[phone] twilio_file` |
| 한국AI통신 account, lines `account_id=…` and `api_key=…` | `secrets/koreaaitel` | `[phone] koreaaitel_file` |
| Phone-call OpenAI key | `secrets/phone-key` | `[phone] key_file` |

Every `token_file` / `key_file` value must be an absolute path. A token file that is missing, empty,
owned by someone else or readable by others is refused, and the error names only the path.

The hub also masks, wherever they appear as written, the secrets it holds: these tokens and the
voice key once read, and the environment variables it started with whose name ends like a secret's
(`…_KEY`, `…TOKEN`, `…SECRET`, `…PASSWORD`, …). Values under 8 characters or with a blank are
left out. A token replaced in its file stays masked until the hub restarts.

## Checking, writing and applying the file

- `cataly config check [--file <path>]` validates a file without applying it. Validation is strict:
  an unknown key, a wrong type or an out-of-range value is an error, and every error names its
  setting path, such as `jobs.nightly.cron: never fires`. Nothing in an invalid file is applied.
- `cataly config reload` (or `SIGHUP` to the hub) reads the file again. A valid file replaces the
  running configuration as a whole; the log level changes at once, and a job whose trigger changed
  starts a new schedule. An invalid file is refused, the previous configuration stays in force, a
  `config.invalid` event is sent, and the `config` health check warns until a valid file is applied
  (then `config.valid`).
- The hub reads the file when it starts. Editing the file does nothing until a reload or restart.

### `cataly setup`

One command for the first run and for every later change of what it manages. At a terminal it
asks only what Discord forces, then fills in defaults without asking:

1. **Bot token.** In the [Developer Portal](https://discord.com/developers/applications): **New
   Application**, name it, **Create**; **Bot**, **Reset Token**, copy it. Setup asks for it without
   showing it, checks it with Discord (`GET /users/@me`) and saves it in the token file
   (`[discord] token_file`, default `secrets/discord-token`, mode `600`). A script saves it there
   itself; the token is never read from the command line.
2. **Message Content intent**: switched on through `PATCH /applications/@me` (Discord allows it for
   a bot in fewer than 100 servers). If Discord does not take it, setup names the place: Developer
   Portal, your application, **Bot**, **Privileged Gateway Intents**, **Message Content Intent**.
3. **Invite link**: `https://discord.com/oauth2/authorize?client_id=<application>&scope=bot&permissions=2252126234414160`,
   exactly the permissions Cataly uses (Manage Channels, View Channels, Send Messages, Read Message
   History, Add Reactions, Connect and Speak for voice calls, Create Public Threads, Send Messages
   in Threads, Manage Threads, Pin Messages; the ops panel pins its message with it and works
   unpinned without). Setup
   reads the bot's servers every 3 s until it joins (10 minutes at a terminal; `--wait 5m` in a
   script, none by default). With several servers it asks which (`--guild <id>`).

Then the defaults, each applied only where the config says nothing yet:

| What | Default | Flag |
|---|---|---|
| Owner | the application's owner (the team's owner for a team application) | `--owner <id>` |
| Channels | the text channels `#cataly` (your talks with Cataly) and `#cataly-ops` (the [status panel and alerts](#ops)) are reused, missing ones created inside a category named `Cataly` (found by that name in any letter case, such as `CATALY`, else made once; an existing channel is never moved, and no category is made when no channel is to be created; a new channel takes the category's permissions); no other channel is touched. Cataly's channel the file already names (`[discord] home`, or its one watched channel) and a `cataly-ops` destination already in the file are kept by their IDs, even renamed, and then no channel is created for them. Only when Discord says such a channel is gone (unknown channel) does setup say so, create it again and point the file at the new one; when Discord cannot be read, setup stops and changes nothing. A channel made again goes in the category the other one the file names sits in, under whatever name you gave that category; only when that one is outside a category does setup look for `Cataly` by name. A `cataly-ops` destination given by name, or not on Discord, is kept as it is | |
| Work-session forum | the forum `#cataly-work`, where each [work session](#work) opens as a post tagged with where it stands (진행 / 확인 필요 / 끝남, or In progress / Needs you / Done in English, after `[hub] language`): a watched forum that already carries these tags is kept whatever its name, else a forum of that name is reused, else one is created in the `Cataly` category like the channels above. Setup adds the forum to `channels` and makes `#cataly` the `home` when several channels are watched. When Discord refuses the forum (a server without forums, for one), setup says so and carries on without it; work sessions then open threads on your messages, and a later run tries again | |
| Cataly | the model OMP starts with (`omp config get modelRoles`) | `--model provider/id`, `--cwd` |
| Remote approvals | on: OMP's permission requests get buttons; only your presses count | `--approvals on\|off` |
| Bot profile | Cataly's avatar and banner on the bot (`PATCH /users/@me`) and the avatar as the application's icon (`PATCH /applications/@me`), each only where there is none or still the one Cataly set; your own images are kept, including one you chose in chat with Cataly (`avatar.set`: an image attached to your own message, taken only from Discord's CDN, recorded in `discord-profile.json` as your choice) | `--profile` re-applies Cataly's |
| Home backup | to `<gh login>/cataly-home`, private, created if absent, when `gh` is logged in (see [Home backup](#home-backup)) | `--backup on\|off`, `--backup-repo owner/name` |
| Jobs | `[jobs.health]` and `[jobs.pressure]` with their defaults, notices to `#cataly-ops`, unless a job of that kind exists | |
| Service | the user service, enabled and started (see [`cataly service enable`](#cataly-service-enable)); only for an installed release, and not once you turned it off (`[setup] service = false`) | `--service on\|off` |
| Voice | on for a first Discord setup with a private OpenAI key file; otherwise text chat works without voice. Voice runs on OpenAI's GPT-Live, or Google's Gemini Live with `--voice-provider gemini`. Existing installations keep their setting. `--voice off` saves the opt-out and keeps the other keys. See [Voice](#voice). | `--voice on\|off`, `--voice-provider openai\|gemini`, `--voice-channel <id\|name>`, `--voice-daily-minutes <n>`, `--voice-cap-usd <usd>`, `--voice-key-file <path>` |

Setup then shows one short summary (a `+` marks what this run changes; it also shows whether
browser and computer use are on, from `[cataly] eval` and `[work] eval`) and asks once; nothing
changes before you say yes. `--yes` says yes in a script; without it and without a terminal setup
only reports. A run on a configured machine shows what is set and changes nothing. Setup records
which avatar and banner it set in `discord-profile.json` in the state folder, so it can tell them
from images you set yourself.

On yes it creates the missing channels, sets the bot's images, prepares the home backup, writes the
config file, enables the service, and asks a running hub to reload. It writes the config without
touching anything else: comments, other keys and unknown keys stay, only the lines it manages
change. It snapshots the file (identity and SHA-256), re-checks the snapshot just before an atomic
replace (or a create that never overwrites), and reads the file back; your own edits made
meanwhile are never clobbered. `--expect <hash>` refuses a file whose SHA-256 is no longer the one
a `--json` report showed as `before`, for scripts that edit an existing file.

`--json` never asks and prints one report: `file`, `action` (`create`, `update`, `keep`),
`applied`, `before` and `after` digests, `valid`, `summary` (each line with `change`), `discord`
(`stage`, bot, application, `message_content`, `invite`, `guilds`, `guild`, `channels`, `owner`
with its source), `backup`, `sources` (each setting below with its value and where it comes from)
and `notes`. A step that still needs you ends the run with exit status 1, `discord.stage` naming
it (`token`, `intent`, `guild`, `channels`, `owner`) and `discord.next` saying what to do.

Setup runs the Discord steps unless the config or the flags name only a Telegram or Slack owner.
These flags write their keys as given:

| Setup option | Key it writes |
|---|---|
| `--log-level` | `[hub] log_level` |
| `--omp` | `[omp] path` |
| `--discord-token-file` | `[discord] token_file` |
| `--telegram-token-file`, `--telegram-owner`, `--telegram-group`, `--telegram-topic` | `[telegram] token_file`, `owner`, `group`, `topic` |
| `--slack-token-file`, `--slack-owner` | `[slack] token_file`, `owner` |
| `--model` (`provider/id`), `--cwd` (absolute folder) | `[cataly] model`, `cwd` |

A new file also gets `[hub] log_level = "info"` and `[omp] path = "omp"`.

### `cataly service enable`

Writes and starts the user service (systemd user unit on Linux, launchd agent on macOS). It runs
`$XDG_DATA_HOME/cataly/runtime/cataly hub` (by default `~/.local/share/cataly/runtime/cataly hub`) for an
`install.sh` install, and the binary inside the platform package (`…/node_modules/cataly-<platform>/cataly hub`)
for an npm or Bun install. The first refresh after upgrading an older install switches it to the
stable executable path. `cataly service refresh`, which update runs, keeps that path thereafter. A service
does not see your shell's environment, so it:

- sets `[omp] path` to the absolute path of OMP when the config names it bare;
- writes one `PATH=` line into the unit, made of the folders where `omp`, `bun`, `gh`, `git` and
  the Tern executable are found now, then `/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin`;
  repeats and folders with `:`, `"`, `\` or control characters are left out. The line is printed;
- keeps absolute `XDG_CONFIG_HOME`, `XDG_STATE_HOME` and `XDG_DATA_HOME` values from the current
  environment in both the systemd unit and launchd agent, so the hub uses the same config, store
  and program folder. OMP child processes also follow these XDG homes from the shell.
  Unset, empty and relative values are ignored; explicit service commands refuse absolute non-UTF-8
  values before writing the definition. Refresh captures these values again;
- reads provider keys from `secrets/service.env` next to the config file (owner-only, mode `600`).
  A new file gets each `[sessions] credentials` name found in your current environment as
  `NAME=value`, and the others as commented lines to fill in. An existing file is never changed;
  the names it lacks are printed. Restart the service after editing it.

On Linux, a shell-only custom `XDG_CONFIG_HOME` remains unsupported. The shell and systemd user
manager must agree on the config home: the unit is written below the shell's config home, but the
manager searches its own. The unit's `Environment=` line cannot change where the manager looks.
Rolling back to a version without XDG preservation can also remove these settings on refresh.
Automatic update/rollback still does not pass non-UTF-8 environment values to its refresh subprocess.

On macOS, refresh boots the launchd agent out and bootstraps the rewritten one, since launchd reads
an agent only when it is bootstrapped. When launchd refuses the rewritten agent, refresh puts the
previous one back, bootstraps it and fails with launchd's message; if that one is refused too, the
message says the service is not loaded and gives the `launchctl bootstrap` command that loads it.

macOS privacy grants belong to the executable's identity as well as its path. After the first refresh
you may need to approve Accessibility or Files and Folders again for the new path. Future releases must
also use the same Apple Developer ID team and signing identifier; unsigned or ad-hoc signed builds can
still require another approval. Cataly's signed download checksums do not provide an Apple identity.

## Value formats

- **Duration**: a string of whole numbers with units `s`, `m`, `h`, `d`, summed: `"30s"`, `"5m"`,
  `"1h30m"`, `"2d"`. No decimals, no bare numbers.
- **Discord ID**: a string with the decimal ID, such as `"100000000000000001"`.
- **Model**: `provider/id`, such as `"anthropic/claude-sonnet-4-5"`; no spaces.
- **Path**: where a key says *absolute*, a relative path is an error.
- **Name** (jobs and destinations): 1 to 128 letters, digits, `.`, `@`, `_` or `-`, starting with a
  letter or digit.

---

## `[hub]`

| Key | Type | Default | Allowed | What it does | Setup |
|---|---|---|---|---|---|
| `log_level` | string | `"info"` | `error`, `warn`, `info`, `debug` | Detail of `logs/hub.log`. Changes on reload. | `--log-level` |
| `language` | string | `"ko"` | `ko` (Korean), `en` (English) | Your one language (DESIGN A19): every fixed text Cataly writes to you, such as the [update notice](#update-and-usage), uses it unless you give your own wording. | |

```toml
[hub]
log_level = "info"
language = "ko"
```

## `[setup]`

What `cataly setup` remembers between runs. You rarely edit it by hand.

| Key | Type | Default | Allowed | What it does | Setup |
|---|---|---|---|---|---|
| `backup` | boolean | `true` | | `false` once you turned the [home backup](#home-backup) off before it existed; a plain re-run then leaves it off instead of offering it again. | `--backup off` writes `false`; `--backup on` (or `--backup-repo`) sets it back to `true` and plans the backup |
| `service` | boolean | `true` | | `false` once you turned the user service off with setup; a plain re-run then leaves it off instead of enabling it again. `cataly service disable` does not change it. | `--service off` writes `false`; `--service on` sets it back to `true`, and so does `cataly service enable` |

```toml
[setup]
backup = false
```

## `[omp]`

| Key | Type | Default | Allowed | What it does | Setup |
|---|---|---|---|---|---|
| `path` | string | `"omp"` | an absolute path, or a command name without `/` looked up on `PATH` | The OMP executable the hub starts sessions with. | `--omp` |

```toml
[omp]
path = "/home/me/.bun/bin/omp"
```

## `[sessions]`

Settings for every OMP session the hub starts, including Cataly and work sessions.

OMP's `eval` tool runs Python and JavaScript cells, and OMP's browser and computer-use helpers
run inside it. Both runtimes, including on remote workers, use `[cataly] eval` and `[work] eval`:

- `on` (the default): the overlay turns both kernels on (`eval.py: true`, `eval.js: true`) and
  sets no approval for eval, so it asks exactly when your OMP approval settings ask: under OMP's
  default (`tools.approvalMode: yolo`) a cell runs without asking, and with your own
  `tools.approval.eval: prompt` or a stricter `tools.approvalMode` it asks as below. A work
  session's subagents run eval when your OMP settings let them run it unasked.
- `ask`: as `on`, and the overlay also sets `tools.approval.eval: prompt`, so every cell waits for
  your approval, whatever your OMP approval mode, and no approval covers the next cell. The
  approval shows the cell's code. The approval for Cataly goes where its other approvals go (a
  Discord card with `[discord] remote_approvals`, otherwise `cataly chat answer <dialog-id>
  <answer>`). In a work session, only you can approve through its thread's card (with
  `remote_approvals`), or by running `cataly work answer <key> <dialog-id> '{"value":"Approve"}'`.
  Cataly can deny the approval, but cannot grant it. A work session's subagents cannot be asked,
  so OMP refuses their eval calls.
- `deny`: the overlay sets `eval.py: false`, `eval.js: false` and `tools.approval.eval: deny`, so
  neither eval nor its helper instructions are advertised. Cataly and work sessions are told to name
  `eval = "on"` to you when a task needs a browser or the desktop.

Look-only work sessions always deny. Each way `archive.enabled: false` keeps eval's archive prelude
(past sessions) off. OMP lets `PI_PY` and `PI_JS` outrank the overlay and reads them from `.env`
files (the working tree's included) when they are unset, so every launch sets both last to the
overlay's own value (`1` with `on` or `ask`, `0` with `deny`); a Tern tab's inherited values, a
`.env` file or a `credentials` entry of the same name cannot change it. The overlays are written
once per hub run, so a change of `eval` takes effect when the hub restarts (`cataly config reload`
alone does not change it).

Risk of `on` and `ask`: a cell runs with your user's rights, outside the shell rules, so the shell
veto's spend guard (rule 0) does not see what it runs. It can drive the browser you are logged in
to and, when you turned on OMP's computer use (`computer.enabled`), your desktop. With `on` and
OMP's default approvals nothing asks first; with `ask`, read the code on each approval before you
press it.

Debug and LSP remain offered when enabled in your OMP
configuration; your approvals still apply. Owner-installed MCP servers and extensions are trusted, and
their live non-stock tools are reported at startup.
These controls are not a sandbox: provider credentials and same-user stored OMP authentication remain
usable by hosted code. See [the safety limits](../DESIGN.md#92-accidental-spend-guards-fallback-allowed).

| Key | Type | Default | Allowed | What it does |
|---|---|---|---|---|
| `cap` | integer | `8` | 1–32 | Live OMP sessions at most, all roles together. |
| `superkit_auto_update` | boolean | `true` | | After the owner enables Superkit, fetch and install verified stable releases. `false` keeps the existing installation without making release requests. |
| `credentials` | list of strings | `[]` | environment variable names: upper-case letters, digits, `_`, not starting with a digit, not starting with `CATALY_` | Variables passed from the hub's environment to OMP (provider keys). Nothing else is passed. A name the hosted policy pins (`PI_PY`, `PI_JS`) gets the overlay's value instead. |
| `extra_flags` | list of strings | `[]` | `--name` or `--name=value` only | Extra OMP command-line flags. Refused: flags the hub sets itself (`--mode`, `--session-dir`, `--resume`/`-r`, `--continue`/`-c`, `--restore`, `--fork`, `--print`/`-p`, `--goal`, `--plan`, `--approval-mode`, `--auto-approve`, `--yolo`, `--cwd`, `--config`, `--model`, `--thinking`, `--append-system-prompt`, `--system-prompt`, `--tools`, `--no-session`), `--extension`, and anything starting with `approval` or containing `approve`. |
| `spend_phrases` | list of strings | `[]` | any; matched case-insensitively, blanks dropped | Extra phrases that mark an OMP dialog as an offer to spend money, beside the built-in ones. Such dialogs are never accepted for you. |
| `runtime` | string | `"headless"` | `headless`, `tern` | Where new sessions on this machine run. Work sessions on remote workers always run headless, independent of this setting. A stored session keeps the runtime selected when it started. |
| `tern` | string | `"tern"` | non-blank; absolute path or name on `PATH` | The Tern executable, used for sessions on this machine when `runtime = "tern"`. |
| `tern_session` | string | none (the session shown) | any non-blank name | The Tern session new blocks open in. |

```toml
[sessions]
cap = 6
credentials = ["ANTHROPIC_API_KEY"]
extra_flags = ["--no-skills"]
```

### Managed Superkit

The gateway checks the [official Superkit releases](https://github.com/dbc-hbin/omp-superkit/releases)
at startup and every ten minutes while managed Superkit and `superkit_auto_update` are on.
Cataly verifies the release, extracts it with a 64 MiB limit, and tests loading it in stock OMP
without a model request before switching versions. The hub log records
the installed version or why a candidate was refused. If no compatible release has been
installed, Cataly starts sessions without managed Superkit.
An SSH worker needs access to official GitHub release and source endpoints to fill its cache.
Cataly accepts [GitHub immutable releases](https://docs.github.com/en/code-security/concepts/supply-chain-security/immutable-releases)
and the publisher's mutable releases that name an exact Git commit. For a mutable release, Cataly
compares tracked files against that commit, checks generated Python against its pinned upstream
source, and rechecks the tag and ZIP digest before loading and again before activating. Generated
frontend references and data, including model-readable instructions, are trusted as official
publisher content covered by the ZIP digest; Cataly does not independently reproduce them.
A failed verification does not replace the last verified version.

Send `/superkit on` or `/superkit off` in a watched Discord room or an admitted Telegram
conversation. Discord offers the command in its command picker when the app takes interactions on
the Gateway. Telegram also accepts `/superkit@your_bot on`. In Slack, mention the bot with
`/superkit on` or `/superkit off` in an admitted conversation. For a native Slack slash command,
configure `/superkit` on the Slack app, grant the `commands` bot scope, and reinstall the app in
the workspace. You can also ask the lead directly, for example, “Turn off Superkit for Cataly” or
“카탈리 슈퍼킷 꺼 줘.” Only the configured owner can change the setting, even on a relay that
admits messages from other members.

Managed Superkit is off until the owner enables it. Upgrading an unchanged installation does
not contact GitHub for Superkit or load a cached copy. An explicit on or off choice survives
upgrades and restarts. Changes take effect the next time Cataly starts
an OMP process, including a resumed session. Existing sessions keep their loaded revision.
The switch does not change independently installed OMP extensions, and look-only work sessions do
not load managed Superkit. Loading the package does not activate `/super` or `/superstack`.

With Superkit on, the lead can select a workflow for authorized work in a compatible headless lane.
Examples include `super-plan` for a plan and `super-research` for an investigation that needs
independent sources. You do not have to type either command. The lead uses the `workflow` field of
`work.open` or `work.send`; ordinary messenger text does not execute an OMP command. An existing
lane lists the workflows it can accept in `work.status`. The selection does not change what it
may do or approve.
The same field can select a one-turn magic keyword: `superstack` for procedure selection,
`orchestrate` for coordinated implementation, `workflowz` for independent batches, or `jevify`
for rubric-based bulk classification. A quoted keyword is not a request to activate it.

## `[cataly]`

With this section, the hub keeps one standing chat session for Cataly. Without it, Cataly
has no chat session to answer messages.

| Key | Type | Default | Allowed | What it does |
|---|---|---|---|---|
| `model` | string | **required** | `provider/id` | Cataly's model. |
| `thinking` | string | OMP's default | `off`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`, `auto` | Thinking level. |
| `cwd` | string | `~/cataly-lead` | absolute path | Working folder for a new chat session. Unset, Cataly works in its own folder `~/cataly-lead`, made (owner-only) when a new chat session first starts there, so its files, and what keys on the working folder (project rules, memory tools), never mix with your home folder's. On resume, Cataly keeps the folder recorded in its session (a real folder you own), even if this setting or the default has changed. Cataly's stream jobs run in this folder when set, else in the folder of the chat session Cataly resumes, else in `~/cataly-lead`. |
| `session_id` | string | none | any non-blank | Cataly resumes exactly this earlier conversation, even behind newer ones; if it cannot, Cataly is held, never replaced. `cataly chat start --fresh` is refused while it is set. |
| `instructions` | string | none | absolute path to an owner-only file | Role instructions appended to Cataly's system prompt. Cataly's name and personality, set in chat with `persona.set` on your message, live in one block of this file marked `<!-- cataly persona`; the rest of the file stays as you wrote it. The name must be a word of that message and the personality text whole sentences or whole lines of it, copied word for word (a fragment such as the part after a comma is refused), so Cataly adds nothing of its own; Cataly then shows you the saved words. They reach Cataly when its session next starts. |
| `autostart` | boolean | `true` | | Start Cataly when the hub starts. |
| `work_threads` | string | `"work"` | `work`, `cataly` | Who takes your messages in a work session's Discord thread. `work`: the session that owns the thread; two sessions claiming it hold the message. `cataly`: Cataly receives it with a line naming the work session, answers you in the thread, and passes the session its part with `work.send`, even when it is busy. Replies and presses answering Cataly's questions go to Cataly either way. With `cataly` the thread is Cataly's: the hub posts none of the work session's reports or last words there; they wake Cataly instead, which decides what you read there. Cataly's answer to the message a work session's thread was started from goes into that thread after its kickoff, not into the channel as the reply. Every work session alert reaches Cataly too, besides those you are told. |
| `idle_sleep` | duration | `"2h"` | `"0s"` (off), or `"5m"` to `"720h"` | Put Cataly to sleep after it has been fully idle this long: no turn running, no message waiting for it or in doubt, no open question or approval card, no open work session and no message of yours still unanswered with a reminder to come (reminders reach Cataly only while it is awake). Quiet notes that wait for its next turn do not keep it awake; they go with its first turn after it wakes. The hub then stops Cataly's OMP the orderly way (never during a turn) and keeps its session. A message that would start a turn (yours, an urgent event, a work session report, `cataly chat send`) resumes the same session and is delivered once it is accepted. `cataly chat stop` and `cataly chat start` work as usual when Cataly is asleep, and an update keeps it asleep. |
| `answers` | string | `"final"` | `final`, `tool` | How Cataly answers your messages. `final`: the hub posts the final message from the turn your message started and the text of later turns after it. `tool`: Cataly posts no turn text by itself; each message handed to Cataly says to answer it with its tool (`cataly` op `answer`), which posts it the same way (split, into the thread started from your message), settles the owed reply and can add follow-ups. Unanswered messages still bring reminders. A change applies from your next message: a message already handed keeps the way it was handed with, so the turn text of one handed with `tool` is never posted, also after a change back to `final`. Either way, a turn started only by notices (a work session report or alert, a watched job's line) answers none of your messages, and its text is not posted: Cataly tells you with its tool, in the room the matter belongs to. |
| `eval` | string | `"on"` | `on`, `ask`, `deny` | Cataly's OMP `eval` tool (browser and computer use). `on`: offered, and it asks only when your OMP approval settings ask. `ask`: offered, and every cell waits for your approval. `deny`: hidden and refused. Applies after a hub restart. See [`[sessions]`](#sessions) for what each sets and the risk. |
| `stop_words` | list of strings | `[]` (off) | at most 16, each 1–32 characters on one line; matched whole, ignoring case and surrounding blanks | A message of yours that is exactly one of these, with no file, stops the turn under way instead of reaching anyone: in a work session's thread that work session's, elsewhere Cataly's. It is not handed on, it is taken once however often the messenger delivers it, and a reply says what was stopped or that nothing was running. It stops only a turn that was already running when you sent it (one waiting on a question or approval included), and only when it reaches Cataly less than a minute after you sent it, also when it comes late over a lost connection; a turn that started after you sent it (after a restart, for one), or a stop that comes over a minute late, stops nothing, and the reply asks you to send it again. A session in a terminal (`runtime = "tern"`) is not stopped this way; stop it at its terminal. Nothing else is stripped: on Telegram `/stop@your_bot` is not `/stop`. Stopping keeps the conversation; it ends only the turn under way. |

Memory uses your OMP `memory.backend` setting; Cataly does not enable a backend for you. Fixed
facts belong in `instructions`. At the first updated hub start, an existing `profile.md` is
copied there once, preserving its original bytes and archives. If no file was configured,
Cataly creates a private `lead-instructions.md` in its state directory and adds its absolute path
to whichever section configures Cataly (`[cataly]` in a new file). Later edits to that file remain
yours; the profile is not imported again.

```toml
[cataly]
model = "anthropic/claude-sonnet-4-5"
thinking = "medium"
cwd = "/home/me/work"
idle_sleep = "2h"
stop_words = ["/stop", "멈춰"]
```

Starting and resuming Cataly. These limits are fixed, not settings:

- One start attempt has 60 seconds from launching OMP until its conversation is confirmed (ready,
  protocol and two matching identity readbacks), plus up to 30 seconds to close an attempt that
  failed. At 15 seconds, Cataly is not held yet: you get one message saying it is still starting.
- Only an attempt that ran out of time, whose OMP was proven gone, is tried again, on the same
  conversation, after 1, 2, 4, 8 and 16 seconds, within one 5-minute recovery that a hub restart
  continues rather than restarts.
- Anything else holds Cataly: an OMP that exits or answers wrongly before it is ready, a
  conversation file that is missing or does not pass the resume check, an earlier OMP that may
  still run, or the 5 minutes spent. The conversation, its work and your waiting messages are
  kept; nothing is replaced or deleted, and a hold stays over hub restarts and updates. You get
  one message in your home room, in `[hub] language`, with the reason. After fixing the cause run
  `cataly chat start` to resume the same conversation; `cataly chat start --fresh` starts a new
  one only if that is what you want. `cataly chat status` and `cataly health` show the target,
  the attempt, the last cleanup and lease answer, the inbox counts and, while held, the same text.
- Without `session_id`, Cataly starts a new conversation on first use and rolls over at
  56 MiB. The hub waits for a running turn and any dialog to finish, saves a handoff with the
  messages still awaiting a reply, then starts a new conversation on the same runtime and in the
  same folder. The old transcript stays on disk, and the hub can make the same handoff on startup
  if the old file is already too large to resume. New messages wait; written deliveries are not
  replayed into a different conversation. A pinned conversation is never replaced automatically.
- After a fresh start you asked for fails, the old conversation stays recorded and held until you
  choose `cataly chat start --fresh` (try fresh again) or `cataly chat start` (resume the old one).
- Messages wait, untouched, until the conversation is confirmed, and then go once. A message
  written to Cataly just before its OMP stopped is looked up in the whole conversation file.
  It is written again, once at most and under its original ID, only when the complete file proves
  it never arrived; a file that ends mid-entry or cannot be read proves nothing, so the message is
  reported in doubt instead (`cataly chat inbox` lists it, and you decide). Your own messages from
  Discord, Telegram or Slack are the exception: one in doubt is written once more under its
  original ID, so it may reach Cataly twice but is never lost, and its room never waits for it.
- Cataly uses the `cataly` tool's ops `inbox` and `inbox.confirm` to review uncertain messages
  and confirm only those found in their original transcript. The shell's administrative commands
  stay restricted. `relay.recover` can reopen one room held for a legacy uncertainty or
  transcript search failure, without replaying its message; it releases no other hold.

## `[fallback]` (moving to OMP)

A 0.2.10 `[fallback]` still works in this version: the hub writes it into its OMP overlay as
`retry.modelFallback: true`, `retry.fallbackRevertPolicy: cooldown-expiry`, and your `on` and
`chains` as `retry.fallbackOn` and `retry.fallbackChains`, as 0.2.10 did. `cataly config check`
warns once and names those four OMP keys. Move the values into your OMP settings and delete
`[fallback]`; the next version no longer reads it. Without `[fallback]`, hosted sessions follow
your OMP `retry.*` settings unchanged. `cataly setup --fallback-on` and `--fallback-chain` are
gone; `model.set` sets only the model.

Cataly's `NO_REDEEM` overlay still blocks automatic reset redemption. This is not a spending
cap: an explicit reset, metered fallback, or already-enabled overage can cost money.

## `[discord]`

The Discord bot: where its token is, and intake (which messages reach Cataly). Intake runs only
when both `owner` and `channels` are set; setting one without the other is an error.

| Key | Type | Default | Allowed | What it does | Setup |
|---|---|---|---|---|---|
| `token_file` | string | `secrets/discord-token` | absolute path | The bot token file. | `--discord-token-file` |
| `guild` | string | none | Discord ID | Your server. Needed for destinations that name a channel by name, and for voice. | `--guild` |
| `api_base` | string | Discord's API | `http(s)://` on localhost only | Test override of the API address. | |
| `owner` | string | none | Discord user ID | Your account. | `--owner` (default: the application's owner) |
| `channels` | list of strings | `[]` | Discord IDs, at most 256, duplicates dropped | Watched channels, threads, DMs and forums. Can also be set from the [ops panel](#ops)'s 📡 button; a change applies on the running connection. | `#cataly` and the forum `#cataly-work`, found or created |
| `follow_threads` | boolean | `true` | | Also take threads under watched channels. Answers go into owner-started threads and other threads Cataly opens outside work sessions. A thread owned by a work session keeps its kickoff first and Cataly's pointer in the channel; with `[cataly] work_threads = "cataly"` Cataly's answer goes into that thread too, after the kickoff. A definite refusal may move the remaining answer to the channel; an uncertain part stays at its saved destination, even after a restart or closure. Off: answers stay in the channel. | |
| `home` | string | the one watched channel, if there is exactly one | one of `channels` | Where OMP questions go when no request of yours is waiting: a question in a run you started goes to the room your request came from (its thread, when there is one). Questions in a run started only by work session events go to that work session's room when known, otherwise here. Setup also posts its fixed completion greeting here. | `#cataly` when there are several |
| `remote_approvals` | boolean | `false` | | Let you approve OMP permission requests by button, on a card in `[hub] language` with the command (or an eval cell's code) in a code block. A work session's eval approvals get such a card in the work session's thread. Cataly's own tools never ask; other approvals follow your OMP settings. Cataly adds no fixed read-only command list. The card replies to your message that started Cataly's run; in a run that work session events woke, it goes to that work session's thread (else the room it started from); with neither, the request is denied. | `--approvals on\|off` (setup's default: on) |
| `form_default_after` | duration | unset | 1s–1h | Set, an OMP question with one recommended choice takes it after this long. Unset, every question waits for your answer. | |
| `profile` | boolean | `true` | | `cataly setup` puts Cataly's avatar and banner on the bot where the bot has none (or still has Cataly's older ones); an image you set yourself is kept. Off: setup leaves the profile alone. | `--profile` re-applies them |
| `away` | duration | `"3h"` | 1s–720h | You count as back when your message comes this long after your previous one. | |
| `presence` | string | `"online"` | `online`, `auto` | What the bot shows in the member list. `online`: always online, no status text. `auto`: follows Cataly, with its state as the custom status in `[hub] language` (`Cataly: 작업 중`): online while it runs or waits, idle (moon) while it starts, recovers or sleeps, do not disturb while it is held, stopped or failed. A turn starting or ending shows within about 15 seconds (Discord takes few presence updates); a change with no turn behind it (held, starting, asleep) can take up to about 45 seconds while the hub is otherwise quiet. Everyone who can see the bot in any server it shares sees this status. | |

**Work-session forum.** A forum in `channels` that is in `guild` and has a tag for every status
(진행 / 확인 필요 / 끝남, or In progress / Needs you / Done; either language's names are recognised)
is the work-session forum, the one named `#cataly-work` first; `cataly setup` makes `#cataly-work`
so, and one you renamed still counts. A work session opened from your message is a post there only
when the forum shows it to exactly who sees your message (the same server and the same permission
overwrites as the message's channel, or its thread's parent); the post starts with a link to your
message, and its status is the post's tag; your own tags stay, and a post is never archived. From a
channel with other overwrites (a private one, say), a DM, or when there is no such forum or it is
gone, a work session's thread opens on your message and its status shows only on the ops panel's
work-session line. Discord gives a message one thread, so a second work session opened from the same
message gets a thread of its own in that channel instead, whose first post links your message.
Work session thread titles carry no status word (one an earlier version put there comes off at the
next status change).

No longer used: `others`, `others_alert` and `others_drop` (reports of other people's unanswered
messages). They are accepted and ignored; `cataly config check` warns once for each, and they can be
deleted.

```toml
[discord]
owner = "100000000000000001"
channels = ["100000000000000010", "100000000000000011"]
home = "100000000000000010"
```

## `[telegram]`

Intake runs when `owner` is set. IDs may be written as numbers or as strings. Answers and posts go
out with their markdown shown as Telegram formatting (bold, italic, struck, code, code blocks,
links); one Telegram refuses to format is sent again as plain text.

Use a new bot, or one without a webhook: Cataly reads updates by polling, and it stops Telegram
intake when another program has set a webhook for the bot (Cataly never changes it).

| Key | Type | Default | Allowed | What it does | Setup |
|---|---|---|---|---|---|
| `token_file` | string | `secrets/telegram-token` | absolute path | The bot token file. | `--telegram-token-file` |
| `api_base` | string | Telegram's Bot API | localhost only | Test override. | |
| `owner` | integer or string | none | positive user ID | Your account; your DM with the bot is taken. | `--telegram-owner` |
| `group` | integer or string | none | negative chat ID | The one group or supergroup taken besides your DM. | `--telegram-group` |
| `topic` | integer or string | none | positive; needs `group` | The one forum topic of that group taken (`1` is General). | `--telegram-topic` |
| `chats` | list | `[]` | non-zero chat IDs | Further chats the hub may send to. | |
| `profile` | boolean | `true` | | Clear the bot's name at start. | |

```toml
[telegram]
owner = 100000001
group = -1000000000001
topic = 1
```

## `[slack]`

Cataly takes part as the Slack app's bot user, which sees only conversations it is in. Intake runs
when `owner` is set. Only your messages, and those of members in `allow`, are taken.

| Key | Type | Default | Allowed | What it does | Setup |
|---|---|---|---|---|---|
| `token_file` | string | `secrets/slack-tokens` | absolute path | The tokens file (see [Tokens](#tokens-and-keys)). | `--slack-token-file` |
| `api_base` | string | Slack's API | localhost only | Test override. | |
| `owner` | string | none | member ID starting with `U` or `W`, such as `U0123ABCD` | Your account. | `--slack-owner` |
| `allow` | list of strings | `[]` | Slack member IDs | Further members whose messages are taken. | |

No longer used: `role` (the member role through a user token is removed; every Slack account is the
app's bot user, and an `api=xoxp-…` token is refused). The key is accepted and ignored, `cataly
config check` warns once, and it can be deleted.

```toml
[slack]
owner = "U0000OWNER"
```

## `[context]`

Extra lines added to requests sent to Cataly. Both are off by default.

| Key | Type | Default | Allowed | What it does |
|---|---|---|---|---|
| `facts` | boolean | `false` | | Add a line of channel facts. |
| `lookup` | boolean | `false` | | Add lines from earlier conversation in the room. |
| `lookup_days` | integer | `30` | 1–3650 | Stored rows for the lookup are kept this many days. |
| `notes.<relay>:<room>` | string | none | key: `discord:`, `telegram:` or `slack:` followed by the room ID; value: one line, 1–500 characters, no control or direction-override characters | Your one-line note about that room, shown with its requests. |

```toml
[context]
facts = true

[context.notes]
"discord:100000000000000010" = "the release room"
```

## `[voice]`

`[voice]` is the Discord voice assistant. It is off unless `enabled = true`; while off, its other
keys are not read, but a key that is not in the table below is an error at load time either way.
When enabled, a missing or invalid voice key turns voice off and names the
field, but the rest of the configuration still applies. A build without the `voice` feature refuses
`enabled = true` the same way. Voice also needs `[discord] guild` and `[discord] owner`.

The bot joins `voice_channel` when you join it and leaves when you leave. At hub start, after
an update, or after you ask Cataly to restart voice, it joins only if the Gateway shows you there; otherwise
it waits for you. Silence closes only the paid provider session: while you remain in the channel,
the bot stays connected so your next speech can wake it. Holds and minute and spending caps still
govern whether a paid session can start.

Two providers can carry the call, chosen with `provider`:

- `openai` (the default): OpenAI's GPT-Live. The speech model hands facts, status and work to a
  backend model (`backend_model`), which calls the tools. Speech is billed by the minute; the
  backend by its tokens.
- `gemini`: Google's Gemini Live API (`gemini-4-live`). The speech model calls the same tools and
  Google Search itself; there is no backend model. Gemini bills the speech model's tokens by
  modality, audio and text apart, and bills every turn's whole context again, so voice adds up
  each usage report Gemini sends at the `live_prices`, plus `search_price` for each search query.
  Gemini ends a connection after about ten minutes; voice then resumes the session on a new
  connection without a break, and a sliding context window lets a call outlast Gemini's
  15-minute audio session limit. Gemini runs over `websocket` only. The key in `key_file` is a
  Gemini API key from Google AI Studio.

Keys only one provider takes are an error with the other: `backend_model`, `backend_prices`,
`reasoning_effort`, `delegation` and `speech_price_per_minute` are OpenAI's, `live_prices` is
Gemini's.

With `provider = "openai"`, `api_base` can name a gateway that serves the same GPT-Live and
Responses APIs, such as Vercel AI Gateway (`https://ai-gateway.vercel.sh`). Gateways name models
`provider/model` (`openai/gpt-live-1`), which the OpenAI model keys accept. A gateway that runs
GPT-Live with client delegation only takes `delegation = "client"`: GPT-Live then only announces a
delegation, and voice runs `backend_model` itself through the gateway's `/v1/responses` (the same
tools, at most 8 requests per delegation, nothing stored), then returns the answer for GPT-Live to
say. The key in `key_file` is the gateway's key. Gemini model names take no `provider/` prefix.
With a gateway `api_base`, the key and the voice transcript (up to 6000 characters, in the first
backend request of each delegation) go to that third party.

When the key is ready, the first Discord setup previews the call costs and enables voice when
you apply the changes. `cataly setup --voice on` does the same for an existing installation.
Both fill only missing keys; a later run changes only what a voice flag names:

- `provider`: `gemini` with `--voice-provider gemini`; OpenAI otherwise. Naming the other provider
  while voice is on (`--voice-provider openai|gemini`) replaces the models, voice and prices with
  that provider's starting values and removes the keys only the old provider takes, `api_base`
  included; channels, caps and the key file stay.
- `voice_channel`: the voice channel `--voice-channel <id|name>` names (a name that does not exist
  is created), else the server's only voice channel, else the one named `General` or `일반`, else a
  voice channel `Cataly`, found or created.
- `text_channel`: Cataly's home channel.
- With OpenAI: `speech_model = "gpt-live-1"`, `backend_model = "gpt-5.6-luna"`,
  `summary_model = "gpt-6-luna"`, `voice = "marin"`; `backend_prices` and `summary_prices`
  0.25 / 0.025 / 0.3 / 2.0 USD per million tokens (input, cached input, cache write, output),
  `search_price = 0.01`, `speech_price_per_minute = 0.06`. These are the starting values the live
  voice test also uses. Compare them with [OpenAI's price list](https://openai.com/api/pricing/).
- With Gemini: `speech_model = "gemini-4-live"`, `summary_model = "gemini-3.5-flash-lite"`,
  `voice = "Kore"`; `live_prices` 0.75 / 3.0 / 4.5 / 12.0 USD per million tokens (text input,
  audio input, text output, audio output); `summary_prices` 0.3 / 0.3 / 0.3 / 2.5;
  `search_price = 0.014`. Compare them with
  [the Gemini API price list](https://ai.google.dev/gemini-api/docs/pricing).

  The prices only feed the spending cap's estimate, and they are yours to check and correct in
  the file.
- `zone`: the system's time zone.
- `daily_minutes = 30` and `spending_cap_usd = 3.0`, or what `--voice-daily-minutes` and
  `--voice-cap-usd` say.
- `key_file`: the file `--voice-key-file` names, else `secrets/voice-key` when it exists. Cataly
  does not look for a key OMP stores: OMP keeps provider keys in its own credential store and has
  no public command that names a key file without reading the key. If the default key is missing,
  first setup leaves voice off and finishes the rest. Save the key (`chmod 600`), then run
  `cataly setup --voice on`. Explicitly enabling voice without a private key stops setup.

The summary says plainly that calls cost money on your OpenAI or Gemini key and shows the caps. On
yes setup creates the voice channel if one is to be made, checks that voice would start with what
it wrote, and asks a running hub to reload.

Before it enables voice (or moves it with `--voice-channel`), setup reads the bot's permissions
in the chosen voice channel: its roles, then the channel's overwrites. An overwrite may grant
permissions absent from the server roles. If View Channel, Connect or Speak is still missing, it
stops without enabling voice: when an overwrite denies a missing permission, it names the channel
and whose overwrite denies it; otherwise it prints a fresh invite link (inviting the bot again
updates its role's permissions).

| Key | Type | Default | Allowed | What it does |
|---|---|---|---|---|
| `enabled` | boolean | `false` | | Turns voice on. |
| `provider` | string | `"openai"` | `openai`, `gemini` | Who runs the speech session. |
| `voice_channel` | string | **required** | Discord ID | Voice channel to join while you are there. |
| `text_channel` | string | **required** | Discord ID | Text channel for the call's text. |
| `speech_model` | string | **required** | 1–64 letters, digits, `.`, `-`, `_`; with OpenAI also `provider/model` | Realtime speech model. |
| `backend_model` | string | **required** with OpenAI | as `speech_model` | Model that answers (OpenAI only). |
| `summary_model` | string | **required** | as `speech_model` | Model that summarises. |
| `voice` | string | **required** | 1–64 letters, digits, `.`, `-`, `_` | Voice name. |
| `backend_prices` | table | **required** with OpenAI | `input`, `cached_input`, `cache_write`, `output`: USD per million tokens, 0 or more, all required | Prices of the backend model, for the spending cap (OpenAI only). |
| `live_prices` | table | **required** with Gemini | `text_input`, `audio_input`, `text_output`, `audio_output`: USD per million tokens, 0 or more, all required | Prices of the speech model's tokens, for the spending cap (Gemini only). |
| `summary_prices` | table | **required** | `input`, `cached_input`, `cache_write`, `output` as above | Prices of the summary model. |
| `search_price` | number | **required** | USD, 0 or more | Price of one web search (with Gemini, of one Google Search query). |
| `speech_price_per_minute` | number | none | USD, 0 or more | Price of speech per minute (OpenAI only). |
| `reasoning_effort` | string | `"low"` | `minimal`, `low`, `medium`, `high` | Reasoning effort of the backend model (OpenAI only). |
| `delegation` | string | `"responses"` | `responses`, `client` | Who runs the backend model: GPT-Live (`responses`), or voice itself (`client`, for gateways such as Vercel AI Gateway). OpenAI only. |
| `preferences` | string | `""` | any | Your standing preferences for the assistant. |
| `zone` | string | `"UTC"` | IANA zone | Time zone for the daily cap. |
| `daily_minutes` | integer | `30` | 1–1440 | Call minutes per day. |
| `total_minutes` | integer | `0` (no total cap) | 0–4294967295 | Call minutes in all. |
| `spending_cap_usd` | number | `3.0` | above 0 | Spending cap. |
| `idle_close_seconds` | integer | `120` | 1–3600 | Close the paid session after this much silence, staying in Discord while you are there so speech can wake it. |
| `wake_dbfs` | number | `-45.0` | between -120 and 0, exclusive | Sound level that counts as speech. |
| `transport` | string | `"websocket"` | `websocket`, `webrtc` (OpenAI only) | Connection to the speech provider. |
| `api_base` | string | `"https://api.openai.com"`, with Gemini `"https://generativelanguage.googleapis.com"` | URL | Speech provider address. |
| `key_file` | string | `secrets/voice-key` | absolute path | Provider key file. |

```toml
[voice]
enabled = true
provider = "gemini"
voice_channel = "100000000000000020"
text_channel = "100000000000000010"
speech_model = "gemini-4-live"
summary_model = "gemini-3.5-flash-lite"
voice = "Kore"
live_prices = { text_input = 0.75, audio_input = 3.0, text_output = 4.5, audio_output = 12.0 }
summary_prices = { input = 0.3, cached_input = 0.3, cache_write = 0.3, output = 2.5 }
search_price = 0.014
```

No longer used: `[transcribe]` and the `cataly transcribe` command are removed. The section is
accepted and ignored, `cataly config check` warns once, and it can be deleted.

## `[phone]`

`[phone]` lets Cataly phone you through Twilio or 한국AI통신 and OpenAI's GPT-Live when a blocking question goes
unanswered. It is off unless `enabled = true`. The guide is [phone.md](phone.md); the usual way to
fill this section is to tell Cataly "set up phone calls", which writes it with the `phone.setup`
operation and saves the keys into their files.

With Twilio nothing runs between calls: each call opens a listener on `127.0.0.1` and a `cloudflared` quick
tunnel, and closes both when it ends. With 한국AI통신 there is no listener and no tunnel: every
connection goes out from your machine. With `inbound = true` the hub keeps the 070's agent connection open
for incoming message intake. When enabled, `to`, `from` and `call_hours` are required.

| Key | Default | Meaning |
|---|---|---|
| `enabled` | `false` | Turns phone calls on. |
| `provider` | `"twilio"` | The carrier: `"twilio"` or `"koreaaitel"` (한국AI통신, Korean 070 numbers). |
| `inbound` | `false` | 한국AI통신 only: the hub keeps the 070's agent connection and takes unverified messages when caller ID matches `to`; others are refused as busy. Cataly's own calls use the same connection. |
| `to` | none | Your phone number in E.164 form (`+15555550100`). Required when enabled. |
| `from` | none | The carrier number that calls you (the Twilio number or the 070 number), E.164. Required when enabled. |
| `call_hours` | none | Windows when Cataly may call, e.g. `["mon-fri 09:00-21:00", "sat,sun 10:00-20:00"]`. Required when enabled. |
| `avoid_hours` | `[]` | Windows to avoid: only a truly urgent call, with its reason recorded. |
| `never_hours` | `[]` | Windows when Cataly never calls. An escalation waits for the next call time. |
| `zone` | system zone | IANA zone of the windows. |
| `escalate_after` | `"30m"` | How long a blocking question waits in the channel before the call, 0 to 24 hours. `"0s"` calls at once. |
| `call_for` | `[]` | Your own lines about when to call (at most 20 lines of 1 to 300 characters). |
| `skip_for` | `[]` | Your own lines about what never makes a call (same limits). |
| `max_call` | `"30m"` | Longest call, 1 minute to 4 hours. |
| `ring` | `"30s"` | How long it rings before counting as no answer, 10 seconds to 2 minutes. |
| `idle_ask` | `"2m"` | Silence before Cataly asks once whether to hang up, 10 seconds to 30 minutes. |
| `idle_end` | `"1m"` | Further silence after that before the call ends, 10 seconds to 30 minutes. |
| `daily_calls` | `6` | Calls per local day, 0 to 100. `0` means no cap. |
| `others_quiet_hours` | `["daily 21:00-09:00"]` | Windows when Cataly does not call other people, in the callee's zone. No override. |
| `others_max_call` | `"3m"` | Longest call to someone else, 1 to 10 minutes. |
| `others_daily_calls` | `5` | Calls to other people per local day, 0 to 20, apart from `daily_calls`. `0` turns them off. |
| `keep_days` | `30` | Days call records are kept, 0 to 3650. `0` removes each once Cataly has the event. |
| `speech_model` | `"gpt-live-1.1"` | The speech model. |
| `voice` | `"marin"` | The voice. |
| `answer_model` | `"gpt-6-luna"` | The Responses model that reads your answer from the conversation. |
| `name` | by `[hub]` language | How Cataly addresses you on the phone (1 to 40 characters, one line). |
| `language` | `[hub]` language | `"ko"` or `"en"`. |
| `cloudflared` | `"cloudflared"` | Program name or path. Twilio only. |
| `twilio_file` | `secrets/twilio` | Absolute path. Lines `account_sid=AC…` and `auth_token=…` (or `account_sid`, `api_key=SK…` and `api_secret=…`). |
| `koreaaitel_file` | `secrets/koreaaitel` | Absolute path. Lines `account_id=…` and `api_key=…`. |
| `key_file` | `secrets/phone-key` | Absolute path. The OpenAI API key. |
| `api_base` | `"https://api.openai.com"` | OpenAI's address. |
| `twilio_api_base`, `koreaaitel_api_base`, `tunnel` | none | Overrides for tests, which use a loopback address. `tunnel` applies to Twilio only. |

Window syntax is `<days> HH:MM-HH:MM`. Days are `mon` to `sun`, ranges such as `mon-fri`, lists
such as `sat,sun`, `daily`, `*`, `weekdays` or `weekends`; with no days the window is daily. An end
earlier than the start runs past midnight and belongs to the start day. `24:00` is allowed as an
end. `never_hours` beats `avoid_hours`, which beats `call_hours`; any time outside every call
window counts as avoid.

```toml
[phone]
enabled = true
to = "+15555550100"
from = "+15555550101"
call_hours = ["mon-fri 09:00-21:00", "sat,sun 10:00-20:00"]
never_hours = ["daily 23:00-07:00"]
zone = "America/New_York"
escalate_after = "1h"
```

Calls to someone else happen only on your request (see [phone.md](phone.md#calling-someone-else-for-you)); the records keep only the last four digits of their number.

Records are written under the state folder in `phone/` and removed after `keep_days`.

## `[work]`

Defaults for work sessions that Cataly opens and the rules they run under.

| Key | Type | Default | Allowed | What it does |
|---|---|---|---|---|
| `model` | string | OMP's default | `provider/id` | Model of new work sessions. |
| `cwd` | string | none | absolute path | Default working folder of new work sessions. |
| `thread_member` | boolean | `true` | | Add you to work session threads the hub creates. |
| `owner_alerts` | boolean | `true` | | Post work session alerts directly to you in the work session's thread, its original room, or your home room. With `false`, only urgent alerts reach you, and the others go to Cataly. Alerts are worded in your `[hub] language`. |
| `eval` | string | `"on"` | `on`, `ask`, `deny` | The work sessions' OMP `eval` tool (browser and computer use). `on`: offered, and it asks only when your OMP approval settings ask. `ask`: offered, and every cell waits for your approval on a card in the work session's thread; Cataly cannot approve it. `deny`: hidden and refused. Look-only work sessions always deny. Applies after a hub restart. See [`[sessions]`](#sessions). |

Cataly opens a session with the `cataly` tool's `work.open` op. The session starts from your own
message: `origin` (or `thread_from`) names it, and the hub hands on its text as Cataly received it,
with at most one line of Cataly's (`note`). Cataly writes no request of its own; `request` and
`request_file` are accepted with a warning for one version. On the command line you give your
request yourself as `request` text or an absolute `request_file` path, not both. The work session
reports through `cataly_work`.

A work session starts under the same fixed rules as Cataly: 60 seconds per attempt, one notice
if it is still starting at 15 seconds, and retries within 5 minutes when resuming a known session
after a timeout with proven exit. After a hub restart, update or worker reconnection, a work session
resumes its own conversation. If it cannot come back, it is held with the reason and keeps its
record, conversation, messages and worktrees. Ask Cataly to reopen it: the `work.reopen` operation
answers `resumed`, `recovering` (the final result follows in the work session's thread), or `held`.

On your own message, Cataly can close despite unsent work or failed checks, open past the
session or worker cap, or restart a live work session now.
These overrides cite your admitted message, not forwarded text, and do not ask you again.

Closing a work session removes a worktree only when nothing in it would be lost. A worktree with
uncommitted or untracked changes, commits on no remote, or ignored files (build caches and other
ignored output included) is kept and named in the close receipt, as is one whose check fails.
Cataly never deletes kept files or caches by itself: disposing of them is your explicit action,
for example removing the worktree with git once you have looked at it.

When ignored files are all that keeps a worktree (a build's `target/` or `node_modules/`, say),
the close says so and names them, and Cataly asks you. On your own message it then removes that
worktree with those files (`work.clean`). This reaches only a work session that is closed as
done, and only its ignored files: a worktree with an uncommitted, untracked or unpushed change,
uncertain input, or a session that is still open or was stopped is kept as before. So is one
that holds a Git repository of its own, and one where another work session runs, was stopped,
or finished and kept it as its own worktree; remove those with git yourself. Look at the names
first. Git also counts as ignored whatever a `.gitignore` written during the work covers, so a
catch-all pattern there can make new work look like a cache.

A work session's report is text with optional attachments, posted immediately. Its thread post keeps
the report's line breaks and blank lines, with home folder paths as `~`, other local paths removed and
secret-shaped text masked; a report whose secret-shaped text spans a line break posts on one line.
It may name who needs to
reply (`needs: owner` or `needs: cataly`). When a turn ends without a report, the hub posts what the work session last
said in that turn to its thread, once; home folder paths show as `~` and secret-shaped text is
masked, as in the hub's other posts. A turn that made a report posts only the report. With
`[cataly] work_threads = "cataly"` neither posts: each wakes Cataly, and the report's state is
`held: Cataly's thread`. Cataly sees the local paths privately and can choose files from the report's
`To attach with op answer` list for the `attach` field of a normal Discord answer to the owner's
own message. Omitting them posts no files. These references are not snapshots: files must still
exist and pass the normal answer checks in a currently allowed directory. Remote worker PCs cannot
attach files.

On `submit`, Cataly runs the work session's proof in its working directory. For a command, set `argv` and
optionally `expected_exit` (default 0), `pattern` (a regular expression on stdout), and `timeout`
in seconds (default 30). An item such as `{"kind":"owner","text":"Check the exported image"}`
waits for your decision. The thread card shows the results and masked excerpts. Successful proof
closes the work session without an objection period. Failed proof returns to the same session; on an owner
check, only you can finish or send the work back. Closing still protects unsent work and messages.

No longer used: `[work] objection`, `post_kinds` and `post_raw`. `cataly config check` warns
once for each; the hub ignores their values. A 0.2.10 file with `post_kinds = []` or
`post_raw = false` kept work session text out of its threads; its warning says that reports and
last words now post there at once. Replace old pull request, issue, web, or policy checks with a
command or owner confirmation when opening a work session. A work session open at the update with
a stored `file` check still finishes: a bare path passes when it exists where the work session
runs, and a check that also named a hash or a field waits for your confirmation.

No longer used: `[work] max`, `start_budget`, `ceiling_minutes`, `ceiling_tokens`,
`ceiling_cost` and the `[work.identities]` table. `cataly config check` warns once for each, and
they can be deleted. Use `[sessions] cap` to limit sessions.

OMP's own limits apply to every session Cataly hosts: each work session, and Cataly's own chat
session too, which lives for days. They come from OMP's settings (`session.maxCost`,
`session.warnCost`) or from flags in `[sessions] extra_flags`, which reach every hosted session
the same way:

- A cost cap (`session.maxCost`, `--max-cost=1`, a positive USD amount) stops model requests once
  the session has spent that much. Every later prompt of that session that needs a model request
  then ends with OMP's `cost_cap` error until the cap is raised; a slash command OMP answers
  itself still completes.
- A cost warning (`session.warnCost`, `--warn-cost=1`) only warns once; spending goes on.
  For headless work sessions, Cataly forwards it as a non-urgent work alert, following
  `[work] owner_alerts`.
- A time limit (`--max-time=1h`, or positive seconds) ends the session's model turns that long
  after OMP started it: the session stays up and answers status requests, but runs no more model
  turns, and a new prompt ends without one.

`cataly config check` warns once when `extra_flags` holds `--max-cost`, `--warn-cost` or
`--max-time`, by flag name: it names the flags found, says they reach every hosted session,
Cataly's own chat included, and that only `--max-cost` stops model requests. Cataly does not
judge the values; OMP itself refuses an invalid one when the session starts. The file stays valid.

When OMP refuses a request at the cost cap, the hub tells you once for that session: in your home
room for Cataly's chat, which cannot answer until the cap is raised, and as an urgent alert in the
work session's thread for a work session. It also catches the cap in a work session's own goal
turns, which answer no message. You hear it again only if the cap is reached after the model
answered again or after the session started again, which includes Cataly's chat waking from sleep
and a hub restart. A message OMP refused at the cap may reach the session once more after a
restart, when its delivery is still being confirmed. To go on:

- If the cap is OMP's `session.maxCost`, raise or remove it in OMP's settings. OMP uses the new
  value from the session's next request; nothing needs a restart.
- If it is `--max-cost` in `[sessions] extra_flags`, change it and run `cataly config reload`
  (a running session keeps the flags it started with), then restart the session: `cataly chat
  stop` and `cataly chat start` for Cataly's chat; for a work session, ask Cataly to restart it.

A session in the terminal runtime (`runtime = "tern"`) shows the cap in its terminal only; the hub
does not tell you. If you roll back to 0.2.10, remove `--max-cost` from `extra_flags`; that
version only accepts the cap from its lane settings.

No longer used: `[work.oversight]` (`enabled`, `first_reminder`, `second_reminder`, `stall`,
`busy`, `quiet`, `sweep` and `thread_quiet`) belonged to the removed reminders and stall and stuck
alerts. The keys are still accepted and ignored; `cataly config check` warns once for each, and
they can be deleted.

`[work.shell]` (`deny` and `allow`) is retired. It is accepted and ignored, even with old invalid
patterns; `cataly config check` warns once. The built-in spending rule still applies to every
session. Work session records keep the retired fields for one version so rollback can read them.

```toml
[work]
model = "anthropic/claude-sonnet-4-5"
```

## Coordination: `[coord]`

Worker-offline queued launches.

`[coord.planner]`: the planner itself is removed; only `queue_expiry` remains.

| Key | Type | Default | Allowed | What it does |
|---|---|---|---|---|
| `queue_expiry` | duration | `"24h"` | 1h–720h | A queued launch expires after this. |

No longer used: `notes_hour` and every other key under `[coord.planner]`, and `[coord.slots]`, `[coord.review]`,
`[coord.events]`, `[[coord.publish]]` and `coord.board`, belong to removed features (the planner,
named slots and `cataly slot`, PR review, merge check and work session event commands, published files,
the work session board). They are accepted and ignored; `cataly config check` warns once for each, and
they can be deleted. The ops panel is unaffected.

```toml
[coord.planner]
queue_expiry = "24h"
```

## `[outgoing]`

Checks on text the hub sends. Text with an unfilled `{field}`, a placeholder word or a banned
character is refused and the reason names what matched.

| Key | Type | Default | Allowed | What it does |
|---|---|---|---|---|
| `placeholder_words` | list of strings | `[]` | any; matched case-insensitively | Words that must not appear (`TODO`, `lorem`). |
| `banned_characters` | list of strings | `[]` | each exactly one character | Characters that must not appear. |

```toml
[outgoing]
placeholder_words = ["TODO", "lorem ipsum"]
banned_characters = ["—"]
```

## `[limits]` (no longer used)

This section is accepted with one warning and ignored, including all nested keys.
`cataly limits` is replaced by `omp usage`. Quota alert jobs and the ops
panel's usage view remain. The panel reuses fetched usage for five minutes; quota jobs fetch
fresh usage on each tick. While the lead is asleep or stopped and no work session is open, both
reuse it until it is 15 minutes old (a quota job's `every`, if longer); `cataly job run` and the
panel's refresh button still read as before.

## `[health]`

| Key | Type | Default | What it does |
|---|---|---|---|
| `ignore` | list of strings | `[]` | Check names left out of the health status and the `health` job, such as `bridge`, `omp`, `config`, `discord.token`, `host`, `job.<name>`, `file.<path>`. |

Each check reports `ok`, `info` or `warn`, and a warning names its fix:

| Check | Warns when | Fix it names |
|---|---|---|
| `config` | the file on disk is invalid and not applied | fix the file, then `cataly config reload` |
| `omp` | the OMP found cannot host sessions | install OMP 19.1.1 or newer, or set `[omp] path` |
| `bridge` | OMP's extension folder does not link this version's bridge | `cataly status --install` |
| `discord.token`, `telegram.token`, `slack.token` | a messenger is configured but its token file is missing, empty or not owner-only | put the token in that file, mode `600` |
| Cataly (`lead` is the unchanged check ID for `ignore` and machine-readable output) | a messenger is configured but there is no `[cataly]`: messages wait with nobody to answer | `cataly setup --model provider/id`, then `cataly config reload` |
| `job.<name>` | a scheduled job has had no good tick for twice its cadence | `cataly status jobs` and the hub log |
| `file.<path>` | a file watched by a `health` job is missing or older than its limit | check the path in the health job |
| `host` | the enabled `pressure` job last found free memory or free disk low (or unreadable) | free some memory or disk; the ops panel shows the numbers |

```toml
[health]
ignore = ["bridge"]
```

## `[update]`

Each newer stable release is announced once, never one you rolled back from. The notice only
tells you; say "update" to Cataly, or run `cataly update`, and it installs (it restarts a running
hub on the new version; see the README). A build without a compiled-in release key checks the
release's signature with the public key in `CATALY_RELEASE_KEY` (64 hex digits). An update you ask
Cataly for gets the hub's own value, so set it where the hub runs (for a service, in
`secrets/service.env`).
After the hub first runs a different version than its previous run, it says once that it was
updated (or rolled back) and which sessions it resumed; an ordinary restart says nothing. Both go
out like any job post (no mentions) and are not sent to Cataly as work. Without `destinations`
they go to your home room: the `[discord]` home channel, else the `[telegram]` group (and topic)
or your DM. With neither, they stay in the event log; for Slack, name a destination.

**Going back a version.** Some releases upgrade the store so a conversation cannot be lost (0.2.7
keeps Cataly's resume anchor there), and a binary older than that upgrade cannot open it.
`cataly rollback`, an update or install that switches versions, and `install.sh` over an existing
install check this first, before the hub is stopped or any file switched: a version that cannot
read the store is refused (exit status 6). Releases without a reader report use their exact known
schemas: 0.2.0–0.2.5 read 9 and 0.2.6 reads 10; an unknown release fails closed. The message says which version cannot read the store
and the way out: stay on the current version, or restore the store copy the hub made in
`<state>/backup/` before that upgrade (its path is named when one exists; conversation since then
is not in it). Updates keep no store copy of their own; when the hub made none, the message says
so. An `install.sh` or a binary already published (0.2.6 and earlier) does not have this check. If
one of them is used to go back, the older hub refuses to open the store and does not start: nothing
in the store is lost. Install the current version again to get the hub and the conversation back.

| Key | Type | Default | Allowed | What it does |
|---|---|---|---|---|
| `update.check` | boolean | `true` | | Daily check for a newer stable release; off means no request is ever made. |
| `update.first_after` | duration | `"10m"` | 1s–24h | First check after the hub starts. |
| `update.api_base` | string | GitHub's API | localhost only | Test override. |
| `update.template` | string | see below | fields `{current}`, `{latest}`, `{url}`; `{{`/`}}` for braces | The notice wording; line breaks are kept. |
| `update.updated_template` | string | see below | fields `{previous}`, `{latest}`, `{sessions}` | The wording after an update; a rollback keeps its default. |
| `update.destinations` | list of strings | your home room | names from `[destinations]`, `log` | Where the notice and the update message go instead. |

Default notice, in `[hub] language` (`ko`, then `en`):

```text
새로운 버전이 나왔습니다, 주인님! "업데이트해"라고 말씀해 주시면 바로 설치하겠습니다.
{current} -> {latest} {url}

A new version is out, Master. Say "update" and I will install it.
{current} -> {latest} {url}
```

After an update and after a rollback, `{sessions}` says how Cataly came back and which work
sessions run again, such as `Cataly를 이어서 열었습니다. 작업 세션 2개를 이어서 열었습니다: a, b.`.
If Cataly is held, the notice says why and how to resume it. The message waits up to a minute
for the sessions. A session still recovering is reported as recovering, not as a final result,
such as `Cataly는 이전 대화를 복구하는 중입니다(대화와 작업은 보존됨).`; once it settles (at most
one 5-minute recovery later) a second message to the same
place gives the final result: `{latest} 업데이트 후 세션 최종 결과: {sessions}` (in English,
`After the update to {latest}: {sessions}`). `cataly update` itself prints the same recovering or
final line.

```text
{latest} 버전으로 업데이트했습니다. 주인님, 감사합니다!
{previous} -> {latest}
{sessions}

{latest} 버전으로 되돌렸습니다.
{previous} -> {latest}
{sessions}

Updated to {latest}. Thank you, Master!
{previous} -> {latest}
{sessions}

Rolled back to {latest}.
{previous} -> {latest}
{sessions}
```

```toml
[update]
check = true
# template = "Cataly {latest} is out (you have {current}): {url}"
# destinations = ["phone"]
```

---

## `[ops]`

The ops room, `#cataly-ops` after setup: one status panel and the few alerts worth a ping, kept
apart from your talks with Cataly. Events a job routes to this destination are not posted as
lines; the panel words them, in `[hub] language`, and the event log keeps them as before.

| Key | Type | Default | Allowed | What it does |
|---|---|---|---|---|
| `destination` | string | `"cataly-ops"` when that is a Discord destination | a Discord destination in `[destinations]`; `""` turns the room off | Where the panel and alerts go. |
| `mute` | duration | `"1h"` | 1m–24h | How long the mute button silences new alerts. |
| `banner` | string | none | absolute path, or from your home folder as `~/…` | A PNG or JPEG image for the panel's banner, up to 8 MiB; 1024×341 (3:1) fits best. Unset shows the embedded artwork. |
| `thumbnail` | string | none | absolute path, or from your home folder as `~/…` | A PNG or JPEG image for the alerts' thumbnail, up to 8 MiB; 512×512 fits best. Unset shows the embedded artwork. |
| `alerts.pressure` | boolean | `true` | | Post when the host is low on memory or disk (`host.low`). |
| `alerts.quota` | boolean | `true` | | Post when a provider limit reaches an alert level (`quota.level`), is on its way to run out before its reset (`quota.pace`), or OMP dropped a login (`quota.login_expired`). |
| `alerts.jobs` | boolean | `true` | | Post when a job routed here fails twice in a row. |
| `alerts.backup` | boolean | `true` | | Post when a backup is refused (`backup.refused`). |
| `alerts.github` | boolean | `true` | | Post GitHub news: `github.pr`, `github.notification`, `pr.feedback`, `pr.check_failed`, `pr.merged`. |
| `alerts.mail` | boolean | `true` | | Post new items of an `items` job, such as a mail watch (`items.new`). |

**The panel** is one Discord [Components V2](https://discord.com/developers/docs/components/reference)
message: created once with its banner, pinned when the bot may pin (the Pin Messages or
Manage Messages permission; without it the panel stays unpinned and its last line says so), and
then edited in place: at most once a minute when something shown changed (a state, a reason, the
colour, a count, a job, a recent event), and at most once every 15 minutes when only the moving
numbers did (load, free memory and disk, usage shares and reset times); 🔄 shows them at once. It
follows the [board](#coordination-coord) rule otherwise. After an uncertain create it is never
posted again: it stays in doubt until Cataly names the message it found (board destination
`panel:<channel id>`).
The accent colour of its container is the worst state: green when all is fine, amber when
something is worth a look (a limit of a provider a live session uses at 90 % or more, a job with a
failure, Cataly in error or recovering), red when it needs you (Cataly held by OMP's usage
limit or for the owner, a job failing twice or waiting for your ack). The host's figures and a
spent limit of a provider no live session uses do not change the colour. From the
top it shows:

- the banner;
- a small "Cataly status" line with the last update as a relative time, then the state as a
  headline (🟢 All fine, 🟡 Worth a look, 🔴 Needs you); amber and red name every reason on the
  line below, the most serious first (`작업 실패 (github)`, `anthropic limit 100%`), then the mute
  while alerts are muted;
- 🖥️ host: load bar and per cent, free memory and disk, and live sessions (Cataly and the
  work sessions), as numbers only (load and memory rounded to 5 %); a host low on memory or disk is told
  by its alert, not by the panel's colour;
- 👥 Cataly and work sessions: Cataly's state and model, work sessions running and waiting, workers, and the number of unanswered messages;
- 🔋 usage: one line per provider, by the name OMP reports, with its most used limit, a bar, the
  per cent and the reset time, and the 📊 details button beside it;
- 🛠️ jobs: all fine, or which jobs need attention;
- 📮 recent: the last three events routed here (busy and ready changes left out), with relative
  times;
- 🎙️ voice, with Discord voice on;
- the buttons, then the version in small print.

Buttons, for the owner only (anyone else gets a private refusal): 📊 details (a private reply
with every limit), 🔄 refresh (once a minute at most), 🔕 mute (silences new alerts for `mute`;
while muted it turns green and unmutes; the panel keeps updating), 📡 watched channels, and Models.

**Models** opens a private list of the running sessions, including Cataly. Select a session to see its current
model and suggestions from the hub configuration and that session's OMP host. You can also enter
an exact `provider/id` with an optional thinking level such as `:high` or `:auto`. Cataly verifies
the idle session before saving and sends the result privately. A Tern session can switch to an
upstream such as `openrouter/provider/model@vendor` when OMP confirms the route. Headless OMP
can keep the active upstream or switch to the upstream configured on a catalog model.

Cataly reads `[cataly]` on its next start. A work session reads its saved model. An explicit thinking level
also applies on restart. A bare model clears Cataly's saved thinking override. OMP uses its default
for a new conversation and restores the recorded level when it resumes an existing one. Reopen
Models if the process restarts or the selected conversation changes.

Cataly's model changes three ways: Models changes it live and saves it to the configuration;
`cataly chat model` changes it only in the running session; the owner's `model.set` saves it
only for the next start. Saved changes use the section that already configures Cataly.

**📡 Watched channels** opens a private channel picker (text and forum channels, up to 25) with
the watched channels already chosen. On submit the hub first asks Discord, once per newly picked
channel and within 2 s in all, whether the bot may view it and read its history; if not, the
whole pick is refused with the channel and the missing permission named, and nothing changes.
Then it writes `[discord] channels` into the file as it is at that moment, keeping your other
lines, and moves `home` to a watched channel when it would no longer be one (or sets it when
several channels are now watched and it was unset). Leaving `#cataly-work` out stops work sessions from
opening their posts there.
The result is checked as `cataly config check` does and applied as `cataly config reload` does;
a result that is not valid, or a file that cannot be written, changes nothing and is reported. A
new channel is read from the moment the change was applied (a message sent meanwhile is caught
up), its threads as `follow_threads` says; a dropped one stops being read at once, and messages
of it still queued are dropped. With more than 25 watched channels the picker shows the first 25
and keeps the rest. Only `[discord] owner` may submit it, and only from `[discord] guild`; the
folder holding the file must be owner-only, as setup makes it.

A watched channel the bot cannot read, when intake starts, when the channels change or later,
leaves intake alone with one `relay.held` notice naming the missing permission; the other
channels are read as before. It is checked again at the next start or channel change.

**The images** are Cataly's own unless `banner` and `thumbnail` name yours: PNG or JPEG, told by
the file's first bytes rather than its extension, at most 8 MiB each (under Discord's upload
limit), uploaded under the matching extension so Discord shows them. A file that is missing,
unreadable, too large or not a PNG or JPEG is not a configuration error: the embedded image is
uploaded instead, the hub logs the reason once, and `cataly config check` names it as a warning.
The files are looked at on each pass of the panel (at least every 30 seconds) and read again when
one changed on disk (another file, length or modification time), so an image replaced on disk
reaches the panel already posted, with its attachment uploaded again, within a minute; a
configuration change reaches it at the next pass after `cataly config reload` or a restart.

**Alerts** are small embeds with the thumbnail, each kind at most once an hour and none while
muted. One whose condition clears (`host.cleared`, `backup.clean`, the job working again) is
edited to show it resolved and when, instead of a new post.

```toml
[ops]
mute = "30m"
banner = "~/skin/panel-banner.png"
thumbnail = "~/skin/panel-thumb.jpg"
alerts = { github = false }
```

---

## `[workers.<name>]`

Other machines (or other OS users) that run work sessions for this hub over SSH. `cataly worker add`
writes a section; `cataly worker remove` takes it out. Enrolment, the forced command and the
security boundary are described in `docs/design/workers.md`.

| Key | Type | Default | Meaning |
| --- | --- | --- | --- |
| `destination` | string | required | `user@host` or `user@[IPv6]`, without the port; with `tailscale`, the host is the tailnet IP |
| `port` | integer 1-65535 | `22` | The worker's sshd port; a pin on another port is `[host]:port` |
| `name` | string | the section name | The name shown (the tailnet machine name with `tailscale`) |
| `tailscale` | bool | `false` | `worker doctor` checks the address again with `tailscale ip` |
| `repos` | list of strings | `[]` | Git origins (normalised to `host/owner/name`): placement evidence and doctor checks |
| `work` | integer 1-8 | `1` | Remote work sessions at once (`cataly worker add --work <n>`) |
| `check` | duration 1m-24h | `"10m"` | How often the hub checks the worker while no work session keeps it connected: it connects, reads its versions, OS, load, free memory and disk, and closes the connection again. The panel shows the result; the worker's details button checks at once |

Files: the hub's key `<config>/secrets/worker-<name>` (0600), the pins `<config>/known_hosts`,
the hub ID `<config>/hub-id`. On the worker: `<config>/worker.toml` (`omp` path and `PATH`, written
by `worker init`) and the root `<state>/worker/<hub id>/`. Worker states are kept in the store as
coordination documents of kind `worker` (no schema migration).

Work sessions on a worker: `work.open` takes `worker = <name>` (Cataly sets it only from evidence). The
worker keeps one bare clone per Git origin under `<root>/repos/` and a worktree per work session under
`<root>/lanes/<key>`, at a commit that must be on the origin; the session file stays under
`<root>/sessions/`. Remote starts use the worker's `work` cap and always run headless, independent
of the hub's `[sessions] runtime`; recovery and reopening keep the runtime stored with the session.
`repos` is placement evidence, not an allow-list.

For work without a checkout, pass `"workspace": "empty"` and an explicit `worker` name, and omit
`cwd` and `worktree`. Cataly ignores `[work] cwd` for this open and starts OMP in
`<root>/lanes/<key>/work` on the worker. The directory, its files and the exact OMP session are
kept when the work session closes, and reopening resumes them there. The worker's state
filesystem must support user extended attributes (`user.*` xattrs) on directories; the open fails
with that reason otherwise. Proof commands run in that directory on the worker. Run
`cataly worker update <name>` from the hub if the worker reports that it lacks empty workspace
support.

```toml
[workers.linux-box]
destination = "dev@100.101.102.103"
port = 2222
name = "linux-box"
tailscale = true
repos = ["github.com/vntrevx/cataly-core"]
work = 1
```

---

## `[destinations.<name>]`

Where job events go besides the store and the event log. The name `log` is reserved: it is the
built-in local destination and may be listed in a job's `destinations`. Every destination needs
`kind`.

| Kind | Keys | Allowed |
|---|---|---|
| `command` | `argv` (**required**) | non-empty list of non-empty strings. The command runs with the event as JSON in the `CATALY_EVENT` environment variable. |
| `discord` | `channel` (**required**) | a channel or thread ID, or a channel name (`#name` or `name`) when `[discord] guild` is set |
| `telegram` | `chat` (**required**), `topic` | `chat`: non-zero chat ID; `topic`: 1–2147483647. Both as an integer or a string, as in `[telegram]` |
| `slack` | `channel` (**required**), `thread` | `channel`: `<workspace>/<conversation>`, such as `T0123ABCD/C0456EFGH`; `thread`: a message timestamp such as `1700000000.000100` |

```toml
[destinations.phone]
kind = "discord"
channel = "100000000000000012"

[destinations.pager]
kind = "command"
argv = ["/usr/local/bin/notify"]
```

## `[jobs.<name>]`

Every job has `kind` and these common keys:

| Key | Type | Default | Allowed | What it does |
|---|---|---|---|---|
| `kind` | string | **required** | `cron`, `once`, `probe`, `github`, `pr`, `quota`, `backup`, `health`, `items`, `pressure` | What the job is. |
| `enabled` | boolean | `true` | | Off keeps the job but never runs it. |
| `dry_run` | boolean | `false` | | Trial mode: command jobs run with `CATALY_DRY=1`, and the job keeps its state apart from live runs; that trial state is discarded when `dry_run` is turned off. |
| `timeout` | duration | `"30s"` for command jobs; per kind below for owner jobs | 1s–24h | Time limit of a run, or of one tick. |
| `destinations` | list of strings | `[]` | names of `[destinations.*]`, or `log` | Where the job's events go. |
| `templates` | table | built-in wording | keys: event names of this job; values: text with `{field}` slots (`{{` / `}}` for literal braces) | Your own wording per event. |

Command jobs (`cron`, `once`, `probe`) also run with `CATALY_JOB=<name>` set.

### Command jobs

| Kind | Keys | Allowed |
|---|---|---|
| all three | `argv` (**required**), `cwd` (**required**) | `argv`: non-empty list of non-empty strings, no shell; `cwd`: absolute path |
| `cron` | `cron` (**required**), `zone` (**required**) | five-field cron with month and weekday names, lists, ranges, steps (`?` is not supported); an IANA zone. A local time skipped by daylight saving does not fire; a repeated one fires once. An expression that never fires is refused. |
| `once` | `at` (**required**) | an instant with seconds and offset, such as `2026-12-01T09:00:00Z` |
| `probe` | `every` (**required**), `fire`, `skip_identical` | `every`: 30s–24h; `fire`: `change` (default: on the first success after a failure) or `every` (each success); `skip_identical`: boolean, default `false` |

Events: `cron` and `once` emit `run.done`, `run.skipped`, `run.broken`; `probe` emits
`probe.fired`, `probe.error`, `probe.recovered`, `run.broken`.

| Event | Template fields |
|---|---|
| `run.done` | `job`, `outcome`, `exit`, `signal`, `timed_out`, `bytes`, `log`, `scheduled` |
| `run.skipped` | `job`, `count`, `reason` |
| `run.broken` | `job`, `run`, `started` |
| `probe.fired` | `job`, `bytes`, `log`, `scheduled` |
| `probe.error` | `job`, `reason`, `run`, `log` |
| `probe.recovered` | `job`, `errors` |

```toml
[jobs.nightly]
kind = "cron"
cron = "0 3 * * *"
zone = "Europe/Berlin"
argv = ["/home/me/bin/nightly.sh"]
cwd = "/home/me"
timeout = "10m"
destinations = ["phone", "log"]        # "phone" from the [destinations.phone] example above
templates = { "run.done" = "{job} finished: {outcome}" }
```

### Owner jobs

Built-in kinds. Each ticks every `every`, the first tick when the job is registered. All of them
emit `job.failed` (fields `job`, `reason`) and `job.recovered` (`job`, `failures`) besides their
own events. A failure on the server's side or on the way to it (HTTP 408, 429 or 5xx, a time
limit, a network error) is tried again on the next tick and reported only when it happens twice
in a row, the count that opens an `alerts.jobs` alert; any other failure (a 404 or 401, a bad
setting) is reported at once. `job.recovered` follows only a reported failure.

| Kind | `every` default | `every` minimum | `timeout` default |
|---|---|---|---|
| `github` | 3m | 1m | 3m |
| `pr` | 3m | 1m | 3m |
| `quota` | 5m | 2m | 30s |
| `backup` | 30m | 5m | 10m |
| `health` | 2m | 1m | 60s |
| `items` | 30m | 5m | 60s |
| `pressure` | 60s | 30s | 30s |

The maximum `every` is 24h for all.

#### `github`: watch repositories

Discovers the newest pull requests of watched repositories and authors through `gh`, follows them,
and reports participating notifications (mention, team mention, review requested) once each.
Your own activity is never reported as someone else's.

| Key | Type | Default | Allowed | What it does |
|---|---|---|---|---|
| `repos` | list of tables | **required** | each `{ repo = "owner/name", authors = [...] }`; `repo` required (letters, digits, `-`, `_`, `.`), `authors` optional logins | Repositories to watch, optionally only PRs by these authors. |
| `notifications` | boolean | `true` | | Report participating notifications for watched repositories. |
| `gh` | string | `"gh"` | | The `gh` executable. |
| `login` | string | read once from `gh` | | Your GitHub login. |
| `bots` | list of strings | `[]` | | Bot logins that count as you. |
| `emails` | list of strings | `[]` | | Commit emails that count as you. |

Events: `github.pr` (`repo`, `number`, `title`, `state`, `author`, `url`),
`github.notification` (`repo`, `reason`, `title`, `kind`), and the `pr.*` events below.

#### `pr`: follow named pull requests

Follows the PRs you ask Cataly to follow: new feedback from someone else, newly failed checks,
pushes, merge, close and reopen. Keys: `gh`, `login`, `bots`, `emails` as for `github`.

Cataly can follow a PR for a work session, with that session's key and optionally a thread
(`discord:<thread>`, or `none`; by default the session's own thread, else the room it started
from, as its alerts). While the session is open, the PR's urgent events (all but `pr.baseline`)
also go there, and each event of the PR carries `lane` and `thread` among its fields. Following
again replaces the session and thread and keeps the start; unfollowing ends both. A PR followed
for no work session, or for one that is closed or gone, goes to the job's destinations only.

Each tick asks GitHub once (one `gh api graphql` call for all followed PRs) which open ones changed
since they were last read: state, head, comments, reviews, review threads and the checks of the
head. Only a changed PR is then read in full, with six `gh api` calls, and what is reported comes
from that read alone. An unchanged PR is read in full every 30 minutes all the same, and when the
one call fails every open PR is read in full on each tick, as before, for the next hour.

Events: `pr.baseline` (`pr`, `title`, `state`), `pr.feedback` (`pr`, `author`, `what`, `excerpt`,
`url`), `pr.check_failed` (`pr`, `check`, `conclusion`, `head`), `pr.pushed` (`pr`, `authors`,
`count`, `old`, `new`, `rewritten`), `pr.merged` (`pr`, `commit`), `pr.closed` (`pr`),
`pr.reopened` (`pr`).

#### `quota`: provider usage alerts

Warns once when a provider limit rises past an alert level, and says once when it falls back below
every level (after its window resets). Usage never holds a session start; `omp usage` and the
ops panel show every limit.

| Key | Type | Default | Allowed | What it does |
|---|---|---|---|---|
| `providers` | list of strings | `[]` (all OMP reports) | | Providers watched. |
| `levels` | list of integers | `[70, 85, 95]` | 1–100, at least one; sorted, duplicates dropped | Alert levels in per cent. |

`hold` (before 0.2.4) no longer does anything. It is still accepted and ignored, and
`cataly config check` warns about it; delete the line. The hub no longer removes it at start
(it did from 0.2.4 to 0.2.9, keeping `config.toml.before-0.2.4`).

Events: `quota.level` (`limit`, `provider`, `account`, `percent`, `window`, `reset_in`),
`quota.recovered` (`limit`, `provider`, `account`, `percent`), `quota.login_expired` (`provider`,
`since`), `quota.pace` (`limit`, `provider`, `account`, `percent`, `window`, `reset_in`,
`runs_out_in`).

`quota.pace` comes once in a limit's window when, at the average rate of the window so far, the
limit is used up before the window resets: it says how much is used, how long until the reset
and in how long the limit runs out. It reads a rate only once a quarter of the window has passed,
and only for a limit that reports its window and reset time; paid extra usage is not judged. It
is the early warning: it comes only while the limit is below every level in `levels`, whose own
alerts tell the rest.

`quota.login_expired` comes once for each login OMP dropped by itself, as `omp usage` lists it: an
OAuth login whose refresh failed or that the provider revoked, with no working login of the same
account. Sessions on that account fail until someone signs in again with `omp login`. The event
names the provider and how long ago OMP dropped the login, never the account. A login lost again
after it came back is reported again. `providers` limits this as it limits the levels.

#### `backup`: commit and push a folder

Stages every change in a git working tree, scans it for secrets (built-in token shapes and your
patterns) and for files over the size limit, and only then commits and pushes. Never force-pushes,
rewrites history or pulls. A refusal commits nothing and names files and rule, never the matched
text. The config file and `secrets/` inside the tree are refused unless git ignores them.
An unchanged tick retries a pending push and also pushes commits missing from the configured backup
remote and branch, recovering interrupted ticks even when no pending push was recorded. It compares
HEAD with `refs/remotes/<remote>/<branch>`, which each successful push updates: HEAD equal to or an
ancestor of it is backed up; a missing ref triggers the push; a repository with no HEAD has nothing
to push. The working branch's upstream is not used and need not be configured.

| Key | Type | Default | Allowed | What it does |
|---|---|---|---|---|
| `dir` | string | **required** | absolute path | The working tree. |
| `name` | string | **required** | | Commit author name. |
| `email` | string | **required** | | Commit author email. |
| `remote` | string | `"origin"` | | Remote pushed to. |
| `branch` | string | `"main"` | | Branch pushed to. |
| `patterns` | list of strings | `[]` | regular expressions | Your secret patterns. |
| `max_file_mib` | integer | `50` | 1–4096 | Largest file committed, in MiB. |
| `include_cataly` | boolean | `false` | | Before each tick, copy the config file and a consistent store snapshot into the tree (the home backup). |

Events: `backup.refused` (`files`, `rule`), `backup.clean` (`commit`),
`backup.push_failed` (`reason`).

##### Home backup

`cataly setup` backs up the state folder to a private GitHub repository when `gh` is logged in, by
default `<your gh login>/cataly-home` (`--backup-repo owner/name` picks another; `--backup off`
leaves it out, and when no backup exists yet setup remembers that as `[setup] backup = false`, so a
later plain run does not offer it again until `--backup on`). It reads your `gh` login and the repository; a public repository is refused, and a
missing one is created private once you say yes. Setup makes the state folder a git working tree whose
`.gitignore` keeps token files, secrets, keys and the live database out, sets the remote, and adds
`[jobs.home]` with `kind = "backup"`, `dir` = the state folder, `remote = "origin"`,
`branch = "main"`, your GitHub name and no-reply email, and `include_cataly = true`.

#### `health`: report problems

Runs the same checks as `cataly health` and reports a warning only after `strikes` consecutive bad
ticks, then its clearing once. Checks in `[health] ignore` are skipped. The `host` check is told
as `host.low` and `host.cleared`; every other check as `health.problem` and `health.cleared`.

| Key | Type | Default | Allowed | What it does |
|---|---|---|---|---|
| `strikes` | integer | `2` | 1–5 | Consecutive bad ticks before a problem is reported. |
| `files` | list of tables | `[]` | each `{ path = "<absolute>", max_age = "12h" }`; `max_age` 1m–8760h, default 12h | Files that must have changed within `max_age` (check `file.<path>`). A path listed more than once, here or in another health job, is one check against its shortest `max_age`. |

Events: `health.problem` (`check`, `detail`), `health.cleared` (`check`), `host.low` (`cause`:
`disk`, `memory` or both; `detail`), `host.cleared`.

#### `items`: new items from a command (mail watch)

Runs your command each tick. It prints one item per line: an identity, a tab, a title (at most 100
lines, 64 KiB). Each identity not seen before is reported once; the first tick only records what is
there. The command runs at most 60 s and never longer than `timeout`.

| Key | Type | Default | Allowed | What it does |
|---|---|---|---|---|
| `argv` | list of strings | **required** | non-empty, no shell | The command, such as a mail search. |
| `cwd` | string | `"/"` | absolute path | Its working folder. |

Events: `items.new` (`job`, `id`, `title`).

#### `pressure`: host memory and disk

Measures the host: each tick it records whether free memory (or container headroom) or free disk
is below its floor, or unreadable. The `health` job's `host` check reports that once as `host.low`
and its end once as `host.cleared`; when no `health` job is enabled, the pressure job sends those
two events itself. The ops panel shows the load, memory and disk as numbers. Low memory clears once
free memory is 5 percentage points above `min_free_memory` (half the room left above a floor
higher than 90), low disk once free disk is 8 GB above `min_free_disk_gb`, so a value near a floor
does not flip it every tick. Neither floor gates session starts.

| Key | Type | Default | Allowed | What it does |
|---|---|---|---|---|
| `min_free_memory` | integer | `10` | 0–100 | Free memory (and container headroom) share, in percent, below which memory is low. |
| `min_free_disk_gb` | integer | `16` | 0–1000000 | Free disk in GB below which disk is low. |
| `disk_path` | string | your home folder | absolute path | File system checked for disk space. |

No longer used: `alert_load`, `ready_load` and `max_sessions` (the load notices, the ready and busy
notices and the pressure session maximum are removed; `[sessions] cap` limits sessions), and the
templates `pressure.alert`, `pressure.clear`, `pressure.ready` and `pressure.busy`. They are
accepted and ignored, `cataly config check` warns once for each, and they can be deleted.

```toml
[jobs.host]
kind = "pressure"
min_free_disk_gb = 30
```

# Measurements

The figures behind the targets in `DESIGN.md` 2.3, by milestone.

# Milestone 1

## Part A

Machine: Linux 7.0.0 x86_64, 16 cores, local disk. Toolchain 1.100.0, `cargo build --release`
(`lto = "thin"`, `codegen-units = 1`, `strip = "symbols"`, `panic = "unwind"`). Measured 2026-11-25 on a
temporary state directory and socket; the real user state was never touched.

| Measure | Result | Target (DESIGN 2.3) |
| --- | --- | --- |
| Hub idle resident memory, ten timed (cron) jobs configured, 10 s after start | 7.0 MiB (`VmRSS` 7112 kB) | ≤ 30 MiB total (no relays yet) |
| Hub start to control socket answering `status` | 57 ms first start (store created and migrated), 15-20 ms warm starts | ≤ 150 ms |
| `cataly status` round trip over 100 calls (process start, connect, request, reply, print) | p50 3.3 ms, p99 7.2 ms | p50 ≤ 20 ms |
| Release binary size (linux-x64 glibc, stripped) | 4,395,480 bytes (4.2 MiB) | none set |

Hub-side figures from `cataly stats` in the same run: control request handling p50 134 µs, p99 293 µs;
store commit (WAL, `synchronous=FULL`, one fsync) p50 8.3 ms on this disk.

## Commands used

```sh
cargo build --release
R=/tmp/cy-measure; rm -rf $R; mkdir -p $R/{home,config/cataly,state,run}; cd $R
for i in $(seq 1 10); do printf '[jobs.t%s]\nkind = "cron"\ncron = "%s 3 * * *"\nzone = "Europe/Berlin"\nargv = ["true"]\ncwd = "/"\n\n' $i $i; done > config/cataly/config.toml
chmod 600 config/cataly/config.toml
export HOME=$R/home XDG_CONFIG_HOME=$R/config XDG_STATE_HOME=$R/state XDG_RUNTIME_DIR=$R/run
B=<repo>/target/release/cataly
# start to socket answering, five starts (the first creates the store)
for n in 1 2 3 4 5; do s=$(date +%s%N); $B hub & P=$!; until $B status >/dev/null 2>&1; do :; done
  e=$(date +%s%N); echo "start_to_status_ms=$(( (e-s)/1000000 ))"; kill -TERM $P; wait $P; done
# idle memory
$B hub & P=$!; until $B status >/dev/null 2>&1; do :; done; sleep 10; grep VmRSS /proc/$P/status
# status round trip, 100 calls
for i in $(seq 100); do s=$(date +%s%N); $B status >/dev/null; e=$(date +%s%N); echo $(( (e-s)/1000 )); done \
  | sort -n | awk '{a[NR]=$1} END {print "status_p50_us="a[50]" p99_us="a[99]}'
$B stats; kill -TERM $P; wait $P
ls -l $B
```

Not measured in part A (see part B below): RSS with all owner jobs, CPU per idle hour, the
reqwest-versus-hyper comparison, incremental debug build time. Still open: macOS figures (CI prints
binary size and idle RSS on `macos-latest`), RSS with relays connected (the Gateway arrives in
milestone 2).

## Part B

Same machine and toolchain, measured 2026-11-25 with the final part-B release binary on temporary state
directories (commands below). The owner-jobs run
configures every owner kind against fakes: `github` and `pr` with the fake `gh`, `quota` with the fake
`omp`, `backup` on a local git tree, `health` with one file check, `items` with a one-line script,
`pressure`; all enabled and live, so each took its first tick at start and the fast ones (pressure 60 s,
health 2 min, github and pr 3 min) kept ticking during the window. Both runs also have the ten cron jobs
of part A and the fake `omp` as `[omp] path`. No relay is connected in milestone 1.

| Measure | Result | Target (DESIGN 2.3) |
| --- | --- | --- |
| Hub idle resident memory, ten cron jobs, 10 s after start | 9.1 MiB (`VmRSS` 9328 kB; 9416 kB after 10 min) | ≤ 30 MiB total |
| Hub idle resident memory, ten cron jobs and all seven owner jobs, 10 s after start | 9.9 MiB (`VmRSS` 10128 kB; 10304 kB after 10 min) | ≤ 30 MiB total |
| Added by all owner jobs | 0.8 MiB (800 kB at 10 s, 888 kB after 10 min) | < 5 MiB |
| Hub CPU time while idle (utime + stime of the hub process, children excluded), 600 s window | 0.09 s without owner jobs, 0.14 s with them: about 0.5 s and 0.8 s per hour | none set |
| Hub start to control socket answering `status`, owner-jobs config, warm | 16-19 ms | ≤ 150 ms |
| `cataly status` round trip over 100 calls | p50 2.7 ms, p99 7.0 ms | p50 ≤ 20 ms |
| Release binary size (linux-x64 glibc, stripped) | 7,955,736 bytes (7.6 MiB), up from 4.2 MiB in part A | none set |
| Incremental debug build of `cataly` after touching one module | 4.7 s | split trigger 30 s (`DESIGN.md` 10.1) |

The binary grew by 3.4 MiB in part B: TLS (rustls, ring's TLS use, webpki roots), hyper, regex and the
owner jobs. The part-A idle figure (7.0 MiB) had no OMP probe, no HTTP stack and no owner code paths.

### reqwest versus hyper (`DESIGN.md` 10.2)

Measured on this machine before `relay::http` was written,
each variant added to the part-A binary with the same release profile, and not repeated here:

| Variant | Binary added | Idle RSS added |
| --- | --- | --- |
| reqwest (`rustls-no-provider`, `json`, no defaults) with ring | +2.57 MB | about +1.8 MiB |
| hyper + hyper-util + http-body-util + tokio-rustls (ring) + webpki-roots | +1.23 MB | about +0.75 MiB |

hyper saves about 1.3 MB of binary and about 1 MiB of resident memory, over the 1 MiB threshold, so
`relay::http` is written on hyper and reqwest is not a dependency.

### Commands used (part B)

```sh
cargo build --release
# For mode in base, owner: sandbox under /tmp/cy-m-$mode with home, config, state, run; fake gh and
# omp taken from tests/support with fixture files; config = [omp] path + ten cron jobs (+ the seven
# owner jobs in owner mode); chmod 600 the config; export HOME and the XDG variables to the sandbox.
$B hub & P=$!; until $B status >/dev/null 2>&1; do sleep 0.01; done
sleep 10; grep VmRSS /proc/$P/status
t0=$(awk '{print $14+$15}' /proc/$P/stat); sleep 600; t1=$(awk '{print $14+$15}' /proc/$P/stat)
echo "cpu ticks $((t1-t0)) at $(getconf CLK_TCK) per second"; grep VmRSS /proc/$P/status
kill -TERM $P; wait $P
# incremental debug build
cargo build; touch src/jobs/owner/quota.rs; time cargo build
```

# Milestone 2 slice 2a (Linux x64, debug hub binary, stock OMP 19.1.1, loopback fake model)

From `tests/contract_session.rs::lead_end_to_end_and_resume` (`CATALY_CONTRACT_OMP=1`), 5 owner messages
through `cataly lead send`, figures from `cataly stats --json`:

| Measure | Result | Target |
| --- | --- | --- |
| Hub RSS with the lead attached (OMP excluded), debug build | 18.4-18.8 MiB | ≤ 30 MiB idle + ≤ 1 MiB per session |
| Wake, hub part: internal `deliver` call to `prompt` line written | p50 22.7 ms, max 27.7 ms | p50 ≤ 5 ms, p99 ≤ 25 ms |
| Prompt written to OMP `agent_start` | p50 5.4 ms | (part of end-to-end 150 ms) |
| Hand-off confirmation: prompt written to entry found in the session file | p50 25 ms, max 92 ms (event-driven checks; ms resolution) | none set |

The wake figure misses its target: it includes two `synchronous=FULL` commits (inbox row, then the
delivery record before the write) and one `get_state` readback. Per DESIGN 7.2 the first remedy is to
batch the admission and delivery-record commits into one; not done in this slice. Release-build and
macOS figures are not measured yet. Release binary: 8.6 MB.

## Wake after closing the slice-2a gaps (2026-11-25, Linux x64, release build, stock OMP 19.1.1)

Same scenario in release (`CATALY_CONTRACT_OMP=1 cargo test --release --test contract_session
lead_end_to_end_and_resume -- --nocapture`), now 40 wakes of an idle lead (each message sent after
the previous turn ended and the lead read back idle), figures from `cataly stats --json`. Three runs:

| Measure | Before (slice 2a, debug, 5 sends) | Now, release, 40 wakes per run | Target |
| --- | --- | --- | --- |
| Wake, hub part: `deliver` call to `prompt` line written | p50 22.7 ms | p50 8.5 / 8.6 / 8.7 ms; p99 31.2 / 38.2 / 25.3 ms | p50 ≤ 5 ms, p99 ≤ 25 ms |
| Store commit (`synchronous=FULL`, every commit of the run) | p50 8.3 ms (part A) | p50 8.0 / 8.2 / 8.2 ms | none set |
| Prompt written to OMP `agent_start` | p50 5.4 ms | p50 9.1 / 7.3 / 6.3 ms | part of end-to-end 150 ms |
| Hub RSS with the lead attached (OMP excluded), release | 18.4-18.8 MiB (debug) | 10.3-10.6 MiB | ≤ 30 MiB idle + ≤ 1 MiB per session |

The hot path now holds one durable commit (inbox row and delivery record together) and the `get_state`
readback HOST req. 50 requires runs while that commit waits for its fsync. Before the overlap (one
commit, readback after it) the same release run measured p50 12.0 ms, p99 22.3 ms.

**Floor on this disk.** A bare `synchronous=FULL` WAL commit of one 100-byte row (Python's sqlite3,
SQLite 3.45.1, 300 commits in `/tmp` on the same ext4 NVMe volume, 100 % full): p50 8.35 ms, p99
9.73 ms, minimum 7.69 ms. The fsync alone is above the 5 ms target, so p50 ≤ 5 ms is not reachable
with a durable commit on this machine; the hub adds about 0.2-0.4 ms above that floor at p50 (8.5-8.7
ms against 8.0-8.35 ms). Remaining gap to the target: about 3.5 ms, all of it the fsync. The p99 tail
(25-38 ms, max 60-87 ms) was not broken down; the likely causes are waits behind other work on the
same path (an inbox flush, with its confirmation search and own commit, holding the inbox lock when
the message arrives, or another commit queued ahead in the single writer). Weaker durability would
close the p50 gap; DESIGN 7.2 rules it
out, so the target needs a decision by the owner (accept the disk floor, or a faster disk on the
measurement machine). macOS figures are still not measured.

```sh
cargo build --release
CATALY_CONTRACT_OMP=1 cargo test --release --test contract_session lead_end_to_end_and_resume -- --nocapture
python3 - <<'EOF'   # the floor: 300 single-row FULL commits
import sqlite3, time
c = sqlite3.connect('/tmp/cy-floor.db', isolation_level=None)
c.execute('PRAGMA journal_mode=WAL'); c.execute('PRAGMA synchronous=FULL')
c.execute('CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)')
s = []
for _ in range(300):
    t = time.perf_counter(); c.execute('BEGIN IMMEDIATE')
    c.execute('INSERT INTO t (v) VALUES (?)', ('x' * 100,)); c.execute('COMMIT')
    s.append((time.perf_counter() - t) * 1000)
s.sort(); print(s[149], s[296], s[0])
EOF
```

Release binary after these changes: 8,688,376 bytes.

## Slice 2b: Discord intake to the lead (2026-11-25, Linux x64, release build, stock OMP 19.1.1)

`CATALY_CONTRACT_OMP=1 cargo test --release --test contract_discord -- --nocapture --test-threads=1`:
the hub's lead runs stock OMP on the loopback fake model, intake talks to the fake Discord Gateway and
REST server (`tests/support/discord.rs`); 40 wakes of an idle lead, one slow turn with a follow-up,
5 op-7 reconnects. Figures from `cataly stats --json` at the end of the run.

| Measure | Result | Target |
| --- | --- | --- |
| Wake end to end: Gateway frame read to OMP `agent_start` (`discord_wake_latency`, 41 wakes) | p50 36.1 ms, p95 64.8 ms, p99 77.0 ms, max 109 ms | p50 ≤ 150 ms, p95 ≤ 300 ms |
| Of which hub `deliver` call to `prompt` line written | p50 9.3 ms, p95 15.0 ms | p50 ≤ 5 ms (see the disk floor above) |
| Of which prompt written to `agent_start` | p50 8.5 ms, p95 13.8 ms | none set |
| Reconnect (op 7) to catch-up complete (6 connects) | p50 28.3 ms, max 367 ms (the first connect) | none set |
| Hub RSS, Discord connected and the lead attached, idle after the run (OMP excluded) | 12.5 MiB (13,066,240 bytes) | ≤ 30 MiB idle |
| Release binary (`cargo build --release`, stripped) | 9,700,888 bytes (9.25 MiB; slice 2a: 8,688,376) | none set |

The debug build of the same run: wake p50 40.1 ms, p95 48.6 ms; RSS 22.8 MiB. The remaining wake time
above the hub and OMP parts (about 18 ms at p50) is intake before `Lead::deliver`; it was not broken
down, but it holds two `synchronous=FULL` commits (arrival, then hand-off record) at the 8 ms disk
floor measured above. The release binary grew by
0.97 MiB with the Gateway (tokio-tungstenite, its handshake only), intake, questions and the form
reader. `strings target/release/cataly | grep relay_after_arrival` finds nothing: the crash-test fault
point is compiled out of release builds. macOS figures are not measured.

## Slice 2c: bridge, lead records, owner jobs with Discord (2026-11-25, Linux x64, release build, stock OMP 19.1.1)

`cargo build --release`, then `CATALY_CONTRACT_OMP=1 cargo test --release --test contract_discord --
--nocapture --test-threads=1`: the lead runs stock OMP with the bridge linked, on the loopback fake
model; intake on the fake Discord. `rss_with_discord_lead_and_owner_jobs` configures every owner job
kind live (`github` and `pr` on the fake `gh`, `quota` on stock OMP, `backup` on a local git tree,
`health` with one file check, `items`, `pressure`), answers one request, then reads `cataly stats`
after 10 s idle. Figures from one run:

| Measure | Result | Target |
| --- | --- | --- |
| Hub RSS, Discord connected, the lead attached with its bridge, all seven owner job kinds live, idle (OMP excluded) | 13.0 MiB (13,647,872 bytes) | ≤ 30 MiB idle; owner jobs < 5 MiB |
| Hub RSS, Discord and the lead with its bridge, after 40 wakes, a follow-up and 5 reconnects (OMP excluded) | 13.4 MiB (14,004,224 bytes; slice 2b: 12.5 MiB) | ≤ 30 MiB idle |
| Wake end to end: Gateway frame read to OMP `agent_start` (41 wakes) | p50 38.1 ms, p95 52.3 ms, p99 80.8 ms, max 95.0 ms | p50 ≤ 150 ms, p95 ≤ 300 ms |
| Of which hub `deliver` call to `prompt` line written | p50 9.6 ms, p95 13.2 ms | p50 ≤ 5 ms (disk floor above) |
| Reconnect (op 7) to catch-up complete (6 connects) | p50 21.4 ms, max 361 ms (the first connect) | none set |
| Release binary (`cargo build --release`, stripped) | 10,346,616 bytes (9.87 MiB; slice 2b: 9,700,888) | none set |

The two RSS rows are not a controlled comparison of the owner jobs' share (the runs differ in traffic);
the owner-jobs run with everything live is still 13.0 MiB, and part B's controlled figure for all owner
jobs was 0.8 MiB. The binary grew by 0.62 MiB with the
bridge socket, the hub tool, lead records, the digest and unanswered watch and the question panel.
Debug build of the same runs: 24.3 MiB and 24.4 MiB. macOS figures are not measured.

## Slice 3a: lanes (2026-11-25, Linux x64, release build, stock OMP 19.1.1)

Commands: `cargo build --release`; `CATALY_CONTRACT_OMP=1 cargo test --release --test contract_lanes
-- --nocapture --test-threads=1` (three stock-OMP lanes on the loopback fake model, the bridge
linked; `cataly stats` before the first open and once all three run);
`cargo test --release --test lanes -- --ignored --nocapture oversight_cpu` (eight open lanes on the
fake OMP, hub CPU from `/proc/<pid>/stat` over 120 s idle, scaled to an hour);
`cargo test --release --lib -- --ignored --nocapture spend_read_cost` (a generated 10 MiB session
file, 6,381 entries of 1.5 KB text, half of them billed assistant messages; two runs).

| Measure | Result | Target |
| --- | --- | --- |
| Lane start: spawn to kickoff confirmed in the session file (`lane_start_latency`, 3 starts) | p50 778 ms, max 815 ms (OMP's own start to `ready` is about 490-600 ms, slice 2c) | none set |
| Hub RSS added per running lane (OMP excluded) | 0.49 MiB (12,804,096 to 14,331,904 bytes for three lanes) | none set |
| Hub CPU with 8 open idle lanes (oversight sweeps, watches, spend reads) | 0.6 s per hour (2 clock ticks in 120 s; the tick resolution makes this 0.3 to 0.75 s) | none set |
| Spend reading, 10 MiB session file, first read | 10.3 ms and 10.6 ms | none set |
| Spend reading, one appended call after that (incremental) | 12 µs and 13 µs | none set |
| Release binary (`cargo build --release`) | 11,499,416 bytes (10.97 MiB; slice 2c: 10,346,616) | none set |

The CPU figure is with the fake OMP, which emits no events while idle; the same measure with eight
stock OMP lanes was not taken. macOS figures are not measured.

## Slice 3b: coordination (2026-11-25, Linux x64, release build, stock OMP 19.1.1)

Commands: `cargo build --release`; `cargo test --release --test coord -- --ignored --nocapture
planner_pass` (the hub on the fake OMP with no lead, 100 open items, `cataly lane plan` forced
passes, then a held and a waiting `cataly slot`; the pass time is the hub's own `duration_ms` of
each stored run, read from the store; four runs, the last with 6,005 passes, the others with 55,
305 and 2,005); `CATALY_CONTRACT_OMP=1 cargo test --release --test contract_lanes -- --nocapture
--test-threads=1`.

| Measure | Result | Target |
| --- | --- | --- |
| Planner pass over 100 open items, in the hub (ms resolution; 168 kept runs per measurement) | p50 1-2 ms, max 3 ms | none set |
| `cataly lane plan` round trip (CLI start, socket, the pass and its store commits at the 8 ms disk floor) | 18.7-38.7 ms (first five passes of four runs) | none set |
| Hub RSS idle, then with 100 items (first run) | 12.82 MiB (13,443,072 bytes), then 13.09 MiB | none set |
| Hub RSS, 100 items, 55 planner passes, one slot held and one waiting (first run) | 14.28 MiB (14,970,880 bytes); 14.36 MiB after the slots ended | none set |
| Hub RSS over 6,005 passes, sampled every 500 | 14.96, 15.57, 16.05, 16.47, 16.47, 16.52, 16.52, 16.53, 16.54, 16.71, 16.94, 17.16 MiB; store 5.4 MB plus a 4.1 MB write-ahead log | none set |
| Lane start, spawn to kickoff confirmed (`contract_lanes`, 3 starts) | p50 673 ms, max 793 ms (slice 3a: 778, 815) | none set |
| Hub RSS added per running stock-OMP lane (OMP excluded) | 0.54 MiB (13,422,592 to 15,106,048 bytes for three lanes) | none set |
| Release binary (`cargo build --release`) | 12,226,456 bytes (11.66 MiB; slice 3a: 11,499,416) | none set |

The growth seen in the debug build (27.5 to 29.4 MB with items, passes and slots) is the same
warm-up in release (12.82 to 14.36 MiB): items, the first passes and the slot requests each add a
step, then the steps shrink. Over 6,005 passes the RSS held at 16.47-16.54 MiB from pass 2,005 to
pass 4,505, so a pass retains no memory of its own; 2,500 passes at the 1.1 KB per pass of the early
slope would have added 2.6 MiB. The writer's SQLite page cache (2 MiB) and the two readers' (512 KiB
each) fill as the store grows, which matches the warm-up's size. The later rise of 0.6 MiB over
the last 1,500 passes is not explained; with no lead, every pass leaves one undelivered planner
event in the lead's inbox (6,000 at the end, 250 days of hourly passes), and reading that backlog
is the likely cause [inference, not measured]. Slots added nothing measurable. macOS figures are
not measured.

## Milestone 4: Telegram and Slack (2026-11-25, Linux x64, release build, stock OMP 19.1.1)

Commands: `cargo build --release`; `CATALY_CONTRACT_OMP=1 cargo test --release --test contract_relays
-- --nocapture --test-threads=1` (the lead on stock OMP with the bridge, on the loopback fake model;
Discord, Telegram and Slack all connected to their fakes; one Telegram and one Slack request, then 20
more of each, each answered before the next; `cataly stats` after 10 s idle); the other contract
binaries the same way; `cargo test --release --test coord -- --ignored --nocapture planner_pass`
(one run, 6,005 passes, the carried inbox fix in place).

| Measure | Result | Target |
| --- | --- | --- |
| Telegram intake: poll response read to OMP `agent_start` (`telegram_wake_latency`, 21 wakes) | p50 42.2 ms, p90 46.2 ms, p95 47.3 ms, max 63.6 ms | as Discord: p50 ≤ 150 ms, p95 ≤ 300 ms |
| Slack intake: Socket Mode frame read to OMP `agent_start` (`slack_wake_latency`, 21 wakes) | p50 32.9 ms, p90 39.7 ms, p95 40.6 ms, max 46.7 ms | as Discord |
| Discord intake in the same build (`contract_discord`, 41 wakes) | p50 35.7 ms, p95 46.2 ms, p99 88.6 ms, max 127 ms (slice 2c: 38.1, 52.3) | p50 ≤ 150 ms, p95 ≤ 300 ms |
| Telegram receive lag (`telegram_receive_lag`, 21 readings, nearest rank) | p50 474 ms, p90 887 ms, p99 954 ms, max 988 ms | none set |
| Hub RSS, Discord, Telegram and Slack connected, the lead attached with its bridge, idle after 42 requests (OMP excluded) | 17.85 MiB (18,714,624 bytes) | ≤ 30 MiB idle |
| Hub RSS, Discord only and the lead, after 40 wakes, a follow-up and 5 reconnects, same build | 15.83 MiB (16,601,088 bytes; slice 2c: 13.4 MiB) | ≤ 30 MiB idle |
| Release binary (`cargo build --release`) | 13,080,312 bytes (12.47 MiB; slice 3b: 12,226,456) | none set |
| Planner, 100 items, hub pass time (168 kept runs) | p50 1 ms, max 3 ms (slice 3b: the same) | none set |
| Hub RSS over 6,005 planner passes with no lead, sampled every 500 | idle 13.40 MiB, 100 items 13.79, 5 passes 14.66; then 15.75, 16.21, 16.66, 17.07, 17.10, 17.10, 17.10, 17.13, 17.13, 17.21, 17.47, 17.66 MiB; slots active 17.69, ended 17.77 | none set |

The receive lag is a floor of the fake, not of the hub: Telegram dates are whole seconds and the fake
stamps each message with the current second, so a reading is the time since the start of that second
plus the hub's lag, spread evenly over 0-1 s. On the real service it adds Telegram's own delivery.

Three relays read 2.0 MiB above Discord alone in the same build; the two runs differ in traffic, so
this is not a controlled share (the Telegram poller and Slack socket tasks, their HTTP clients and
two more queues are the likely parts [inference, not broken down]). Discord alone rose 2.4 MiB since
slice 2c (13.4 to 15.8 MiB) over milestones 3 and 4; the lead attached alone reads 14.5 MiB
(`contract_session`, 15,224,832 bytes) and the lane base 13.7 MiB, which points at the hub's base
rather than the relays [inference, not broken down]. The binary grew by 0.81 MiB with Telegram,
Slack, the shared context lookup and the destinations.

**The bounded inbox did not remove the late planner growth.** With no lead, each pass now replaces
the one undelivered planner summary instead of adding one (`inbox_is_bounded_and_keeps_owner_messages`),
yet the run rose 0.53 MiB over the last 1,500 passes (17.13 to 17.66 MiB), as in slice 3b (0.6 MiB),
after the same plateau from pass 2,005 to pass 4,505. So the slice-3b inference that the inbox
backlog caused it is refuted. The store still grows with every pass (the event log takes each
planner event); the SQLite page caches filling with it remain the likely cause [inference, not
measured]. The whole curve sits about 0.5 MiB above slice 3b's, the same step as the hub's base.
macOS figures are not measured.

## Decision 15: early wake (2026-11-25, Linux x64, release build, stock OMP 19.1.1)

Commands: `cargo build --release`; each contract binary alone with `CATALY_CONTRACT_OMP=1 cargo test
--release --test <binary> -- --nocapture --test-threads=1` (figures from the `MEASURE` lines, one run
each). The owner request to the lead is now written while its inbox, delivery and hand-off records
commit; nothing else on the path changed.

| Measure | Before | Now | Target |
| --- | --- | --- | --- |
| Wake, hub part, Discord owner requests: `deliver` call to `prompt` line written (`hub_wake`, 41 wakes) | p50 9.6 ms, p95 13.2 ms (slice 2c) | p50 2.4 ms, p90 10.0 ms, p95 16.9 ms, p99 18.2 ms, max 49.5 ms | p50 ≤ 5 ms, p99 ≤ 25 ms |
| Wake end to end, Discord: Gateway frame read to `agent_start` (41 wakes) | p50 38.1 ms, p95 52.3 ms (slice 2c); p50 35.7 ms, p95 46.2 ms (milestone 4) | p50 33.2 ms, p90 52.1 ms, p95 52.3 ms, p99 53.4 ms, max 81.5 ms | p50 ≤ 150 ms, p95 ≤ 300 ms |
| Wake end to end, Telegram: poll response read to `agent_start` (21 wakes) | p50 42.2 ms, p95 47.3 ms | p50 26.2 ms, p90 39.3 ms, p95 46.9 ms, max 53.1 ms | as Discord |
| Wake end to end, Slack: Socket Mode frame read to `agent_start` (21 wakes) | p50 32.9 ms, p95 40.6 ms | p50 27.6 ms, p90 54.2 ms, p95 59.7 ms, max 140 ms | as Discord |
| Wake, hub part, `cataly lead send` without a request ID (`contract_session`, 40 wakes; commits first as before) | p50 8.5-8.7 ms | p50 8.7 ms, p99 10.6 ms | p50 ≤ 5 ms |
| Store commit (`synchronous=FULL`, every commit of that run) | p50 8.0-8.2 ms | p50 8.3 ms, p99 10.5 ms | none set |
| Hub RSS, Discord connected and the lead attached, after the run (OMP excluded) | 15.83 MiB (milestone 4) | 15.67 MiB (16,433,152 bytes) | ≤ 30 MiB idle |
| Hub RSS, three relays connected, idle after 42 requests | 17.85 MiB | 17.71 MiB (18,567,168 bytes) | ≤ 30 MiB idle |
| Release binary | 13,080,312 bytes | 13,145,944 bytes | none set |

The hub part now meets its p50 target for owner requests: what is left of it is the readback HOST
req. 50 requires and the write itself. The p90-p99 tail (10-18 ms) fits wakes that took the
commit-first path, most likely because the previous wake's delivery was not yet confirmed from the
transcript when the next request came, so the message was stored and sent by the flush, with its
commits [inference, not broken down]. End to end, Discord gained 3-5 ms at p50 rather than the
16 ms the two commits taken off the path would suggest; the arrival commit before the hand-off
(DISC-IN req. 49) is still on the path, and the rest of the intake before `Lead::deliver` (about
20 ms at p50: the round's reads, the lead's inbox lock, which a flush after the previous turn may
hold through its own commit) was not broken down. Telegram gained 16 ms at p50, Slack 5 ms; single
runs, so these are indications, not a controlled comparison. The DESIGN 2.3 budgets stand; the
hub-part row now says which deliveries take the early path. macOS figures are not measured.

## Faster Discord wake (2026-11-25, Linux x64, release build, stock OMP 19.1.1)

Commands: `cargo build --release`; `CATALY_CONTRACT_OMP=1 cargo test --release --test contract_discord
discord_requests_against_stock_omp -- --nocapture --test-threads=1` (41 wakes of an idle lead per run)
and `... --test contract_relays ...` (21 Telegram and 21 Slack wakes per run). The stage table comes
from a throwaway build that stamped each Discord message at every stage (written to a file, not in the
tree), two runs before and two after, p50 / p95 in ms. The machine was shared with three other build
agents (load average 8-10 on 16 cores), so tails are noisy.

| Stage (Discord, live owner message to an idle lead) | Before (a225fb7) | After |
| --- | --- | --- |
| Gateway frame read to parsed and dispatched | 0.05-0.06 / 0.08 | 0.05-0.06 / 0.09-0.10 |
| Owner gate and scope | 0.02 / 0.03-0.04 | 0.02 / 0.03-0.04 |
| Arrival commit (`synchronous=FULL`) | 8.19-8.20 / 8.49-8.76, on the path | 8.24-8.27 / 8.86-10.85, beside the hand-off |
| Round picks the message up (catch-up flag, queue read) | 0.32-0.40 / 0.53 | 0.31-0.34 / 0.49-0.70 |
| Scope check, hand-off record read, question match, route | 0.29-0.36 / 0.50-0.66 | 0.21-0.26 / 0.37-0.48 |
| To the lead's `deliver`, its lock | 0.06-0.07 / 0.09 | 0.04-0.06 / 0.10-0.11 |
| Inbox decision reads (three, now one) | 0.19-0.21 / 0.35-0.41 | 0.18-0.22 / 0.32-0.33 |
| `get_state` readback (HOST req. 50, kept) | 2.03-2.30 / 7.66-10.26 | 1.96-2.28 / 8.06-11.93 |
| Prompt line written | 0.05-0.07 / 0.08-0.11 | 0.05-0.07 / 0.09-0.13 |
| Hub part: frame read to prompt written (sum of the rows above) | about 11.2-11.7 at p50 | about 2.8-3.3 at p50 |
| Prompt written to the hub reading OMP's `agent_start` | 6.01-6.59 / 14.80-17.19 | 7.01-7.70 / 14.25-15.81 |
| Frame read to the hub reading `agent_start` (the wake, end to end) | 17.43-18.42 / 30.68-41.52 | 10.92-10.93 / 28.52-33.31 |
| The hub reading `agent_start` to the relay round seeing it (what the old figure added) | 8.58-9.42 / 35.20-35.26 | no longer counted |

End to end from `cataly stats` (`*_wake_latency`, frame or poll response read to `agent_start`). The
recorded figure now ends when the lead reads `agent_start`; before, it ended when the relay round got
to the event, up to 35 ms later at p95. "Before" below is a225fb7 with only that measuring change
applied, so both columns measure the same thing:

| Measure | Before, same metric (two runs) | After | Target |
| --- | --- | --- | --- |
| Discord, 41 wakes | p50 20.1 / 23.4 ms, p95 28.8 / 125.7 ms | p50 10.7 ms, p95 27.4 ms, p99 29.4 ms, max 40.8 ms (stage runs: p50 11.0 / 10.7, p95 28.6 / 33.3) | p50 ≤ 150 ms, p95 ≤ 300 ms |
| Discord as recorded before the metric change | p50 27.0-29.3 ms, p95 52.6-60.2 ms | (not recorded any more) | |
| Telegram, 21 wakes (arrival still commits first) | p50 22.6 / 20.0 ms, p95 32.2 / 27.1 ms | p50 22.7 / 23.0 ms, p95 46.6 / 49.7 ms | as Discord |
| Slack, 21 wakes (arrival still commits first) | p50 21.1 / 17.1 ms, p95 31.3 / 26.4 ms | p50 21.2 / 22.2 ms, p95 38.8 / 54.4 ms | as Discord |
| Hub part, Discord (`hub_wake`: `deliver` call to prompt written) | p50 2.8 / 3.3 ms | p50 2.4 ms, p95 15.6 ms | p50 ≤ 5 ms, p99 ≤ 25 ms |
| `cataly lead send` without a request ID (`contract_session`, 40 wakes, commits first) | p50 8.7 ms | p50 8.5 ms, p99 13.9 ms | |
| Hub RSS, Discord and the lead, after the run | 16.6-16.8 MB | 16,539,648 bytes (15.8 MiB) | ≤ 30 MiB idle |
| Release binary | 13,145,944 bytes | 13,233,912 bytes | none set |

Discord halves at p50 (the arrival fsync left the path); its p95 is set by OMP's side (readback and
`agent_start` after the write, 14-16 ms at p95) and stayed. Telegram and Slack keep the arrival
commit before the hand-off; their p50 did not move, and their p95 in the
after runs is within the spread of single 21-sample runs on the loaded machine (both after runs are
higher; their path lost two reads and gained nothing [inference: load, not the change]). What is left
of the Discord hub part is the readback (2 ms) and about 1 ms of reads and scheduling. macOS figures
are not measured.

## Memory soak (2026-11-26, Linux x64, release build, fake OMP and fake Discord)

Commands: `cargo test --release --test soak -- --ignored --nocapture --test-threads=1 hub_soak`
(`CATALY_SOAK_ITER=2000`), once against main (dfd9c6f, with the test added) and once with the fixes
that bound the hub's long-lived maps (bridge links, lane turn locks and spend readers, local-only
dialogs, stuck answer sources, Discord channel types, cancelled spend offers, scheduler heap);
`CATALY_PLAN_ROUNDS=24 cargo test --release --test coord --
--ignored --nocapture planner_pass` (12,005 passes) on main. One iteration is an owner message on
Discord answered (every fifth, 400 per run; every 100th an `ask` card, half answered, half expired
after 2 s) or a `cataly lead send` turn; every 50 a lane open, bridge hello, disconnect and close;
every 100 a lead stop and start; every 20 a dry tick of each job kind (probe, cron, github, pr,
quota, backup, health, items, pressure); Gateway reconnects (op 7 and op 9) once the 60 s backoff
reset allows. 2000 iterations take 207-216 s.

| Measure (slope after the first quarter, per 1000 iterations) | Main | Fixed |
| --- | --- | --- |
| RSS = anonymous RSS (file-backed flat at 13.6 MiB) | +3.8 MiB | +4.3 MiB |
| Anonymous RSS at 0 / 1000 / 2000 iterations | 3.5 / 10.3 / 13.5 MiB | 3.2 / 10.6 / 13.2 MiB |
| Anonymous RSS, last 600 iterations | +1.2 MiB | +0.1 MiB |
| Open descriptors | -0.5 (30-31 throughout) | -0.7 (29-30) |
| Threads | 0 (14) | 0 (13) |
| Live tokio tasks | not reported | 0 (46 throughout) |
| `retained` at the end | not reported | bridge links 40, lane spend readers 0, lane turn locks 1 |

Descriptors, threads and tasks are level: no child, connection or task outlives its work across
20 lead restarts, 40 lane cycles and 3 reconnects. The fixed structures are small per entry (a
bridge link, a turn lock, one lane's call IDs), so they do not move these slopes; they grew with
lanes and sessions over the hub's life. The anonymous growth of about 10 MiB in 2000 iterations is
the same with and without the fixes. A 6000-iteration run with the fixes (480 Discord messages,
5520 `lead send` turns, 60 lead restarts, 120 lane cycles, 2699 job ticks, 350 s): anonymous RSS
3.5, 7.9, 11.9, 13.6, 14.4, 14.6, 15.5, 16.5, 17.5, 17.9, 18.4 MiB every 600 iterations; slope
after warm-up +1.2 MiB per 1000 iterations, still falling but not flat; descriptors 30, threads 13,
tasks 46 throughout; `retained` bridge links 64 (the cap), spend readers 0, turn locks 1. The
remaining slope is attributed in "Heap slope" below: freed memory kept by glibc's arenas.

**The planner's late rise.** Main, 100 items, no lead, sampled every 500 passes (anonymous RSS):
4.88 MiB at 505, 6.35 at 2,005, flat 6.46-6.49 from 2,505 to 5,005, then 6.60, 6.77, 6.99, 7.22,
7.35, 7.52, 7.86, 8.16, 8.64, 9.42 at 10,005, then 9.70, 9.76, 9.82, 9.84 at 12,005. File-backed
RSS stays 12.4-12.7 MiB (one step of 1 MiB at 10,005). The database grows 1 KB per pass (0.9 MB to
11.6 MB), the write-ahead log stays at 4.1 MB. So the rise is anonymous heap, it comes in two
steps, each levelling off (the 0.5 MiB of slice 3b and milestone 4 was the start of the second),
and it tracks the database's size rather than the pass count. The writer's page cache (2 MiB) and
the two readers' (512 KiB each) explain the first step; the second (3.4 MiB) exceeds those caps,
which points at the allocator keeping freed memory of transient reads that grow with the tables
[inference, the `MALLOC_ARENA_MAX=1` run that would confirm it was cut short: 6.42 MiB at 2,505,
6.67 at 4,505, 7.74 at 6,505, the same course so far]. No per-pass retention: 2,500 passes added
0.03 MiB on the plateau.

## Heap slope (2026-11-26, Linux x64, release build, fake OMP and fake Discord)

Same soak as above, with the receipt fix (decision 20), so every fifth iteration is a Discord
message with no limit (600 per 3,000 iterations, 2,400 per 12,000; none held a room). Runs went
three to five at a time on the 16-core host. Two tools, both outside the product:

- `CATALY_SOAK_SKIP` leaves parts out (`discord`, `send`, `restarts`, `lanes`, `jobs`,
  `reconnects`); `MALLOC_*` and `GLIBC_TUNABLES` reach the hub.
- A heap sampler preloaded into the hub (`LD_PRELOAD`, a 30-line C file built locally, not in the
  repository; Rust may not use `unsafe` for a counting allocator): every 5 s it appends glibc's
  `mallinfo2()`: `arena` (heap obtained from the system), `uordblks` + `hblkhd` (live, in use) and
  `fordblks` (free but kept).

**Bisection, 3,000 iterations, anonymous RSS slope after the first quarter (KiB per 1000):**

| Run | Slope | Anon RSS at the end |
| --- | --- | --- |
| All parts | 3,231 | 16.5 MiB |
| No Discord | 2,865 | 13.9 MiB |
| No `lead send` turns | 2,470 | 10.8 MiB |
| Messages only (no restarts, lanes, jobs, reconnects) | 2,950 | 13.8 MiB |
| All parts, `MALLOC_ARENA_MAX=1` | 546 | 7.0 MiB |

No part explains it: leaving any one out lowers the slope by 9-24 %, roughly in proportion to the
work left out. One malloc arena removes 83 % of it.

**Live heap against heap held (sampler, 6,000 iterations, all parts):**

| Allocator | Held from the system, at 0 / ¼ / ½ / ¾ / end | Live (in use), same points | Free but kept at the end | Anon RSS at the end |
| --- | --- | --- | --- | --- |
| glibc default (13 threads, one arena each) | 3.7 / 13.1 / 20.7 / 32.6 / 39.9 MiB | 2.3 / 3.6 / 4.0 / 3.6 / 3.6 MiB | 36.3 MiB | 25.2 MiB |
| `MALLOC_ARENA_MAX=1` | 2.4 / 6.4 / 7.0 / 8.9 / 8.9 MiB | 2.3 / 4.0 / 3.4 / 5.1 / 5.4 MiB | 3.5 MiB | 8.3 MiB |

The live heap is level: its mean is 3.9 MiB from the first quarter to the half and 4.3 MiB over the
second half (default), 3.8 and 4.0 MiB (one arena); single samples reach 5.9 MiB with what is in
flight. The 3,000-iteration runs without Discord and without turns show the same (live 3.2 and
4.6 MiB mean over their second half, held 17.6 and 11.5 MiB). So no object accumulates per message,
turn, restart, lane or job tick, and none of the suspects in the brief (event rings and broadcast
channels, transcript reader buffers, the ops panel's recent list, rate-limit and nonce maps,
prepared statements, actor state, Gateway resume buffers, tokio task allocations) retains memory
that grows; all of those would show in the live heap. The growth is freed memory that glibc keeps:
the hub has 13 threads (2 runtime workers, up to 8 blocking-pool threads, the store writer, the
stall watch, main), glibc gives each its own arena, and each arena keeps its own fragmented free
space, which no other thread can use and which is returned only from the top of a heap.

**Longer runs, 12,000 iterations (2,400 Discord messages, 9,600 turns, 120 lead restarts, 240 lane
cycles, 5,400 job ticks, 1,125 s), anonymous RSS every 1,500 iterations:**

- glibc default: 3.4, 13.0, 14.6, 19.6, 22.4, 25.6, 36.9, 39.3, 42.2 MiB; slope +3.4 MiB per 1000
  after warm-up. It does not level off within the run. Each arena should settle at its own plateau,
  so the default allocator probably levels at several times the one-arena figure [inference: 13
  arenas, the one-arena run keeps 3.5 MiB free].
- `MALLOC_ARENA_MAX=1`: 2.5, 6.6, 7.1, 7.8, 8.8, 9.1, 10.4, 10.4, 11.4 MiB; slope +0.48 MiB per 1000,
  in steps (flat 10.4 MiB from 8,700 to 11,100).
- `MALLOC_ARENA_MAX=2` (run alone, 933 s): 3.0, 8.5, 9.8, 10.5, 10.9, 11.9, 13.4, 15.2, 16.3 MiB;
  slope +0.73 MiB per 1000. Sampler: held 13.6 MiB at the half, 17.2 MiB at the end, 13.0 MiB of it
  free; live mean 4.4, 4.6, 4.8 MiB over the second, third and last quarter (+0.06 MiB per 1000,
  within what is in flight).

With one or two arenas what remains grows in steps while the live heap stays level. The soak's data
grows without bound in compressed time: the lead resumes one transcript for the whole run (12,000
turns), and the store keeps every row because its 7-day retention never comes due. Transient reads
of both (the transcript tail of up to 8 MiB for answers, queries over growing tables) grow with
them, which leaves larger free holes [inference, as in the planner run above, where the rise tracked
the tables]. In real use the tail read stops growing at 8 MiB and the tables at 7 days of rows.

**Fix.** The systemd unit now sets `MALLOC_ARENA_MAX=1` for the hub (`sys::service`); children do not
inherit it (their environment is an allow-list). One arena rather than two: 11.4 against 16.3 MiB
after 12,000 iterations, and the run took no longer (1,126 s against 1,124 s for the default, run
side by side); glibc's per-thread caches serve most small allocations without the arena lock. A hub
started by hand gets glibc's default. macOS uses its own allocator; not measured there.

# Milestone 5: voice (2026-11-25)

Linux x64, release builds, 2026-11-25. Hub numbers from
`cargo test --release --features voice --test voice_hub measure -- --ignored --nocapture`: the real
hub against the fake Discord, fake Discord voice server and fake realtime server, five turns of
1.5 s speech plus 2.5 s silence (about 20 s) per transport. RSS added is the peak RSS during the call
minus the RSS of the same hub and fakes with voice disabled.

| Measure | WebSocket | WebRTC | Target |
| --- | --- | --- | --- |
| RSS, voice off | 16.5 MiB | 16.1 MiB | |
| Peak RSS during call | 18.3 MiB | 22.0 MiB | |
| RSS added by the call | 1.8 MiB | 5.9 MiB | ≤ 25 MiB, met |
| CPU during the call | 3.9 % of one core | 6.4 % of one core | |
| Speech end to first audio out (5 turns) | 347-359 ms | 357-386 ms | |

Speech end is the moment the last loud frame was handed to the fake voice server; first audio out
is the first RTP packet the hub sent after it. The fake realtime server answers on its own schedule
with no network or model delay, so the figure is Cataly's own path (receive, decode, send to the
link, receive audio, encode, send) plus the fake's turn detection, not what the owner hears with a
real model.

## Voice binary size (`target/release/cataly`)

| Build | Bytes |
| --- | --- |
| default features | 13,127,192 (12.5 MiB) |
| `--features voice` | 23,035,800 (22.0 MiB) |
| added by `voice` | 9,908,608 (9.4 MiB) |

# Milestone 6: terminal runtime (2026-11-25)

Linux x64, debug test build, stock OMP 19.1.1, loopback fake model, 2026-11-25.

| Measure | Value | How |
| --- | --- | --- |
| Tern wake, hub part (deliver command written to `agent_start` seen through the bridge) | 20.4 ms and 11.4 ms (two runs, one wake each) | `tests/contract_tern.rs`, `stats.agent_start_latency` |
| Tern wake, `cataly lead send` to the model request | 243 ms and 154 ms | same case; includes CLI start, OMP turn set-up and the provider request |
| Tern wake through the hub with the fake bridge (CLI to the deliver command / to `agent_start`) | 13-42 ms / 14-43 ms (3 runs) | `tests/tern.rs`, includes the CLI process start |
| OMP TUI with the bridge connected, 30 s idle after a turn | RSS 342 -> 358 MiB, CPU 2 s (ps, 1 s resolution) | `tests/contract_tern.rs` |
| OMP TUI with the bridge inert (no token, no model), 30 s idle | RSS 323 MiB, CPU 0.57 s | one-off pty run with `/proc` accounting |

The bridge's own share is not isolated: the active run also holds a session and has just finished a turn,
the inert one has neither. The difference (about 20-35 MiB, about 1.4 s CPU per 30 s) is an upper bound for
the bridge plus session plus post-turn TUI work. A tighter split needs both runs with the same session.

## Tern wake by stage and the bridge's own cost

Same machine, debug test build, stock OMP 19.1.1, `tests/contract_tern.rs`. Ten wakes per run; CLI to the
model request is taken from the fake model's own arrival time (no polling in the figure).

| Stage (p50 / max over 10 wakes) | Tern | Headless |
| --- | --- | --- |
| `cataly lead send` start to the model request | 35.4 / 202 ms (other run 51.2 / 225 ms) | 32.7 / 59.7 ms |
| CLI start to CLI exit | 23.4 / 130 ms | 20.4 / 26.5 ms |
| Hub: send handled to command written (`wake_latency`) | 9.5 / 82.9 ms | 9.4 / 12.4 ms |
| Written to `agent_start` (`agent_start_latency`) | 7.4 / 43.0 ms | 7.1 / 14.9 ms |

Finding: the 154-243 ms of the first measurement was one wake per run, the first one in a new OMP process, read
with a 20 ms poll behind a blocking CLI. Steady-state tern wakes match headless (p50 35 vs 33 ms). The cold first
wake is the max in every stage and comes from OMP's first turn in a new process, not from Cataly polling or
serial round trips: the hub's `state` readback already runs in parallel with the inbox commit. Skipping that
readback while the link is fresh was tried and reverted: it broke the `goal get` readback (unit test) and its
effect was not measured. Nothing was removed; no after-figures.

Bridge cost, same session resumed in the stand-in's pty, same workload (ten prompts typed at the terminal,
then 30 s idle), OMP process only, `/proc` (10 ms CPU resolution); run 1 / run 2:

| | Bridge active (hub-hosted tern lead) | Extensions off (`--no-extensions`) |
| --- | --- | --- |
| RSS 5 s after start | 363,884 / 374,192 KiB | 331,564 / 336,284 KiB |
| RSS after the ten turns | 397,292 / 410,160 KiB | 363,228 / 368,664 KiB |
| RSS after 30 s idle | 368,128 / 371,988 KiB | 346,680 / 350,572 KiB |
| CPU of the ten turns | 1,670 / 600 ms | 2,240 / 2,610 ms |
| CPU of 30 s idle | 850 / 940 ms | 960 / 810 ms |

The bridge (with OMP's extension host, which `--no-extensions` also leaves out) costs about 21-38 MiB RSS; its
CPU cost is within run-to-run noise (idle 850-940 vs 810-960 ms per 30 s). Run 2's "with" turns were hub wakes,
not typed prompts; run 1 is the like-for-like pair. Both runs had OMP's first-run setup screen over the TUI.

# Milestone 7: install and release (2026-11-25)

Measured 2026-11-25 on the build host (linux-x64, Linux 7.0). darwin-arm64 was not measured here: no
macOS runner was available; the release workflow builds and checks that target on its own runner.

| What | Value | How |
| --- | --- | --- |
| Binary size, linux-x64 release (`cargo build --release`, host glibc target) | 13 555 064 bytes (12.9 MiB) | `ls -l target/release/cataly` |
| Release build time | 276 s | `/usr/bin/time cargo build --release` (full rebuild) |
| Install through `install.sh` from a local folder | 418 ms | `tests/install.rs` `install_reinstall_and_refusals` (debug variant, 54 MiB binary; hashes, signature, format and version checks included) |
| `update --restart` downtime (old hub's socket closed to new hub answering with the new version) | 86 ms | `tests/install.rs` `restart_switches_back_and_holds_while_busy`, the message `the new hub answered … after the old one closed` |
| Held `--restart` while the lead has a dialog | held after the 60 s stop window, nothing changed, hub still runs | `restart_holds_while_a_session_is_busy` (rollback) |

Not measured: the musl static build (`x86_64-unknown-linux-musl`) size, which the release workflow
produces; the darwin-arm64 size and install time.

## Watched channels from the ops panel (2026-11-27, Linux x64, release build, fake OMP and fake Discord)

Idle memory as in part A: the hub's `VmRSS` 10 s after start, here once Discord intake is
connected and caught up, the lead attached on the fake OMP in its turn mode and the ops panel
posted. `cargo test --release --test watch -- --ignored --nocapture idle_rss`, three runs each,
once against main (7cc4ddbe, with the test and the fake Discord's guild field added) and once with
the picker and the live channel change:

| Hub idle RSS (OMP excluded) | Before (main) | After |
| --- | --- | --- |
| 1 watched channel | 16.6-17.1 MiB (`VmRSS` 16984, 17048, 17540 kB) | 16.7-17.1 MiB (17148, 17360, 17508 kB) |
| 5 watched channels | 16.5-17.1 MiB (16896, 17344, 17464 kB) | 16.7-17.1 MiB (17076, 17420, 17532 kB) |

No change beyond run-to-run noise (about 0.6 MiB): the picker keeps no state in the hub (Discord's
client renders the channel list), and a watched channel costs one entry in intake's scope.

# Lead sleep (2026-11-27, Linux x64, debug hub, stock OMP 19.2.1, loopback fake model)

Commands: `CATALY_CONTRACT_OMP=1 cargo test --test contract_session lead_sleeps_and_wakes -- --nocapture
--test-threads=1` (debug build: the test shortens `idle_sleep` to 4 s with `CATALY_IDLE_SLEEP`, which only
debug builds read). Five cycles per run of: an owner message, the turn, idle until the lead sleeps (its
OMP gone from `/proc`), then `lead send` to wake it. OMP RSS is `VmRSS` of the lead's OMP process after a
turn; hub RSS is `cataly stats`. Wake times are polled with `cataly lead status --json` (a few ms per
poll) and the fake model's request log. Two runs; the first ran beside other agents' builds.

| Measure | Run 1 (loaded host) | Run 2 |
| --- | --- | --- |
| Lead OMP RSS, awake after a turn | 286-310 MiB (299,712,512-325,480,448 bytes) | 295-314 MiB (309,579,776-329,199,616 bytes) |
| Hub RSS with the lead awake (debug) | 33.7-34.6 MiB | 34.0-34.3 MiB |
| Total with the lead asleep: hub only (debug), no OMP process | 33.8-34.6 MiB | 34.0-34.3 MiB |
| Wake: `lead send` to the resumed session live and its bridge accepted, same session ID | 806, 2992, 3465, 3180, 3944 ms | 1071, 1302, 979, 1106, 917 ms (p50 1071) |
| Wake: `lead send` to the model request carrying the message | 872, 3146, 3628, 3337, 4101 ms | 1144, 1384, 1045, 1188, 995 ms (p50 1144) |

Sleeping frees the lead's OMP (about 300 MiB, 90 % of the awake total in this debug run; with the
release hub's 15-21 MiB it is about 94 %) and the hub's RSS does not move with it. A wake costs one
OMP start and resume (OMP's own start to `ready` is about 0.5-0.6 s, slice 2c); in run 2's hub log the
lead is bound 0.17-0.19 s after its bridge is accepted, and the message is written after that. The
run-1 spread (0.8-3.9 s) came with the host's load and was not broken down [inference: OMP's start
under load]. Release-build
and macOS figures are not measured: release builds ignore `CATALY_IDLE_SLEEP`, so a release run needs
the 5-minute minimum per cycle.

With the fake OMP (`tests/lead.rs`, debug, `idle_sleep` 2 s, after a hub restart with the lead asleep):
`lead send` to the message in the resumed session's file 236 ms.

# Live voice: delegation, commentary and reply path (0.2.4 fix, 2026-11-27)

The owner-gated live test (`tests/live_voice.rs`) against the real API, Linux x64, release build,
`gpt-live-1` with backend `gpt-5.6-luna`, voice `marin`. Approved budget for this fix: 1.00 USD, run
with the test's own ledger and limit (`CATALY_LIVE_VOICE_MAX_USD`). Costs are the test ledger's
estimate: backend spending at the test's default prices (0.25 / 0.025 / 0.30 / 2.00 USD per million
input / cached / write / output tokens) plus billed speech seconds at 0.06 USD a minute, both above
the published 0.20 / 0.02 / 0.25 / 1.20 USD and 0.05 USD a minute. The owner's request ("Please pass
this to the lead: check the build.") was a 4.3 s, 24 kHz recording made once with OpenAI's speech
endpoint (`gpt-4o-mini-tts`, about 0.002 USD, an estimate from its token prices).

| Run | Transports | Result | Cost |
| --- | --- | --- | --- |
| 1 | WebSocket | held "over 3 s of input audio pending": the test fed its quiet audio at 1.25x real time (each short feed took the interval's immediate first tick), which only overflows once the call stays open past the pass; the test's feed fixed | 0.0550 USD |
| 2 | WebSocket | no hold: `response.create` without `delegation_id` accepted, the delegation continued and finished; the lead's reply was never offered | 0.0721 USD |
| 3, 4 | WebSocket | traced runs: the provider streams output audio every ~20-60 ms, silence included, so voice never saw output go quiet (no reply piece, no idle close) | 0.0705 + 0.0702 USD |
| 5 | WebSocket, then WebRTC | passed: pass to the lead received, delegation continued, the lead's reply offered with `session.commentary.append`, acknowledged and proven spoken, no hold; then the low-cap call wound down with `session.instructions.append` and refused a new session | 0.0373 + 0.0360 USD |

Total for this fix: 0.3411 USD in the test ledger, about 0.343 USD with the recording.

Run (from the worktree, the key in `OPENAI_API_KEY`):
`CATALY_LIVE_VOICE_MAX_USD=0.72 CATALY_LIVE_VOICE_RECORDING=request.pcm cargo test --release --features voice --test live_voice -- --ignored --nocapture`.

## Remote workers, phase 1 (2026-11-27, Linux x64, release build)

Hub idle resident memory by the part A method (`VmRSS` 10 s after `status` first answers), one
pressure job, no relays and no lead; then `cataly worker doctor box` leaves one idle worker
connected (its `ssh` child is a separate process, not counted), and `VmRSS` again 10 s later. The
worker is a second Cataly home on the same machine behind `tests/support/fake-ssh`.

| What | Measured |
| --- | --- |
| Hub idle, no worker connected | 16.27 MiB (16,664 kB) |
| Hub idle, one idle worker connected | 16.52 MiB (16,912 kB): +0.24 MiB |

Steps: `worker add`, `worker init`, `worker add --host-key`, `cataly hub`, sleep 10,
`grep VmRSS /proc/$P/status`, `worker doctor box`, sleep 10, `grep VmRSS` again.

# Confirm by event, plan R3 (2026-11-29, Linux x64, release build, stock OMP 19.2.1, loopback fake model)

`confirm_latency` (`cataly stats`): prompt line written to its entry found in the session file. Before:
`q/e2e` 0259fbaf (the in-doubt resend committed between it and this change leaves the confirmation of a
delivered batch as it was); after: this change. Both hub binaries built with `cargo test --release --test
contract_session --no-run`, then run alternately (before, after, before, ...) with the same test binary,
swapping only `target/release/cataly`, on a host loaded by other agents' builds (load average about 8 on
16 cores).

| Scenario | Before p50 / p90 | After p50 / p90 |
| --- | --- | --- |
| `lead_end_to_end_and_resume`, 40 wakes, turns of a few ms (5 runs each) | 20-21 ms / 36-53 ms | 21-22 ms / 37-63 ms |
| Same, 10 wakes whose turns last about 4 s (fake model `SLOW`; a measurement-only copy of the case, not kept; 3 runs each) | 3532-3534 ms / 3542-3585 ms | 124-133 ms / 131-143 ms |

With short turns the entry is found when the turn ends, a few ms after it is written, before and after.
With a 4 s turn it was found only at that turn's end; now the check 100 or 300 ms after OMP's user
message event finds it. In every run one of the ten long-turn wakes was still confirmed at its turn end
(max 3.6 s before and after) [inference: the first message of the fresh session, whose file OMP writes
only with the turn's answer]. Earlier same-day runs, not alternated: before p50 25-26 ms / p90 39-64 ms
and 3544-3633 ms / 3607-3697 ms; after 24-26 ms / 58-80 ms and 128-139 ms / 174-761 ms.

```sh
cargo test --release --locked --test contract_session --no-run   # at each commit; keep target/release/cataly
CATALY_CONTRACT_OMP=1 <contract_session binary> lead_end_to_end_and_resume --exact --nocapture
```

# Release profile: fat LTO (0.2.9, 2026-11-29, Linux x64, 16 cores, toolchain 1.100.0)

`lto = "thin"` (parent `0259fbaf`) against `lto = "fat"`, the rest of the release profile unchanged
(`codegen-units = 1`, `strip = "symbols"`, `panic = "unwind"`). Sizes: `wc -c` of the stripped
`cargo build --locked --release [--features voice]`. Idle memory: the part A method (ten cron
jobs, `VmRSS` 10 s after `status` first answers), seven starts each, median (range).

| Measure | thin | fat | Change |
| --- | ---: | ---: | ---: |
| Binary, default | 17,734,520 | 17,320,440 | -414,080 (-2.3 %) |
| Binary, voice | 27,695,992 | 26,337,400 | -1,358,592 (-4.9 %) |
| Hub idle RSS, default (kB) | 17,168 (16,028-17,796) | 16,660 (15,440-17,568) | within the run-to-run spread |
| Hub idle RSS, voice (kB) | 18,324 (18,180-19,092) | 18,384 (17,820-18,928) | within the run-to-run spread |
| Rebuild after touching `src/main.rs`, default | 84 s | 326 s | +242 s |
| Rebuild after touching `src/main.rs`, voice | 107 s | 333 s | +226 s |
| `release.yml` build step, one voice build from scratch (host GNU target) | 341 s | 469 s | +128 s |

The two-build step of `release.yml` (two fresh `git archive` folders, the same `RUSTFLAGS` path
remapping, `SOURCE_DATE_EPOCH`, `CATALY_COMMIT`, `--features voice`, `incremental=false`), run here
for `x86_64-unknown-linux-gnu` (the musl target is not installed on this machine), gave identical
binaries with fat LTO (SHA-256 `d1e039a7…6d817`, both builds).

## regex without `perf` (same machine and profile, fat LTO)

| Binary (bytes) | `std`, `perf` | `std` | Change | `std`, `perf-dfa` (not taken) |
| --- | ---: | ---: | ---: | ---: |
| default | 17,320,440 | 16,829,176 | -491,264 | 16,932,344 (-388,096) |
| voice | 26,337,400 | 25,842,552 | -494,848 | 25,941,624 (-395,776) |

Matching speed, a stand-alone benchmark with the locked regex 1.13.2, the same features and a fat
LTO release profile: 20,000 log lines of about 100 bytes (one in 50 an error line), `is_match`
per line as a stream filter does, best of seven; and the secret pairs pattern of
`sys::secrets::mask_all` over the same 1.8 MB joined.

| Work | `perf` | no `perf` | `perf-dfa` only |
| --- | ---: | ---: | ---: |
| Filter `.` | 22 ns/line | 75 ns/line | 21 ns/line |
| Filter `ERROR\|panic` | 17 ns/line | 2.1 µs/line | 164 ns/line |
| Filter `(?i-u)error\|fail` | 21 ns/line | 3.8 µs/line | 159 ns/line |
| Filter `worker\[[0-9]+\] (WARN\|ERROR)` | 37 ns/line | 2.7 µs/line | 158 ns/line |
| Shell deny `git push --force.*` | 15 ns/line | 2.3 µs/line | 160 ns/line |
| Secret pairs, `replace_all` over 1.8 MB | 1.5 ms | 87 ms | 3.8 ms |
| Secret pairs, compile x100 | 23.6 ms | 15.6 ms | 28.3 ms |

Without `perf` a filter costs at most about 4 µs a line: a stream job printing 1,000 lines a second
costs about 0.4 % of one core, and masking a 2,000-character Discord message about 0.1 ms.

### Correction: the shipped features (`std`, `unicode-perl`, `unicode-case`)

The "no `perf`" figures above were measured with `std` alone. The release ships `std`,
`unicode-perl` and `unicode-case` (`Cargo.toml`), which `\b`, `\w` and case-insensitive patterns in
owner filters need. Re-measured at `prog/docs` `5ec825f4` on the same machine (rustc 1.100.0, fat
LTO, `strip = "symbols"`), with the same benchmark and both feature sets built and run back to back
in one session (load average 3-5 from other builds, so single figures vary by about ±10 %):

| Binary (bytes) | shipped features | `std` alone (above) | Change |
| --- | ---: | ---: | ---: |
| default | 16,835,704 | 16,829,176 | +6,528 |
| voice | 25,851,768 | 25,842,552 | +9,216 |

| Work | shipped features | `std` alone, same session |
| --- | ---: | ---: |
| Filter `.` | 75 ns/line | 91 ns/line |
| Filter `ERROR\|panic` | 2.3 µs/line | 2.5 µs/line |
| Filter `(?i-u)error\|fail` | 4.0 µs/line | 4.2 µs/line |
| Filter `worker\[[0-9]+\] (WARN\|ERROR)` | 3.0 µs/line | 3.1 µs/line |
| Filter `git push --force.*` (no match) | 2.5 µs/line | 2.5 µs/line |
| Secret pairs, `replace_all` over 1.8 MB | 108 ms | 109 ms |
| Secret pairs, compile x100 | 19.0 ms | 18.1 ms |

The two Unicode tables add about 6-9 KB and change matching speed by no more than the noise. The
conclusion holds: a filter costs at most about 4 µs a line (0.4 % of one core at 1,000 lines a
second), and masking a 2,000-character Discord message about 0.1 ms.

# Ops panel edits per hour (R2, 0.2.9, 2026-11-29)

The 0.2.7 hub edited its panel about 44 times an hour (about 2,567 edits, final plan §1); the
plan puts this on moving numbers. Harness: `moving_numbers_edit_the_panel_once_a_quarter_hour`
in `src/jobs/ops/tests.rs`, one panel pass every 30 s for an hour against the recording Discord
stand-in; every pass moves the load (5 % steps), free memory and disk, a usage share and its reset
time, and the lanes running count changes once, at minute 20. Board versions are the panel's
board record version after the hour (the create stores two: pending, then posted).

| Run | Board versions in the hour | Panel edits | Edit minutes |
| --- | ---: | ---: | --- |
| Parent `36e5a2e7` (edit on any change, once a minute) | 61 | 59 | every minute from 1 to 59 |
| Gist check (numbers alone wait 15 min) | 6 | 4 | 15, 20 (the count), 35, 50 |

# 0.2.12 baseline before the optimization work (2026-12-08)

Machine: Linux 7.0.0 x86_64, 16 cores, local NVMe disk. Every later change in this work is
compared with these figures on the same machine.

## The owner's hub while idle (0.2.12 release binary, up 5 h 33 min, Cataly asleep)

Read from `/proc/<pid>/{stat,io,smaps_rollup,task/*/status}` every 10 s for 10 minutes, from the
hub's children every 50 ms for 15 minutes (each direct child's CPU with its reaped descendants at
last sight, so a lower bound), and from `cataly status stats`. Config: Discord, voice on, one
remote worker, six owner jobs (`github` every 3 min, `quota`, `health`, `pressure`, `backup` and
an `items` job every 30 min), one stream job.

| Measure | Result |
| --- | --- |
| Resident memory | 17.9-18.2 MB: 4.5-4.8 MB anonymous, 13.3 MB file-backed pages of the binary |
| Threads | 6-8 |
| The hub's own CPU | 0.46 s in 10 min: 0.08 % of one core, 2.8 s an hour (0.10 % over the whole uptime) |
| CPU of the programs the hub starts | 12.8 s in 10 min and 20.6 s in 15 min: 77-82 s an hour (35.8 s an hour over the whole uptime) |
| Voluntary context switches | 6.4-6.7 a second |
| Store commits | 847 in 5.4 h, about 157 an hour; p50 17.6 ms, p99 26.3 ms |
| Bytes written | 4-12 MB an hour |
| WAL file | 3.0 MB beside a 1.8 MB database |
| Control request | p50 0.96 ms |

The programs the hub started in those 15 minutes:

| Command | Starts | CPU | Per hour |
| --- | ---: | ---: | --- |
| `gh api` for a followed pull request (six for each open one, each tick) | 48 | 8.00 s | 192 starts, 32 s |
| `omp usage --json` (the `quota` job and the ops panel, 5 min cache) | 3 | 5.15 s | 12 starts, 20.6 s |
| `gh api /notifications` | 4 | 0.72 s | 16 starts, 2.9 s |
| `gh pr list` | 4 | 0.71 s | 16 starts, 2.8 s |
| `ssh` (worker check) | 2 | 0.29 s | 8 starts, 1.2 s |
| The owner's stream job (a shell loop, running throughout) | 1 | 5.74 s | 23 s |

Two copies of the store taken four idle minutes apart differ only in each ticked job's `jobs` row
and its `job_memory` `_tick` entry: the idle commits are the owner jobs' ticks. At the default
periods that is 126 an hour (`pressure` 60, `health` 30, `github` 20, `quota` 12, `backup` 2,
`items` 2).

## Latencies in the owner's store (2026-12-01 to 2026-12-08)

From a copy of the store: `deliveries.confirmed_ms - sent_ms` and `outbox_parts.updated_ms -
created_ms` of first parts.

| Measure | Result | Samples |
| --- | --- | ---: |
| Wake of Cataly: prompt written to its entry found in the session file | p50 55 ms, p90 499 ms, max 2.4 s | 112 |
| A message joining a running turn: written to found (OMP takes it at the turn's end) | p50 26 s, p90 405 s | 40 |
| An answer's first part: stored to its post stored | p50 834 ms, p90 1,258 ms, max 3.1 s | 114 |

One request to Discord's REST API from this machine (`curl`, five runs): 53-62 ms on a new
connection (DNS 6-7 ms, TCP at 10-12 ms, TLS at 40-49 ms), 9.9 ms for a second request on the same
connection. The hub opens a new connection for every REST call.

The answer path is now measured by stage (`discord_answer`, `telegram_answer` and `slack_answer`
in `cataly status stats --json`: `read`, `room`, `post`, `first_part`). Against the fake Discord
(loopback, no TLS; `owner_message_is_answered_in_linked_parts`, debug build): `first_part` 29.8 ms
with `post` p50 1.1 ms, `room` 1.9 ms and `read` p50 0.24 ms, so about 27 ms of it is the store's
part (three commits and their reads).

## The release binary by part

`cargo build --release --features voice` of `v0.2.12` on this machine (glibc; the release's musl
binary is 23,880,504 bytes), unstripped for `nm --size-sort`, then stripped: 23,528,312 bytes.

| Part | Bytes |
| --- | ---: |
| `.text` | 18,069,736 |
| `.eh_frame` and `.gcc_except_table` (unwinding) | 2,138,336 |
| `.rodata` | 2,081,445 |
| Cataly's own code (28 % of the symbols): relay 1.16 MB, hub 0.75, lanes 0.70, cli 0.54, host 0.54, jobs 0.47, worker 0.33 | 5,316,530 |
| `aws-lc` (C; through `dimpl`'s `rcgen` feature under `str0m-rust-crypto`) | 1,489,825 |
| tokio | 1,032,729 |
| SQLite (C), of which FTS 265,608 | about 1,040,000 |
| openmls | 805,904 |
| str0m | 660,268 |
| combine (str0m's SDP parser) | 608,620 |
| serde_json | 445,443 |
| dimpl | 416,321 |
| rustls | 358,035 |
| cataly-voice | 333,412 |
| Embedded files (four images, the extension, migrations, instructions) | 369,679 |

In Cataly's own code, `Store::read` is compiled once per call site (1,104 symbols, 352,699
bytes), the relay pipeline once per relay (538,917 bytes for Discord, Telegram and Slack
together), and `Supervisor::spawn` 22 times (97,890 bytes). The voice build links 256 crates (88
without voice), 22 of them in two versions: the RustCrypto crates, one generation under `davey`
and `openmls`, the other under `dimpl`.

## Build settings tried (same source, `--features voice`, stripped)

Idle memory as CI measures it (empty config, 10 s after `status` answers); `cataly status` over 200
calls.

| Build | Bytes | Change | Idle resident memory | `status` p50 |
| --- | ---: | ---: | --- | --- |
| 0.2.12 as released | 23,528,312 | | 15.8-16.3 MB (three runs) | 2.7-3.4 ms |
| SQLite without FTS3, FTS5, RTREE, SOUNDEX, DBSTAT and STAT4 (`LIBSQLITE3_FLAGS`) | 22,988,440 | -539,872 | 15.4 MB | 2.5 ms |
| `opt-level = "z"` for the `cataly` package (released: `"s"`) | 22,345,720 | -1,182,592 | 15.4 MB | 2.6 ms |
| `opt-level = "s"` for 20 crates of the voice build off its audio path | 22,368,632 | -1,159,680 | 17.4 MB (one run) | 2.6 ms |
| `opt-level = "s"` for tokio, serde_json, rustls, hyper and seven more | 23,145,720 | -382,592 | 15.9 MB | 2.6 ms |
| All four together | 20,326,168 | -3,202,144 | 16.4-16.8 MB (three runs) | 2.4-3.6 ms |

The four add up (3,264,736 bytes apart, 3,202,144 together). A smaller binary did not lower the
idle resident memory: most of it is pages of the binary the kernel maps around each touched one.
Not measured here: wake latency, CPU during a voice call, macOS, arm64 and the musl release build.

## What following pull requests costs in `gh` calls

On 0.2.12 (`tests/owner.rs`, fake `gh`) an unchanged tick with two open pull requests starts `gh`
13 times, one for the list and six for each pull request.

# Smaller release binary: SQLite's unused parts and `opt-level = "z"` (2026-12-09)

Same machine as the baseline above. `cargo build --release`, stripped by the profile.

| Build | 0.2.12 | SQLite without its unused parts, `cataly` at `opt-level = "z"` | Change |
| --- | ---: | ---: | ---: |
| With voice | 23,528,312 | 21,827,096 | -1,701,216 (-7.2 %) |
| Without voice | not built here (CI printed 14,868,848) | 13,160,600 | |

`opt-level = "z"` against `"s"`, both with the SQLite change: `discord_requests_against_stock_omp`
(`tests/contract_discord.rs`, stock OMP 19.1.1, the fake model, 41 wakes a run), seven runs of each
build, alternating, with nothing else running.

| Measure, median of the seven runs' figures (lowest to highest run) | `"s"` | `"z"` | Target |
| --- | --- | --- | --- |
| Wake end to end, p50 (`discord_wake_latency`) | 11.7 ms (11.2-12.7) | 12.6 ms (11.5-14.2) | ≤ 150 ms |
| Wake end to end, p95 | 34.7 ms (31.3-62.3) | 39.1 ms (30.3-53.9) | ≤ 300 ms |
| Wake, hub part, p50 (`wake_latency`) | 2.8 ms (2.6-3.1) | 3.0 ms (2.6-3.3) | ≤ 5 ms |

`"z"` costs about 0.2 ms of the hub's part of a wake and about 1 ms end to end, and takes
1,182,592 bytes off the binary. The p95 of 41 wakes is two or three samples and moves more between
runs than between the builds. Not measured: macOS, arm64, the musl release build, CPU in a voice
call (the voice crate keeps its own optimization level).

# Following pull requests with one change probe a tick (2026-12-09)

The owner's idle hub started `gh api` 192 times an hour for the pull requests it follows, 32 s of
CPU (baseline above): six reads for each open pull request on every 3-minute tick. A tick now asks
once which open pull requests changed and reads only those in full.

`gh` starts of one tick of a `github` job with two open pull requests (`tests/owner.rs`, fake `gh`):

| Tick | Before | After |
| --- | ---: | ---: |
| First read (the list, seven reads for each pull request) | 15 | 16 (and the probe) |
| Nothing changed | 13 | 2 (the list and the probe) |
| One of the two got a review | 13 | 8 (the list, the probe, six reads) |
| The probe fails: this tick, then the ticks of the next hour | | 14, then 13 |

At the owner's config (a tick every 3 minutes) an unchanged hour is 20 probe calls plus two full
reads of each open pull request (the 30-minute backstop, 12 calls each), in place of 120 calls for
each open pull request. The probe's query ran against GitHub's API for two real pull requests
(one open with two check runs, one merged with twenty) and answered every field its digest uses.

# The answer path on the owner's hub, by stage (2026-12-09)

`main` after the three sections above (`c67df3eb`), built here as `0.2.13-dev.1` and installed on
the owner's hub from a locally signed folder. `discord_answer` in `cataly status stats --json`
after seven answers to owner messages in a text channel:

| Stage | p50 | Max | Samples |
| --- | ---: | ---: | ---: |
| `first_part`: an answer stored to its first part's post stored | 889 ms | 1,429 ms | 7 |
| `room`: the read of the source message, for a thread started from it | 362 ms | 857 ms | 7 |
| `post`: one part's post | 480 ms | 681 ms | 7 |
| `read`: one read of the waiting answers from the session file (8.6 MB) | 0.25 ms (p90 60.5 ms) | 66.8 ms | 56 |

`room`, `post` and three commits (17.4 ms each, baseline above) are the whole of `first_part`:
362 + 480 + 52 = 894 ms. `read` is outside `first_part` (the clock starts once the answer is
stored), and what it costs depends on the turn. The first read for a request parses the newest
8 MiB; every later one starts at the request and parses from there to the end of the file, so it
is cheap only while little follows the request. `replies` on the same session file an hour later
(14.6 MB, one tool result of 3.7 MB written during a turn; test build at `opt-level = "s"`): 111 ms
and then 0.0 ms for the last request in the file; 108 ms and then 105 ms on every read for the
request whose turn holds the 3.7 MB entry; 117 ms and then 108-116 ms for a request 6 MB from the
end. One such read grows the process by 11-15 MB (each line becomes a JSON value). The hub's
resident memory went from 30 MB to 69 MB in the minute that entry was written and a work session
opened (glibc build, `MALLOC_ARENA_MAX=1`), and its `read` over that hour was p50 2.1 ms, p90
48.7 ms, p99 128.6 ms (287 reads). Not done here: reading only what was appended since the last
read, and only the fields used.

One answer of Discord's API that Cloudflare does not answer itself (`GET /api/v10/users/@me`
without a token: a 401 with `cf-cache-status: BYPASS`; `curl`, five runs): 250-278 ms on a new
connection, of which connecting and TLS are 24-34 ms, and 226-241 ms for a second and third request
on the same connection. The baseline's 9.9 ms on a kept connection was `GET /gateway`, which the
edge in Seoul answers. So a REST call from this machine costs about 230 ms of round trip to
Discord whatever the hub does, and keeping a connection open would take about 30 ms off each
call (6 % of `post`), not the 45 ms the baseline assumed.

# No read of the source message when the Gateway shows no thread (2026-12-09)

The same hub with that change, built as `0.2.13-dev.2` (`f3f67871`), after twelve answers:

| Stage | Before, 7 answers | After, 12 answers |
| --- | ---: | ---: |
| `first_part`, p50 | 889 ms | 463 ms (-48 %) |
| `first_part`, max | 1,429 ms | 813 ms |
| `room`, p50 | 362 ms | 0.004 ms |
| `room`, max | 857 ms | 411 ms |
| `post`, p50 | 480 ms | 428 ms |

Eleven of the twelve lookups read nothing. The twelfth (411 ms) was the request a work session's
thread was made from 17 s before the answer: the Gateway showed that thread, so the source message
was read as before, the thread was found to be the work session's, and the pointer went to the
channel as it does on 0.2.12. No answer went to another room than 0.2.12 would have chosen. The
Gateway session was not replaced in that hour (one resume, after the last answer).

`gh` starts in that same hour (not an idle one: the owner wrote fifteen messages and a work
session ran): 64 in 57 minutes, where the idle baseline was 192 an
hour. An idle hour was not measured.

Not measured: the same on a release build (both were glibc builds made here, not the musl release
build), Telegram and Slack (the stages are recorded for them, the owner uses neither), and an
answer to a request from which the owner started a thread by hand (the fake Discord's tests cover
it; the owner's messages did not include one).

# One hour of real use, by stage (2026-12-09)

The owner's hub on the `f3f67871` build, 02:48 to 03:49: fifteen messages from the owner on
Discord, one of which became a work session that ended with a pull request. Times come from the
store's own timestamps (read-only), the hub's log, the timestamps of the two session files, and a
per-minute read of the hub process (`/proc`).

One message, from the moment it was sent (the time in its Discord ID):

| Point | Time | Whose time |
| --- | --- | --- |
| Handed to Cataly | p50 152 ms (130-281) | Discord's dispatch; the hub's part is about 5 ms |
| The ⏳ mark recorded | p50 759 ms (498-1,410) | Discord's REST API |
| Seen in the session file, Cataly awake | 232-307 ms | OMP |
| Seen in the session file, Cataly asleep | 2,008-2,453 ms | below |
| Answer stored | 3.3 s to 214 s | the model |
| Answer stored to its first part posted | p50 463 ms (392-813) | the post (428 ms) and two commits |

Of the 608 s Cataly's nineteen turns took, 575 s (94 %) were waits for the model and 39 s tool
runs. A model step averaged 7.6 s for Cataly and 4.6 s for the work session.

Waking Cataly from sleep (three wakes; the owner's `idle_sleep` was `"5m"`):

| Step | Time | Whose time |
| --- | --- | --- |
| Message to the hub | 0.15 s | Discord |
| Hub has the message to OMP's process started | 0.17-0.22 s | the hub: mostly the read of the session file below |
| Process started to its bridge connected | 0.89-1.00 s | OMP |
| Bridge connected to the prompt written | 0.09-0.10 s | the hub |
| Prompt written to seen in the session file | 0.71-0.98 s | OMP (0.12 s when awake) |

The work session (request at 03:05:13, Cataly's report at 03:22:51, 17 min 38 s):

| Stretch | Time | What |
| --- | --- | --- |
| Cataly until it hands the work on | 213.8 s | model 196.9 s in 26 steps, tools 16.9 s |
| Opening the session (`work.open`) | 8.3 s | thread and worktree 2.1 s, OMP start about 1 s, OMP until it takes the kickoff about 3.7 s, status and kickoff post |
| The session working | 826 s | model 488 s in 107 steps, `bash` 203 s |
| Proof, Cataly's check, close, report | about 41 s | the model, but for 1.2 s |

Two calls of `work.open` were refused before the third opened it, one for a note of two lines and
one for no model, each costing a model step (6.2 s and 7.5 s): the refusal named one fault at a
time.

The hub process used 9.6 s of CPU in the hour (0.28 % of a core; 0.03-0.05 s in an idle minute)
and its resident memory went from 20 MB to 30 MB, then to 69 MB in the minute a tool result of
3.7 MB was written to Cataly's session file and the work session opened (glibc build,
`MALLOC_ARENA_MAX=1`).

## The session-file reads, before and after

`replies` and `read_branch` on that session file an hour later (14.6 MB, 2,985 entries; a test
build at `opt-level = "s"`, one thread, `MALLOC_ARENA_MAX=1`; the resident memory is the test
process's):

| Read | Before | After |
| --- | --- | --- |
| A reply read for a request whose turn runs on, first | 108 ms, +11 MB | 30 ms, +3 MB |
| The same request read again | 105 ms each time | 11-12 ms each time |
| A reply read for the newest request, first, then again | 111 ms, then 0.0 ms | 26 ms, then 0.04 ms |
| `read_branch` (a session resumed or checked) | 239-247 ms, +9 MB | 25-28 ms, +3 MB |

Before, each line read was built as a JSON value, a 3.7 MB tool result included, and a request
waiting for its answer was read from its position to the end of the file every time. Now a line is
built only when its `type`, `customType` and `message.role` say it can matter; `read_branch` takes
the fields it uses from the line; and a reply read keeps the place of the lines that spoke (437
here), reads those and then only what the file gained. Every one of the 2,985 entries was read by
its fields; none needed the whole-entry fallback.

Not measured: the hub itself with these reads (the figures are the functions on the owner's file,
not a hub run), the musl release build, and a wake of Cataly end to end after the change.

## The generic paths built once (2026-12-09, Linux x64, `--features voice`, stripped)

Three pieces of code were compiled once for every type they were used with. Each now has one body
behind a thin generic front; what they do is unchanged. Same machine, same source otherwise, the
release profile as shipped:

| Build | Bytes | Change |
| --- | --- | --- |
| `main` (`9c6e4393`) | 21,878,424 | |
| + `Store::read` and `Supervisor::spawn` with their types erased | 21,230,616 | -647,808 |
| + the relay pipeline's relay-independent part (`pipeline::Core`) | 20,960,920 | -269,696 |

From their symbols the first two had been estimated at 0.3 to 0.4 MB together; the fall is
larger. A read now boxes its closure and its result (two small allocations). The pipeline calls a relay through a vtable in the places that run
once per request or answer (the answer room's lookup, the seen and done marks, the stop reply, the
room's facts); posting an answer's parts is still compiled for each relay.

Not done: the two embedded panel images (194,580 bytes together). They are already progressive
JPEGs at quality 85 with 4:2:0 colour. A second lossy pass at quality 80 would save 70 KB (0.3 % of
the binary) at a PSNR of 35 dB against the present files, on the owner's artwork.

### `opt-level = "s"` for the voice crates off the audio path: not taken

The setting tried on 0.2.12 (20 crates: `openmls` and its parts, `davey`, `str0m` and its parts,
`dimpl`, `sctp-proto`, `rcgen` and four more) saved 1,159,680 bytes and showed 1.5 MB more idle
resident memory in its one run. Measured again:

| | As released | With the setting |
| --- | --- | --- |
| Idle, empty config, 10 s after `status` answers (8 runs each; mean, range) | 14.3 MB (13.7-14.9) | 14.8 MB (14.3-15.2) |
| of that, anonymous | 3.2 MB (2.8-3.6) | 3.4 MB (3.0-3.7) |
| of that, pages of the program file | 11.1 MB (10.8-11.4) | 11.5 MB (11.3-11.6) |
| Idle with voice configured, before a call (`voice_hub measure`, 4 samples each) | 16.0-16.5 MB | 17.2-17.9 MB |
| CPU during a call, Discord WebSocket and GPT-Live WebRTC (2 runs each) | 3.6-3.8 % and 5.6-6.9 % | 3.5-4.1 % and 5.7-6.5 % |
| Speech end to first audio out | 341-399 ms | 338-378 ms |

The first three rows are the 0.2.12 binaries of that experiment; the last three are this branch
built both ways, while other builds ran on the machine. A call costs the same either way. The
memory is real: with an empty config 0.4 MB more of the program file stays resident and the
anonymous part differs by less than its spread; with voice configured the idle hub holds about
1.2 MB more (not split into its parts). A hub runs for weeks, so 1.2 MB of memory for 1.2 MB of
disk is not taken.

### AWS-LC in the voice build

`aws-lc-rs` and `aws-lc-sys` (a C library built with cmake and NASM) come in through one edge:
`str0m-rust-crypto 0.7.0` enables `dimpl`'s `rcgen` feature without condition, and `dimpl 0.9.0`
makes its self-signed DTLS certificate with `rcgen` on `aws-lc-rs`. No feature of Cataly's can cut
that edge, and supplying our own certificate does not remove the dependency (tried: 256 bytes
larger). Everything else in the tree already runs on `ring` (HTTPS and WebSockets) or RustCrypto
(SRTP, DAVE).

The fix is merged upstream and not released: dimpl pull request 225 (merged 2026-12-07) makes the
certificate through the selected crypto provider; str0m pull request 1222 waits for that release.
A throwaway copy built with `dimpl` at that commit was 19,748,248 bytes, 2,130,176 fewer (-9.7 %),
with no AWS-LC string left, and passed `transports` (23, real str0m-to-str0m DTLS handshakes) and
`voice_hub` (23). Nineteen crates leave the lock file and seven come in (ML-KEM and SHA-3, all
MIT or Apache-2.0). With that release the DTLS handshake of the GPT-Live WebRTC link moves from
AWS-LC to RustCrypto; a live call has to be tried then. Cataly's side is a version bump.

The doubled RustCrypto generations (40 crate pairs) wait on `davey` and `openmls`: only the
`openmls 0.10` release candidates are wholly on the new generation, and `davey 0.2.0` is the
newest `davey`.

## The owner's hub while idle, after the changes up to the session-file reads (2026-12-09)

`main` at `9c6e4393` built as `0.2.13-dev.3` and installed on the owner's hub: the first hour after
its start, Cataly asleep throughout, no work session, the same config as the 0.2.12 idle measure
above. Read from `/proc/<pid>/stat` once a minute and from the hub's children every 20 ms. Release
builds ran on the same machine at low priority during the hour, so the CPU seconds are upper
figures; the counts are not affected.

| Measure | 0.2.12 | This build |
| --- | --- | --- |
| Programs started for pull requests and notifications (`gh`) | 224 an hour | 69 an hour |
| `omp` runs | 12 an hour (`usage`) | 21 an hour (start-up probes included) |
| CPU of the children the hub reaped | 35.8 s an hour over its uptime | 47.8 s in the hour |
| The hub's own CPU | 2.8 s an hour | 6.7 s in the hour, 4.8 s of it in two ticks of the backup job |
| Resident memory | 17.9-18.2 MB | 19.8 MB at start, 22.3 MB after the first backup tick, 32.8 MB after the second |
| of that, anonymous | 4.5-4.8 MB | 4.6 MB at start, 18.9 MB after the second backup tick |

The `gh` starts fell as intended. No message came in that hour. Eight hours later the owner wrote
six requests on Discord in ten minutes (Cataly woke from sleep for the first; the session file was
14.7 MB), and two more messages were given from the command line. `cataly status stats` on that
hub, beside the hour measured on the build before the session-file reads changed (`f3f67871`, same
hub, same session):

| Stage | Before the reads changed | This build |
| --- | --- | --- |
| One read of the waiting answers (`read`) | p50 2.1 ms, p90 48.7, p99 128.6, max 149.5 (287) | p50 0.4 ms, p90 24.1, p99 41.9, max 45.9 (75) |
| Answer stored to first part posted (`first_part`) | p50 463 ms (12) | p50 490 ms (6) |
| One part's post (`post`) | p50 428 ms (15) | p50 454 ms (6) |
| Prompt written to its entry found in the session file (`confirm`) | p50 141 ms (19) | p50 128 ms (9) |
| The hub's part of a wake (`wake`) | p50 5.9 ms, max 16.3 (14) | p50 9.5 ms, max 18.1 (8) |
| Store commit | p50 16.9 ms (427) | p50 17.6 ms (1,000) |

The read of the waiting answers is the stage the change was for: its slow end fell to a third. The
posts are Discord's time and did not move. The hub's part of a wake holds one store commit, and
eight samples do not tell 9.5 ms from 5.9 ms. Not measured: the whole of the wake from sleep (the
log has when Cataly woke, not when the message arrived), and a work session opened on this build.

What stands out is the backup job. Its tick every 30 minutes is where the hub's own CPU now goes
(2.8 s, 2.0 s and 0.9 s in three ticks, against 1.9 s for everything else in an hour), and each of
the first two left the hub holding more memory (3.8 MB, then 10.5 MB, all anonymous). This is a
backup that is being refused, not one that runs: the job reads every file changed since its last
commit to look for secrets, one session file here holds a key, so the tick is refused, nothing is
committed, and the next tick stages and reads the same files again, two of 14.6 MB among them. A
backup that goes through reads a file once. The idle hour of 0.2.12 above was measured while the
backup still went through.

The owner had the key taken out of the file that afternoon; the next tick committed.

## Soak and idle wakes after the changes (2026-12-09, Linux x64, release build)

`hub_soak`, 2000 iterations (400 owner messages on Discord, 1600 from the command line, 20 restarts
of Cataly, 40 work-session cycles, 900 job ticks), run the same afternoon on the same machine:

| Measure | 0.2.12 (`a4900cc1`) | `main` with every change above (`6d3f7f62`'s tree) |
| --- | --- | --- |
| Anonymous memory at 1000 / 1400 / 2000 iterations | 12.1 / 14.2 / 16.5 MiB | 12.2 / 15.0 / 16.7 MiB |
| Its slope after the warm-up, per 1000 iterations | 5,259 KiB | 5,368 KiB |
| Pages of the program file resident | 13.2 MiB, flat | 11.2 MiB, flat |
| Resident at 2000 iterations | 29.8 MiB | 27.9 MiB |
| Descriptors, threads, live tasks | 30-31, 13, 43 | 30-31, 13, 43-44 |
| Time | 163 s | 164 s |

No change kept more memory with use: the two runs rise alike, and nothing else moves. The rise
itself is older than both (it is the allocator keeping freed memory, "Heap slope" above) and is
larger than the 2026-11-26 run recorded there (13.2 MiB at 2000 iterations).

The idle hub's wakes, counted per thread over two minutes on the owner's hub (Cataly awake and
idle, no work session): 6.6 a second in all, 1.0 from the stall detector's thread, 5.4 from the
two runtime threads, 0.2 from the store's writer; 0.08 s of CPU in those two minutes, 2.4 s an
hour. Of the timers once listed to trim, the two that tick every second are the stall detector and
the heartbeat it watches, which have to stay apart to detect anything, and the others (every 30 or
60 s) are under 0.2 wakes a second together. They are left as they are.

## Soak with the service unit's allocator settings (2026-12-10, Linux x64, release build)

`hub_soak`, 2000 iterations as above, run twice in a row on the same machine with the settings the
service unit gives the hub: `MALLOC_ARENA_MAX=1`, `MALLOC_MMAP_THRESHOLD_=131072`,
`MALLOC_TRIM_THRESHOLD_=131072` (glibc 2.39), on `8500a93b` with the soak's budget added:

| Measure | First run | Second run |
| --- | --- | --- |
| Anonymous memory at 1000 / 1400 / 2000 iterations | 6.2 / 6.3 / 6.5 MiB | 6.2 / 6.4 / 6.5 MiB |
| Its slope after the warm-up, per 1000 iterations | 972 KiB | 834 KiB |
| Resident at 2000 iterations | 17.8 MiB | 17.7 MiB |
| Descriptors, threads, live tasks | 31-32, 14, 43-44 | 31-32, 14, 43-47 |
| Time | 192 s | 172 s |

With these settings the slope is under a fifth of the 2026-12-09 runs above, which record none of
them. The weekly soak workflow (`.github/workflows/soak.yml`) runs with the same settings and holds
the slope to about three times the larger of these two (`CATALY_SOAK_ANON_KIB`), for the noise of a
shared runner; a GitHub runner itself has not been measured.

## Memory by allocator (2026-12-09, Linux x64)

The released binaries are linked against musl; a build from source and CI's release job are linked
against glibc. The two keep freed memory very differently, so the hub's memory was measured on
both: 0.2.12 as released (musl), and `main` built here (glibc) under the settings of the systemd
unit. Anonymous memory is the hub's own data; the rest of the resident figure is pages of the
program file.

| Measure | 0.2.12 released (musl) | glibc, default | glibc, one arena (the unit until now) | glibc, one arena, thresholds pinned (the unit now) |
| --- | --- | --- | --- | --- |
| Idle on an empty config: resident, anonymous | 12.8 MB, 2.4 MB | 15.9 MB, 3.2 MB | | |
| Anonymous before and after a backup tick that reads one 15 MB file | 2.4 MB, 2.5 MB | 3.4 MB, 18.9 MB (34.2 MB after the second tick) | 2.9 MB, 18.3 MB | 3.1 MB, 3.2 MB |
| Anonymous after the soak's 2000 iterations | 6.2 MB | 17.1 MB | 8.8 MB | 7.9 MB |

glibc raises its mmap and trim thresholds each time a large block is freed, so after the first
15 MB buffer every later one is taken from the heap and stays there. That is how the owner's hub,
on a build from source, went from 4.6 MB of anonymous memory to 18.9 MB in two backup ticks and to
28.5 MB in a day. Setting `MALLOC_MMAP_THRESHOLD_` and `MALLOC_TRIM_THRESHOLD_` to their starting
values (131,072 bytes) stops the raising: a large buffer is mapped, and unmapped when freed. Either
one alone has the same effect on the backup case. The unit sets both beside `MALLOC_ARENA_MAX=1`.
musl reads none of them and needs none: it gave the buffer back by itself.

The store's page caches were 2 MiB for the writer and 512 KiB for each of two readers. Halved (1 MiB
and 256 KiB), the soak under the unit's settings ends at 6.6-6.7 MB of anonymous memory where it
ended at 8.1 MB (two runs each, side by side), in the same time (215-218 s for all four): the store
read through a smaller cache is a read of pages the kernel already holds.

What the released hub holds of its own is therefore about 2.5 MB on an empty config, 4.5 to 4.8 MB
on the owner's idle hub with its store (0.2.12, measured above) and about 6 MB after the soak; the
10 to 13 MB beside it in its resident figure are pages of its own program file, which the kernel
keeps only while nothing else wants the memory.

## Bundled SQLite compiled for size (2026-12-11, macOS arm64)

Stripped binaries on `fd9663e5`, Rust 1.100.1, `cargo build --locked --release` with and without
`--features voice`. The only change between builds was `opt-level = "s"` for `libsqlite3-sys`
(`-Os` instead of `-O3` for the bundled C code).

| Build | Before | After | CI limit |
| --- | ---: | ---: | ---: |
| Without voice | 9,992,416 B | 9,563,184 B | 9,760,000 B |
| With voice | 16,466,640 B | 16,020,880 B | 16,470,000 B |

Six paired runs linked the exact bundled SQLite archives from those builds against the same
store schema and statements: 500 event-and-delivery transactions at `synchronous=FULL` in WAL
mode and 5,000 reads of 64 events on a separate read-only connection, after warming up both
paths. Commit p50 was 63–68 µs before and 64–67 µs after; p95 was 83–139 µs and 82–87 µs.
Cached reads took about 1 µs more: p50 7–8 µs before and 8–9 µs after, p95 9 µs and 10 µs.
SQLite compile options, row contents and integrity checks matched.

Switching to the smaller miniz Deflate backend, size-optimizing the ZIP crates and sharing the
metadata HTTP path saved about 50 KB together on this machine, not enough for the Linux voice
overruns (128,680 B on x64, 109,464 B on arm64). The ZIP backend and archive verification are
unchanged. Linux artifact sizes and store timings were not measured locally.

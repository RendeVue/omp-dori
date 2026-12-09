# Contributing

This repository holds Cataly's source, its releases and its front page (`README.md`).

## Build from source

You need the Rust toolchain from `rust-toolchain.toml` and [Bun](https://bun.sh) for the OMP
extension in `extension/`.

```sh
cargo build --release                    # add --features voice for Discord voice
```

The binary lands in `target/release/cataly`. `sh scripts/third-party-notices.sh` writes the
third-party licences, `THIRD-PARTY-NOTICES.txt`, that every release ships per target as
`THIRD-PARTY-NOTICES-<target>.txt`.

## Build and test

You need the Rust toolchain from `rust-toolchain.toml` and [Bun](https://bun.sh) for the OMP
extension.

```sh
cargo build
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --no-fail-fast
cargo test --locked --no-fail-fast --workspace --features voice   # the voice build
cd extension && bun install --frozen-lockfile && bun run typecheck && bun test
```

Every test works in its own temporary directory: `/tmp/cy-<pid>-<n>` for a hub sandbox from
`tests/support`, `cataly-unit-<tag>-<pid>-<n>` in the temp folder for a unit test's `scratch`. A
guard removes it when the test ends, after stopping the processes it started, read-only install
folders included; a directory it cannot remove fails the test. To keep a failed test's directory
for debugging, set `CATALY_TEST_KEEP=1`: the test prints the kept path. New tests take their
directory from `TestHub`, `support::TempRoot` or `scratch`, never from `std::env::temp_dir()`
directly.

`cargo deny check` checks advisories and dependency licences against `deny.toml`. Every new
dependency is recorded in `docs/third-party.md` with its licence and source. Read
`docs/provenance.md` ("How new code stays clean") and `docs/principles.md` before you write code.

An optional pre-commit hook runs the format check and both clippy builds before each commit:

```sh
git config core.hooksPath .githooks
```

## Continuous integration

`.github/workflows/ci.yml` runs on every pull request, every push to `main`, nightly and on a
manual dispatch, on the four release targets: `linux-x64` (`ubuntu-latest`), `linux-arm64`
(`ubuntu-24.04-arm`), `darwin-arm64` (`macos-latest`) and `darwin-x64` (`macos-15-intel`). A
pull request runs the two Linux targets only, unless it has the label `macos` when the run's
`targets` job runs: add the label, then re-run all jobs. A dispatch takes `os` = `linux`,
`macos` or `all` (the default) to pick the Linux or macOS rows.
Every job sets up through `.github/actions/setup`: the toolchain from `rust-toolchain.toml`, the
Cargo cache per OS, CPU, target and `Cargo.lock`, and Bun with its cache per `extension/bun.lock`.

- `build (<target>)`: the format check, clippy and the tests without voice, the Bun tests and
  type check of the extension. `build with voice (<target>)`, beside it: clippy and the tests of
  the workspace with voice. The tests run through `scripts/ci-test.sh`: one build, then each test
  target as its own `cargo test`, one per CPU at once on GitHub's Linux runners, three at once on
  the self-hosted runners below (which share one machine) and one at a time on macOS.
- `release build (<target>)`: both release builds, binary size and idle memory, beside `build`.
- `cargo deny`: advisories, bans, licences and sources (cargo-deny 0.22.1, checked against its
  published SHA-256), then `scripts/dependency-count.sh`: the packages the default and the voice
  release build depend on (proc macros included) on each of the four release targets, each equal
  to its line in `scripts/dependency-ceilings`. A pull request that changes a count sets it there,
  and one that adds a dependency says why.
- `contract against OMP (<target>)`: every `contract*` test against stock OMP 19.1.1, the
  minimum supported release.
- `contract against latest OMP (<target>)`: the same tests against the latest stock release,
  resolved once per run by the `targets` job. Both contract jobs run on PRs, pushes, nightly,
  manual dispatches and release calls, and verify the executable against the release's
  `SHA256SUMS.txt` before running it. The release workflow requires a green run of this CI
  workflow on the tagged commit before it builds.
- `release smoke (<target>)`, on pushes to `main` and dispatches only: the release binary built
  with a throwaway key, installed by `install.sh` from a signed local folder into an empty home,
  then `cataly version` and `cataly health`.

A newer push to a pull request or to `main` cancels the older run's checks, so on `main` only the
newest commit is tested to the end; a release runs the full CI on its tagged commit when that
commit has no green run. Closing or merging a pull request cancels its running checks. On macOS
the tests' waits for something to happen are three times as long (`CATALY_TEST_PATIENCE`, read
by `tests/support`); what they check is the same on every target. Debug and test builds keep line
tables only (`CARGO_PROFILE_DEV_DEBUG=line-tables-only`): panics keep their file and line, at
half the build size. Windows is not a target.

With the repository variable `CUE_RUNNER` set to `on`, `targets`, `cargo deny` and the two
`linux-x64` build jobs run on the owner's self-hosted runners (labels `self-hosted`, `linux`,
`x64`, `cue`; several instances on one machine) instead of `ubuntu-latest`, for pushes and for
pull requests from branches of this repository. The `linux-x64` release build, release smoke and
contract jobs stay on `ubuntu-latest`, where they take about half as long. A fork's pull request,
and the CI that `release.yml` calls, always run on GitHub's runners. Each runner keeps its own
Cargo target folders on the machine's disk (`~/.cache/cataly-ci/targets`), per job, target and
`Cargo.lock`, shared by every branch (Cargo rebuilds what a branch changed), at most 5 per runner;
one unused for 7 days goes, and while less than 16 GiB is free the least recently used go first.
The machine needs a disk with room for that floor besides the system and three runners' build
folders (about 9 GiB each), so that three jobs starting together after a `Cargo.lock` change do
not fill it. It also needs, besides
the Actions runner: `rustup` owned by the runner user, a C toolchain with `cmake`, `git`, `curl`,
`unzip`, `jq`, `gh`, `openssl` and `flock`. Unset the variable (or set it to anything else) and
the jobs go back to `ubuntu-latest`.

Between jobs, `scripts/cue/disk-guard.sh` keeps the same 16 GiB free on that machine: every
5 minutes it removes the least recently used target folders no job is using, then the runner
user's files in `/tmp` older than 6 hours. Install it as root:

```sh
install -D -m 0755 scripts/cue/disk-guard.sh /usr/local/lib/cataly-ci/disk-guard.sh
install -m 0644 scripts/cue/cataly-ci-disk-guard.service scripts/cue/cataly-ci-disk-guard.timer /etc/systemd/system/
systemctl daemon-reload && systemctl enable --now cataly-ci-disk-guard.timer
```

In a fork, no workflow runs (each would spend the fork owner's Actions minutes, macOS at ten
times the rate) unless the fork sets the repository variable `FORK_CI` to `on`. A pull request
from a fork into `vntrevx/Cataly` still runs the full CI here, in this repository.

### Reruns

`.github/workflows/ci-watch.yml` (logic in `scripts/ci-watch.sh`) runs when a ci run finishes,
every 15 minutes and on dispatch, on the cue runners while `CUE_RUNNER` is `on`. For each open pull
request it runs the failed jobs of a failed ci run again until the run's third attempt; a third
failure stays for a person to read. It never merges, and it never runs pull request code.

Main gets the same retries for the newest ci run of a push to `main`; a run cancelled by a newer
push is left alone. When that run fails on its third attempt, the issue "main CI fails after 3
attempts" opens with the commit, the run and the failed jobs, or the open one is updated. The next
main run that passes closes it, so it never needs a pull request.

### Following OMP releases

`.github/workflows/omp-follow.yml` runs after each nightly or manually dispatched ci run on `main`
(never after a pull request or push run) and reads that run's `contract against latest OMP` jobs.
`TESTED` in `src/omp/mod.rs` is the one place that names the newest OMP the contract suite passed
on; `cataly health` uses it for its "untested above" note. For a release newer than `TESTED`:

- passed on all four targets: the pull request "Mark OMP vX.Y.Z as tested" from the branch
  `omp/tested` raises `TESTED`, and closes the open issue for that release when it merges. It is
  opened with `GITHUB_TOKEN`, so CI does not run on it by itself; its body links the contract run
  as the evidence. Close and reopen it to run CI.
- failed on any target: the issue "OMP vX.Y.Z breaks the contract suite" lists the failing tests
  of each failed target with its job link and log excerpt, and says whether the minimum OMP failed
  on the same run. Cataly then adapts to that release; it never patches OMP.

An open pull request or issue is updated, never duplicated; a pull request for a release closed
without merging is left alone. A run that skipped or cancelled a target raises nothing. Only the
job that writes the pull request has `contents: write` and `pull-requests: write`, and only the
one that writes the issue has `issues: write`. The logic is `scripts/omp-follow.sh`; its
`--dry-run` prints every change instead of making it, and `cargo test --test omp_follow` runs it
against the fake `gh`.

### Weekly soak

`.github/workflows/soak.yml` runs `hub_soak` (`tests/soak.rs`, release build) on one linux-x64
runner every Monday and on a manual dispatch, never on a pull request, with the allocator settings
the service unit gives the hub. Besides the descriptors, threads and live tasks the test always
holds level, the workflow sets `CATALY_SOAK_ANON_KIB`, a budget for the anonymous memory's slope
after the warm-up; a soak over it fails the run. The figure the budget comes from is in
`docs/measurements.md`. To run the same check by hand, set the variables of the workflow's `env`
and run `cargo test --release --test soak -- --ignored --nocapture --test-threads=1 hub_soak`.

## Releasing

1. Merge the release pull request (version in `Cargo.toml`, `CHANGELOG.md`, and the GitHub
   release notes as `release-notes/v<version>.md`) and wait until ci on `main` is green for that
   commit.
2. Tag that commit `v<version>` and push the tag. `.github/workflows/release.yml` checks the tag
   and that the commit is on `main`, reuses the green ci run of that commit (its link is in the
   run; without one the full CI runs again, about an hour and a half), builds each target twice
   and compares the builds, and uploads `binary-<target>` with each binary's SHA-256. Its summary
   lists the digests and the next command.
3. In a clean checkout of the tag, on Linux x64, with `gh` and `npm` logged in and the release key
   in `~/.config/cataly-release`: `sh scripts/publish.sh <version>` (add `--prerelease` for a
   version such as `1.2.0-rc.1`, `--notes <file>` for notes kept elsewhere). It checks the run and
   the digests, signs with `scripts/release.sh` into `release-local/v<version>`, installs and
   upgrades in empty homes, then drafts, uploads, reads back and publishes the GitHub release and
   publishes the npm packages. A failed step is fixed and the same command run again; it continues
   where it stopped. `--dry-run` shows every change to GitHub and npm without making it, and
   `cargo test --test publish` runs both scripts against the fake `gh` and `npm`.

### Supported range

A release supports `cataly update` straight from the two releases before it, and `cataly rollback`
to them: it reads what they wrote (the store, the config file, session records), and what it writes
they can read. Code that only an older release needs may be removed; the changelog says so when it
is.

## Hosted-tool safety

Cataly's hosted-tool policy table controls availability and denial together. In chat and work
sessions, `eval = "on"` (the default) offers `eval` with the owner's OMP approvals; `"ask"`
requires approval for each call and `"deny"` hides the tool and its helper guidance. Look-only work
sessions always deny it. Debug and LSP remain offered when enabled by the owner, with the owner's
approvals intact. Owner-installed MCP servers and extensions are trusted
code, not sandboxed plugins; the startup report identifies their live non-stock tools.

The shell veto is an accidental-command guard, not a sandbox. It examines submitted commands, not
arbitrary scripts, subprocesses, debug adapters or language servers. `NO_REDEEM` disables only OMP's
automatic reset redemption; explicit CLI/API redemption, metered fallback, auxiliary model tools and
already-enabled overage are separate paths. A hard no-spend guarantee needs credential isolation,
an endpoint-restricted inference gateway with server-side budgets, and protection of owner state and
hub controls. That isolation is not built. Do not describe tool denial or a cost ceiling as a billing
firewall. See [`DESIGN.md` 9.2](DESIGN.md#92-accidental-spend-guards-fallback-allowed).

## Licence

Cataly is licensed under the MIT License (see `LICENSE` and `NOTICE`), and so is every
contribution: by opening a pull request you license your change under MIT. Bring in only code you
wrote or may license under MIT. The `provenance` check (`scripts/provenance-check.sh`) refuses
history or names from projects Cataly takes nothing from
([`docs/provenance.md`](docs/provenance.md)).

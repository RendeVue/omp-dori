# Provenance

Cataly is licensed under the MIT License (`LICENSE`); releases up to 0.2.10 were published under
AGPL-3.0-only. Every contributor's code comes in under the same MIT licence, so the code must be
theirs to license. This page records where the code comes from.

## Where the code comes from

- **Written anew from behaviour specs.** Cataly 0.2.0 was written from the 13 behaviour specs in
  `spec/`. A spec states what the product does, not how: before it was committed, each was
  audited to remove code, identifiers, file layouts and sentences taken from elsewhere. The
  code, its structure and its names were then written from the specs by agents that had not seen
  the earlier product's code.
- **After 0.2.0.** From 2026-11-26 the code and the specs also grew through the owner's own work
  and through outside contributors' pull requests (see "Contributors" below). Those steps were not
  limited to agents that had not seen the earlier product, and `spec/` was edited along the way
  up to 0.2.10.
- **Reused earlier material.** The earlier material in Cataly is:
  - Rust the owner wrote himself, 12 files, 4,215 lines, from commit `bcacce5` of the earlier
    product's repository (table below). Each file passed four checks before it was used:
    1. every line is attributed to the owner in that repository's history;
    2. the file is not a translation of code from a third-party project;
    3. it carries no name, comment or data layout from a third-party project;
    4. a module of `DESIGN.md` needs what it does.

    Every file was then adapted to this repository's names, errors and modules.
  - The portrait `docs/cataly-portrait.webp`, which the owner made with an AI image tool and
    added to the earlier product's repository on 2026-11-20, and three images made from it and
    added here on 2026-11-26: `assets/avatar.jpg`, `assets/panel-banner.jpg` and
    `assets/panel-thumb.jpg`.
  - Six lines of heading and navigation markup in `README.md` and `README.ko.md`: the centred
    `Cataly` title and the "Get started" and "How it works" links (`시작하기` and `작동 방식` in
    Korean). They are identical to markup that contributor tknmaxxer wrote for the earlier
    product's front page.
- **Nothing third-party from the earlier product.** Nothing from the third-party project the
  earlier product was based on is included in Cataly.
- **Dependencies.** Other people's code enters only as declared dependencies, each listed in
  `docs/third-party.md` with its licence and source: crates, and OMP extensions installed at run
  time, whose files are never in this repository.
- **Front page written anew.** On 2026-12-02 the README files and their diagrams
  (`docs/flow*.svg`) were replaced. The earlier front page had kept text and diagrams from the
  earlier product that another contributor wrote; apart from the six lines of markup above, the
  new text, example and diagrams share no wording or diagram with them.
- **The 0.2.11 redesign is not a clean-room step.** In December 2026 the agents that reshaped
  Cataly for 0.2.11 read the existing code and a table of every feature, then rebuilt features
  in Cataly's own way or removed them. `CHANGELOG.md` lists what changed.

| Reused file | Now in |
| --- | --- |
| `m1/rpc_frames.rs`, `m1/rpc_client.rs` | `omp::rpc` |
| `m1/fs_helpers.rs` | merged into `sys::fs`, which already covered it |
| `m1/omp_probe.rs` | `omp::launch`, `host::headless`, `omp::transcript` |
| `m2/dialogs.rs` | `host::dialogs` |
| `m2/session_control.rs` | `host::headless` |
| `m2/turn_events.rs` | the session actor's event task in `host::headless` |
| `m2/transcript.rs` | `omp::transcript` |
| `m2/discord_gateway.rs` | `relay::discord::gateway` |
| `m1/discord_rest.rs` | `relay::discord::Rest` |
| `m1/discord_types.rs` | `relay::discord::types` |
| `m3/discord_threads.rs` | `relay::discord::threads` |

## Contributors

Until Cataly moved to the MIT License on 2026-12-02, contributors accepted a contributor licence
agreement (`CLA.md`, removed with that move) in their pull request: they ticked its box or wrote
its sentence.

- betive37 (Jae Hyun) authored 286 of the commits on `main`, from 2026-11-26 to 2026-11-29,
  through 69 merged pull requests (#281 to #411); each has the CLA ticked and its sentence
  written. He had also worked on the earlier product's repository, where he is named in its
  licence and wrote pull requests.
- tknmaxxer, GeonWoo Jeon, Momentum96, devkade, kmj0106 and foxion37 contributed through pull
  requests with the CLA ticked.
- remorser58 (#449) and pjhsion (#459) did not accept that agreement; both pull requests were
  merged on 2026-12-02, before the move to MIT. In #449 the owner's account ticked the CLA box in
  the description by mistake at 09:08:06 UTC and unticked it at 09:08:26 UTC; that tick was never
  the contributor's. After the move, each contributor wrote in the pull request that their
  contributions to Cataly are licensed under the MIT License (remorser58 at 12:03 UTC, pjhsion at
  20:47 UTC). No release up to 0.2.10 contains either contribution.

## Evidence

- `spec/`: the behaviour specs written for 0.2.0, as edited up to 0.2.10.
- `docs/cleanroom-log.md`: a dated record of every spec, audit, reused file and implementation
  task of the 0.2.0 build (who did it, what they were allowed to read, and the result, including
  the details of the four checks), and the later facts added on 2026-12-03.
- The git history of this repository.

This record lowers the risk of a copyright dispute; it is not a legal opinion.

## How new code stays clean

For everyone who contributes:

1. **Work from behaviour.** Start from `spec/`, `DESIGN.md` and the public documentation of the
   software Cataly talks to (OMP, Discord, Telegram, Slack, crates, operating systems). Names,
   structure, messages and prompts are written here, for Cataly.
2. **Bring in no code from projects with incompatible licences.** Code, text or data from another
   project may enter only if its licence is compatible with MIT, and only as a declared
   dependency or with its licence kept. If you are unsure where something comes from, say so in
   your pull request.
3. **Declare dependencies.** Every dependency is recorded in `docs/third-party.md` with its
   version, licence and source; `cargo deny check licenses` checks the crates against `deny.toml`.
   An OMP extension from another project may be a dependency too, installed at run time from its
   own repository at a pinned commit and never committed here or shipped in a release
   (`DESIGN.md` 10.2).
4. **Pass the provenance check.** `scripts/provenance-check.sh` runs on every pull request and
   every push to `main` (the `provenance` workflow). It refuses a branch grown from another
   project's history and an added line that names a project Cataly takes nothing from.

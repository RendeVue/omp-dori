//! Owner jobs end to end through the real hub, against fake `gh` and fake `omp` (milestone 1
//! acceptance checks 7, 8, 9, 10 and 12). Ticks are dry runs (`cataly job run`), which use the same
//! rules as live ticks on their own memory.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

mod support;

use std::process::Command;
use std::time::Duration;

use serde_json::{Value, json};
use support::TestHub;

/// The head commit of PR `number` in the fixtures.
fn head(number: u64) -> String {
    format!("{number:040x}")
}

fn now_ms() -> i64 {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis(),
    )
    .unwrap()
}

/// A hub whose OMP is the fake one; `jobs` is appended to the config.
fn hub_with_fake_omp(jobs: impl Fn(&TestHub) -> String) -> TestHub {
    let hub = TestHub::new("");
    let omp = hub.install_fake("omp");
    let config = format!("[omp]\npath = \"{}\"\n\n{}", omp.display(), jobs(&hub));
    hub.write_config(&config);
    hub
}

fn gh_json(hub: &TestHub, file: &str, value: &Value) {
    hub.fixture("gh", &format!("{file}.json"), Some(&value.to_string()));
}

fn pr_row(number: u64, author: &str) -> Value {
    json!({
        "number": number,
        "title": format!("Change {number}"),
        "state": "OPEN",
        "url": format!("https://github.com/o/r/pull/{number}"),
        "author": { "login": author }
    })
}

/// Fixtures of one open PR with no activity.
fn quiet_pr(hub: &TestHub, number: u64) {
    let base = format!("repos_o_r_pulls_{number}");
    let sha = head(number);
    gh_json(
        hub,
        &base,
        &json!({ "number": number, "state": "open", "merged": false, "title": format!("Change {number}"),
                 "head": { "sha": sha } }),
    );
    for list in ["comments", "reviews", "commits"] {
        gh_json(hub, &format!("{base}_{list}"), &json!([]));
    }
    gh_json(
        hub,
        &format!("repos_o_r_issues_{number}_comments"),
        &json!([]),
    );
    gh_json(
        hub,
        &format!("repos_o_r_commits_{sha}_check-runs"),
        &json!({ "check_runs": [] }),
    );
    gh_json(
        hub,
        &format!("repos_o_r_commits_{sha}_status"),
        &json!({ "statuses": [] }),
    );
}

fn comment(id: u64, login: &str, body: &str) -> Value {
    json!({ "id": id, "user": { "login": login }, "body": body,
            "html_url": format!("https://github.com/o/r/pull/1#c{id}") })
}

#[test]
fn pr_follower_without_refs_does_not_require_gh() {
    let mut hub = hub_with_fake_omp(|hub| {
        format!(
            "[jobs.pr]\nkind = \"pr\"\nenabled = false\ngh = \"{}\"\n",
            hub.root.join("missing-gh").display()
        )
    });
    hub.start();
    assert!(hub.tick("pr").is_empty(), "nothing to follow");
    assert!(hub.stop().success());
}

/// Check 7: baseline reports nothing old; a new PR, a review by someone else and a failed check
/// each produce one event; own and bot comments do not.
#[test]
fn github_watch_reports_each_new_thing_once() {
    let mut hub = TestHub::new("");
    let gh = hub.install_fake("gh");
    let omp = hub.install_fake("omp");
    hub.write_config(&format!(
        "[omp]\npath = \"{}\"\n\n[jobs.gh]\nkind = \"github\"\nenabled = false\ngh = \"{}\"\nnotifications = false\nbots = [\"ci-bot[bot]\"]\nrepos = [{{ repo = \"o/r\", authors = [\"me\"] }}]\n",
        omp.display(),
        gh.display()
    ));
    // Before the baseline: one PR with an old comment by someone else and an old failed check.
    gh_json(&hub, "user", &json!({"login": "me"}));
    gh_json(&hub, "pr-list", &json!([pr_row(1, "me")]));
    quiet_pr(&hub, 1);
    gh_json(
        &hub,
        "repos_o_r_issues_1_comments",
        &json!([comment(10, "alice", "old remark")]),
    );
    gh_json(
        &hub,
        &format!("repos_o_r_commits_{}_check-runs", head(1)),
        &json!({ "check_runs": [{ "id": 77, "name": "lint", "conclusion": "failure" }] }),
    );
    hub.start();
    assert_eq!(
        hub.tick("gh"),
        Vec::<String>::new(),
        "baseline: nothing old"
    );
    assert_eq!(hub.tick("gh"), Vec::<String>::new(), "nothing new");

    // A new PR appears.
    gh_json(&hub, "pr-list", &json!([pr_row(2, "me"), pr_row(1, "me")]));
    quiet_pr(&hub, 2);
    assert_eq!(hub.tick("gh"), ["github.pr"]);
    assert_eq!(hub.tick("gh"), Vec::<String>::new());

    // Own and bot comments are silent; a review by someone else is one event.
    gh_json(
        &hub,
        "repos_o_r_issues_1_comments",
        &json!([
            comment(10, "alice", "old remark"),
            comment(11, "me", "thanks"),
            comment(12, "ci-bot[bot]", "coverage 91%"),
        ]),
    );
    assert_eq!(hub.tick("gh"), Vec::<String>::new(), "own and bot comments");
    gh_json(
        &hub,
        "repos_o_r_pulls_1_reviews",
        &json!([{ "id": 20, "user": { "login": "bob" }, "state": "CHANGES_REQUESTED",
                  "body": "please rename", "html_url": "https://github.com/o/r/pull/1#r20" }]),
    );
    let events = hub.run_job("gh");
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["kind"], "pr.feedback");
    assert!(events[0]["text"].as_str().unwrap().contains("bob"));
    assert_eq!(
        hub.tick("gh"),
        Vec::<String>::new(),
        "a review is reported once"
    );

    // A new failed check run on the head.
    gh_json(
        &hub,
        &format!("repos_o_r_commits_{}_check-runs", head(1)),
        &json!({ "check_runs": [
            { "id": 77, "name": "lint", "conclusion": "failure" },
            { "id": 78, "name": "tests", "conclusion": "failure" }
        ] }),
    );
    assert_eq!(hub.tick("gh"), ["pr.check_failed"]);
    assert_eq!(hub.tick("gh"), Vec::<String>::new());
    assert!(hub.stop().success());
}

#[test]
fn github_skips_only_prs_still_closed_in_this_list() {
    let mut hub = hub_with_fake_omp(|hub| {
        let gh = hub.install_fake("gh");
        format!(
            "[jobs.gh]\nkind = \"github\"\nenabled = false\ngh = \"{}\"\n\
             notifications = false\nlogin = \"me\"\n\
             repos = [{{ repo = \"o/r\", authors = [\"me\"] }}]\n",
            gh.display()
        )
    });
    let mut listed = Vec::new();
    for number in 1..=6 {
        quiet_pr(&hub, number);
        gh_json(
            &hub,
            &format!("repos_o_r_pulls_{number}"),
            &json!({"state": "closed", "head": {"sha": head(number)}}),
        );
        let mut row = pr_row(number, "me");
        row["state"] = json!("CLOSED");
        listed.push(row);
    }
    gh_json(&hub, "pr-list", &json!(listed));
    hub.start();
    assert!(hub.tick("gh").is_empty(), "establish each closed cursor");
    // Overlapping lists can disagree; any CLOSED row suffices, in either order.
    let mut duplicates = listed.clone();
    duplicates.insert(0, pr_row(1, "me"));
    duplicates.push(pr_row(2, "me"));
    gh_json(&hub, "pr-list", &json!(duplicates));
    hub.fixture("gh", "calls.log", None);
    assert_eq!(hub.tick("gh"), Vec::<String>::new());
    let calls = std::fs::read_to_string(hub.root.join("bin/gh-data/calls.log")).unwrap();
    eprintln!(
        "gh invocations per unchanged six-closed-PR tick: {}",
        calls.lines().count()
    );
    assert_eq!(calls.lines().count(), 1, "only the list: {calls}");

    // A fresh OPEN list entry must still be fetched, even with a closed cursor.
    listed[0]["state"] = json!("OPEN");
    gh_json(&hub, "pr-list", &json!(listed));
    quiet_pr(&hub, 1);
    assert_eq!(hub.tick("gh"), ["pr.reopened"]);

    // An OPEN PR outside the bounded list still needs an individual read.
    listed.remove(0);
    gh_json(&hub, "pr-list", &json!(listed));
    gh_json(
        &hub,
        "repos_o_r_issues_1_comments",
        &json!([comment(99, "alice", "outside the list")]),
    );
    assert_eq!(hub.tick("gh"), ["pr.feedback"]);
    assert!(hub.stop().success());
}

/// What the change probe answers for one quiet open pull request with `reviews` reviews.
fn probed(reviews: u64) -> Value {
    json!({ "pullRequest": {
        "state": "OPEN", "merged": false, "headRefOid": "h", "updatedAt": "t",
        "totalCommentsCount": 0, "comments": { "totalCount": 0 },
        "reviews": { "totalCount": reviews, "pageInfo": { "hasNextPage": false }, "nodes": [] },
        "reviewThreads": { "totalCount": 0, "pageInfo": { "hasNextPage": false }, "nodes": [] },
        "commits": { "nodes": [{ "commit": { "oid": "h", "statusCheckRollup": null } }] }
    } })
}

/// A github job following two open pull requests of `o/r`, with fake `gh`.
fn two_open_prs() -> TestHub {
    let hub = hub_with_fake_omp(|hub| {
        let gh = hub.install_fake("gh");
        format!(
            "[jobs.gh]\nkind = \"github\"\nenabled = false\ngh = \"{}\"\n\
             notifications = false\nlogin = \"me\"\n\
             repos = [{{ repo = \"o/r\", authors = [\"me\"] }}]\n",
            gh.display()
        )
    });
    gh_json(&hub, "pr-list", &json!([pr_row(1, "me"), pr_row(2, "me")]));
    quiet_pr(&hub, 1);
    quiet_pr(&hub, 2);
    hub
}

/// One tick of the job `gh`: its event kinds and how many times it started `gh`.
fn counted_tick(hub: &TestHub) -> (Vec<String>, usize) {
    hub.fixture("gh", "calls.log", None);
    let kinds = hub.tick("gh");
    let calls = std::fs::read_to_string(hub.root.join("bin/gh-data/calls.log")).unwrap();
    (kinds, calls.lines().count())
}

/// What following open pull requests costs: while the change probe sees nothing new, a tick is
/// the list and the probe, whatever the number of pull requests. A pull request the probe sees
/// changed is read in full (six calls), and what is new there is reported as ever.
#[test]
fn an_unchanged_open_pr_costs_no_gh_call_of_its_own() {
    let mut hub = two_open_prs();
    // The probe asks about the followed pull requests in the order of their keys.
    let probe = |first, second| json!({ "data": { "p0": probed(first), "p1": probed(second) } });
    gh_json(&hub, "graphql", &probe(0, 0));
    hub.start();
    let none = Vec::<String>::new();
    // A first read takes a seventh call: the commits the head came with.
    assert_eq!(counted_tick(&hub), (none.clone(), 2 + 2 * 7), "baseline");
    assert_eq!(
        counted_tick(&hub),
        (none.clone(), 2),
        "the list and the probe"
    );

    // A review arrives on the first: the probe shows the change, and the full read of that
    // pull request alone finds the review.
    gh_json(&hub, "graphql", &probe(1, 0));
    gh_json(
        &hub,
        "repos_o_r_pulls_1_reviews",
        &json!([{ "id": 20, "user": { "login": "bob" }, "state": "CHANGES_REQUESTED",
                  "body": "please rename", "html_url": "https://github.com/o/r/pull/1#r20" }]),
    );
    assert_eq!(counted_tick(&hub), (vec!["pr.feedback".to_string()], 2 + 6));
    assert_eq!(counted_tick(&hub), (none, 2), "reported once, quiet again");
    assert!(hub.stop().success());
}

/// Without an answer from the change probe every open pull request is read in full, as before
/// there was a probe, and the probe is left alone for a while.
#[test]
fn a_failed_change_probe_leaves_every_open_pr_read_in_full() {
    let mut hub = two_open_prs();
    hub.start();
    let none = Vec::<String>::new();
    assert_eq!(
        counted_tick(&hub),
        (none.clone(), 2 + 2 * 7),
        "the probe is tried"
    );
    assert_eq!(
        counted_tick(&hub),
        (none.clone(), 1 + 2 * 6),
        "and then left alone"
    );
    gh_json(
        &hub,
        "repos_o_r_issues_2_comments",
        &json!([comment(31, "alice", "one more thing")]),
    );
    assert_eq!(
        counted_tick(&hub),
        (vec!["pr.feedback".to_string()], 1 + 2 * 6)
    );
    assert!(hub.stop().success());
}

fn usage(percent: u32, resets_at_ms: i64) -> String {
    json!({
        "generatedAt": now_ms(),
        "reports": [{ "provider": "acme", "fetchedAt": now_ms(),
            "limits": [{ "id": "five", "label": "5h", "resetsAt": resets_at_ms,
                         "amount": { "used": percent, "limit": 100, "unit": "percent" } }] }],
        "accountsWithoutUsage": [], "disabledCredentials": [], "capacity": {}
    })
    .to_string()
}

/// Check 8: a band rise warns once per level, and a fall below every level says so once.
#[test]
fn quota_warns_once_per_level_and_recovers_once() {
    let mut hub =
        hub_with_fake_omp(|_| "[jobs.q]\nkind = \"quota\"\nenabled = false\n".to_string());
    let later = now_ms() + 3_600_000;
    hub.fixture("omp", "usage.json", Some(&usage(50, later)));
    hub.start();
    assert_eq!(hub.tick("q"), Vec::<String>::new(), "baseline");
    hub.fixture("omp", "usage.json", Some(&usage(72, later)));
    assert_eq!(hub.tick("q"), ["quota.level"]);
    assert_eq!(
        hub.tick("q"),
        Vec::<String>::new(),
        "same band: warned once"
    );
    hub.fixture("omp", "usage.json", Some(&usage(86, later)));
    assert_eq!(hub.tick("q"), ["quota.level"], "the next level warns too");

    // The window resets: one recovery note, then nothing.
    hub.fixture("omp", "usage.json", Some(&usage(3, later)));
    assert_eq!(hub.tick("q"), ["quota.recovered"]);
    assert_eq!(hub.tick("q"), Vec::<String>::new(), "recovered once");
    assert!(hub.stop().success());
}

/// A limit on its way to run out before its reset warns once in its window; what the job's first
/// tick finds is recorded, not told.
#[test]
fn quota_warns_once_when_a_limit_runs_out_before_its_reset() {
    let mut hub = hub_with_fake_omp(|_| {
        "[jobs.q]\nkind = \"quota\"\nlevels = [99]\nenabled = false\n".to_string()
    });
    // (limit, per cent used, hours until its 5-hour window resets)
    let limits = |all: &[(&str, u32, i64)]| {
        let limits: Vec<serde_json::Value> = all
            .iter()
            .map(|(id, used, hours)| {
                json!({ "id": id, "label": "5h", "resetsAt": now_ms() + hours * 3_600_000,
                        "amount": { "used": used, "limit": 100, "unit": "percent" } })
            })
            .collect();
        json!({ "generatedAt": now_ms(), "accountsWithoutUsage": [], "disabledCredentials": [],
                "reports": [{ "provider": "acme", "fetchedAt": now_ms(), "limits": limits }],
                "capacity": {} })
        .to_string()
    };
    hub.fixture(
        "omp",
        "usage.json",
        Some(&limits(&[("fast", 70, 2), ("calm", 10, 4)])),
    );
    hub.start();
    assert_eq!(hub.tick("q"), Vec::<String>::new(), "baseline");
    // 70 % three hours into five: gone in about 1h17m, before the reset in two hours.
    hub.fixture(
        "omp",
        "usage.json",
        Some(&limits(&[("fast", 70, 2), ("calm", 70, 2)])),
    );
    let events = hub.run_job("q");
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["kind"], "quota.pace", "{events:?}");
    assert_eq!(events[0]["subject"], "acme#1/calm", "{events:?}");
    let text = events[0]["text"].as_str().unwrap();
    assert!(text.contains("70%") && text.contains("1h17m"), "{text}");
    assert_eq!(hub.tick("q"), Vec::<String>::new(), "once in a window");
    // At an alert level the level's alert speaks, alone.
    hub.fixture("omp", "usage.json", Some(&limits(&[("late", 99, 1)])));
    assert_eq!(hub.tick("q"), ["quota.level"]);
    assert!(hub.stop().success());
}

/// A login OMP dropped warns once while OMP lists it, and again when it is lost again after it
/// came back; a login of a provider the job does not watch never warns.
#[test]
fn quota_warns_once_for_each_login_omp_dropped() {
    let mut hub = hub_with_fake_omp(|_| {
        "[jobs.q]\nkind = \"quota\"\nproviders = [\"acme\"]\nenabled = false\n".to_string()
    });
    let dropped = |logins: &[(&str, u64)]| {
        let list: Vec<serde_json::Value> = logins
            .iter()
            .map(|(provider, id)| {
                json!({ "id": id, "provider": provider, "type": "oauth",
                        "cause": "oauth refresh failed", "disabledAtMs": now_ms() - 60_000 })
            })
            .collect();
        json!({ "generatedAt": now_ms(), "reports": [], "accountsWithoutUsage": [],
                "disabledCredentials": list, "capacity": {} })
        .to_string()
    };
    // What is listed when the job first ticks is recorded, not reported.
    hub.fixture("omp", "usage.json", Some(&dropped(&[("acme", 1)])));
    hub.start();
    assert_eq!(hub.tick("q"), Vec::<String>::new(), "baseline");
    let listed = |more: &[(&str, u64)]| dropped(&[&[("acme", 1)], more].concat());
    hub.fixture(
        "omp",
        "usage.json",
        Some(&listed(&[("acme", 7), ("other", 3)])),
    );
    let events = hub.run_job("q");
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["kind"], "quota.login_expired", "{events:?}");
    assert_eq!(events[0]["subject"], "login:acme:7", "{events:?}");
    // How long ago OMP dropped it is in the text as a value.
    assert!(
        events[0]["text"].as_str().unwrap().contains(" 1m "),
        "{events:?}"
    );
    assert_eq!(hub.tick("q"), Vec::<String>::new(), "still dropped: once");
    hub.fixture(
        "omp",
        "usage.json",
        Some(&listed(&[("acme", 7), ("acme", 9)])),
    );
    assert_eq!(hub.tick("q"), ["quota.login_expired"], "a second login");
    hub.fixture("omp", "usage.json", Some(&listed(&[("acme", 9)])));
    assert_eq!(hub.tick("q"), Vec::<String>::new(), "one is back");
    hub.fixture(
        "omp",
        "usage.json",
        Some(&listed(&[("acme", 7), ("acme", 9)])),
    );
    assert_eq!(hub.tick("q"), ["quota.login_expired"], "lost again");
    assert!(hub.stop().success());
}

/// 0.2.4 dropped quota jobs' `hold`: the key stays accepted, `config check` warns about it once,
/// and the hub starts without touching the file.
#[test]
fn the_retired_hold_key_is_accepted_with_one_warning() {
    let mut hub = hub_with_fake_omp(|_| {
        "# my quota job\n[jobs.q]\nkind = \"quota\"\nhold = 85 # gate\nenabled = false\n".into()
    });
    let path = hub.config_path();
    let old = std::fs::read_to_string(&path).unwrap();
    let check = hub.cli(&["config", "check"]);
    assert!(check.status.success(), "{check:?}");
    let stdout = String::from_utf8_lossy(&check.stdout);
    assert_eq!(
        stdout
            .matches("warning: jobs.q.hold no longer does anything")
            .count(),
        1,
        "{check:?}"
    );
    hub.start();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), old);
    assert!(hub.stop().success());
}

fn git(dir: &std::path::Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Check 9: backup refuses a GitHub token and a 60 MiB file, names files and rule but never the
/// secret, and alerts again only when the file set changes. (That it never force-pushes is the
/// backup module's unit test against a remote that moved on.)
#[test]
fn backup_refuses_secrets_and_big_files_and_alerts_on_change_only() {
    let mut hub = TestHub::new("");
    let work = hub.root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-q", "-b", "main"]);
    let omp = hub.install_fake("omp");
    hub.write_config(&format!(
        "[omp]\npath = \"{}\"\n\n[jobs.bk]\nkind = \"backup\"\nenabled = false\ndir = \"{}\"\nname = \"Backup\"\nemail = \"b@example.org\"\n",
        omp.display(),
        work.display()
    ));
    let token = format!("ghp_{}", "Zx9".repeat(12));
    std::fs::write(work.join("notes.md"), "plain\n").unwrap();
    std::fs::write(work.join("env.sh"), format!("export T={token}\n")).unwrap();
    hub.start();
    let events = hub.run_job("bk");
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["kind"], "backup.refused");
    let text = events[0].to_string();
    assert!(
        text.contains("env.sh") && text.contains("GitHub token"),
        "{text}"
    );
    assert!(!text.contains(&token), "the secret itself is never shown");
    assert_eq!(
        hub.tick("bk"),
        Vec::<String>::new(),
        "same files: no repeat"
    );

    let big = std::fs::File::create(work.join("big.bin")).unwrap();
    big.set_len(60 * 1024 * 1024).unwrap();
    let events = hub.run_job("bk");
    assert_eq!(events.len(), 1, "{events:?}");
    let text = events[0].to_string();
    assert!(
        text.contains("big.bin") && text.contains("50 MiB"),
        "{text}"
    );
    assert!(hub.stop().success());
}

fn git_out(dir: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap()
}

/// A hub with fake `omp` and `gh` (first on PATH) and Telegram as its messenger, as setup needs.
fn backup_sandbox() -> TestHub {
    let mut hub = TestHub::new("");
    let omp = hub.install_fake("omp");
    hub.install_fake("gh");
    hub.write_config(&format!(
        "[omp]\npath = \"{}\"\n[telegram]\nowner = 7\n",
        omp.display()
    ));
    let mut path = std::ffi::OsString::from(hub.root.join("bin"));
    path.push(":");
    path.push(support::path_without_omp());
    hub.env.push(("PATH".into(), path.into()));
    hub
}

/// Decision 16: `setup` reads the gh login, refuses a public repository, offers an absent one and
/// creates it private once the owner says yes, makes the state folder a git tree with its ignore
/// list and remote, and adds the job. Restore: snapshot, change, restore from a local bare
/// repository; the store opens (with its migrations) and the config is the one backed up.
#[test]
fn home_backup_setup_and_restore() {
    let mut hub = backup_sandbox();
    gh_json(
        &hub,
        "user",
        &json!({ "login": "owner", "name": "Owner", "id": 7 }),
    );
    let calls =
        || std::fs::read_to_string(hub.root.join("bin/gh-data/calls.log")).unwrap_or_default();
    let state = hub.state();

    gh_json(
        &hub,
        "repos_owner_cataly-home",
        &json!({ "private": false }),
    );
    let out = hub.cli(&["setup", "--backup", "on", "--json"]);
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("public"),
        "{out:?}"
    );
    hub.fixture("gh", "repos_owner_cataly-home.json", None);

    let preview = hub.json(&["setup", "--json"]);
    assert_eq!(preview["backup"]["state"], "absent", "{preview}");
    assert_eq!(preview["backup"]["repository"], "owner/cataly-home");
    let digest = preview["before"].as_str().unwrap().to_string();
    let out = hub.cli(&["setup"]);
    assert!(out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("cataly setup --yes"),
        "without a yes nothing changes: {out:?}"
    );
    assert!(!calls().contains("repo create"));
    assert!(!state.join(".git").exists());

    let out = hub.cli(&["setup", "--yes", "--expect", &digest]);
    assert!(out.status.success(), "{out:?}");
    assert!(calls().contains("repo create owner/cataly-home --private"));
    let ignore = std::fs::read_to_string(state.join(".gitignore")).unwrap();
    for line in [
        "*token*",
        "*.db",
        "!/store/cataly.db",
        "*-wal",
        "*-shm",
        "*-journal",
    ] {
        assert!(ignore.lines().any(|l| l == line), "{line} in {ignore}");
    }
    let remote = git_out(&state, &["remote", "get-url", "origin"]);
    assert_eq!(
        String::from_utf8_lossy(&remote.stdout).trim(),
        "https://github.com/owner/cataly-home.git"
    );
    let config = std::fs::read_to_string(hub.config_path()).unwrap();
    assert!(
        config.contains("[jobs.home]") && config.contains("include_cataly = true"),
        "{config}"
    );
    let again = hub.json(&["setup", "--json"]);
    let backup = again["summary"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["item"] == "backup")
        .unwrap()
        .clone();
    assert_eq!(backup["value"], "on (job home)", "{again}");
    assert_eq!(again["action"], "keep", "applying twice changes nothing");
    let (bare, config, events) = snapshot_follows_visibility(&mut hub, &state, &config);
    restore_and_open(&mut hub, &bare, &config, events);
}

/// The scheduled snapshot checks the repository's visibility before every push: refused while it is
/// public, pushed once it is private again. Returns the bare repository, the config and the event
/// count of the snapshot.
fn snapshot_follows_visibility(
    hub: &mut TestHub,
    state: &std::path::Path,
    config: &str,
) -> (std::path::PathBuf, String, usize) {
    // Snapshot: the remote stays the GitHub URL, which git redirects to a local bare repository, so
    // every push goes through the visibility check (decision 16).
    let bare = hub.root.join("bare.git");
    // The backup pushes `main`; the bare repository's HEAD must name it whatever git's default is.
    git(
        &hub.root,
        &["init", "-q", "--bare", "-b", "main", bare.to_str().unwrap()],
    );
    git(
        state,
        &[
            "config",
            &format!("url.{}.insteadOf", bare.display()),
            "https://github.com/owner/cataly-home.git",
        ],
    );
    // Safety finding 8: the repository was made public after setup; the tick refuses the push.
    gh_json(hub, "repos_owner_cataly-home", &json!({ "private": false }));
    hub.start();
    let refused = hub.until(Duration::from_secs(30), || {
        hub.events()
            .into_iter()
            .find(|e| e["kind"] == "backup.push_failed")
    });
    assert!(refused.to_string().contains("is public"), "{refused}");
    assert!(
        !git_out(&bare, &["rev-parse", "--verify", "-q", "main"])
            .status
            .success(),
        "nothing reaches a public repository"
    );
    let log = std::fs::read_to_string(hub.root.join("bin/gh-data/calls.log")).unwrap();
    assert!(log.contains("api repos/owner/cataly-home"), "{log}");
    assert!(hub.stop().success());

    // Private again: a changed interval registers the job afresh, and its first tick pushes.
    gh_json(hub, "repos_owner_cataly-home", &json!({ "private": true }));
    let config = config.replace("[jobs.home]\n", "[jobs.home]\nevery = \"20m\"\n");
    assert!(config.contains("every = \"20m\""), "{config}");
    hub.write_config(&config);
    hub.start();
    hub.until(Duration::from_secs(30), || {
        git_out(&bare, &["rev-parse", "--verify", "-q", "main"])
            .status
            .success()
            .then_some(())
    });
    let tree = git_out(&bare, &["ls-tree", "-r", "--name-only", "main"]);
    let tree = String::from_utf8_lossy(&tree.stdout).to_string();
    assert!(tree.lines().any(|l| l == "store/cataly.db"), "{tree}");
    assert!(tree.lines().any(|l| l == "config/cataly.toml"), "{tree}");
    assert!(
        !tree
            .lines()
            .any(|l| l == "cataly.db" || l.ends_with("-wal")),
        "{tree}"
    );
    let events = hub.events().len();
    assert!(events > 0);
    assert!(hub.stop().success());
    (bare, config, events)
}

/// Change (the config is edited, the live store is lost), then restore from the bare repository:
/// the config is the one backed up and the store opens with the events of the snapshot.
fn restore_and_open(hub: &mut TestHub, bare: &std::path::Path, config: &str, events: usize) {
    let state = hub.state();
    hub.write_config("# changed\n");
    for f in ["cataly.db", "cataly.db-wal", "cataly.db-shm"] {
        let _ = std::fs::remove_file(state.join(f));
    }
    let copy = hub.root.join("restore");
    git(
        &hub.root,
        &[
            "clone",
            "-q",
            bare.to_str().unwrap(),
            copy.to_str().unwrap(),
        ],
    );
    std::fs::copy(copy.join("store/cataly.db"), state.join("cataly.db")).unwrap();
    std::fs::set_permissions(
        state.join("cataly.db"),
        std::os::unix::fs::PermissionsExt::from_mode(0o600),
    )
    .unwrap();
    let restored = std::fs::read_to_string(copy.join("config/cataly.toml")).unwrap();
    assert_eq!(restored, config);
    hub.write_config(&restored);
    hub.start();
    let after = hub.events();
    assert!(
        !after.is_empty() && after.len() <= events + 4,
        "{} vs {events}",
        after.len()
    );
    assert!(hub.stop().success());
}

/// Check 10 (health part): a problem counts after two bad ticks, is reported once, and its
/// clearing is reported once; `cataly health` shows it meanwhile.
#[test]
fn health_reports_after_two_bad_ticks_and_clears_once() {
    let note = std::cell::RefCell::new(None);
    let mut hub = hub_with_fake_omp(|hub| {
        let path = hub.root.join("note.md");
        *note.borrow_mut() = Some(path.clone());
        format!(
            "[health]\nignore = [\"omp\"]\n\n[jobs.h]\nkind = \"health\"\nenabled = false\nfiles = [{{ path = \"{}\", max_age = \"1h\" }}]\n",
            path.display()
        )
    });
    let note = note.into_inner().unwrap();
    hub.start();
    assert_eq!(
        hub.tick("h"),
        Vec::<String>::new(),
        "one bad tick is not enough"
    );
    let events = hub.run_job("h");
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["kind"], "health.problem");
    assert!(events[0]["text"].as_str().unwrap().contains("note.md"));
    assert_eq!(hub.tick("h"), Vec::<String>::new(), "reported once");
    let report = hub.cli(&["health", "--json"]);
    assert_eq!(report.status.code(), Some(1), "warnings remain");
    let report: Value = serde_json::from_slice(&report.stdout).unwrap();
    let check = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"].as_str().unwrap().starts_with("file."))
        .cloned()
        .unwrap();
    assert_eq!(check["level"], "warn");

    std::fs::write(&note, "fresh").unwrap();
    assert_eq!(hub.tick("h"), ["health.cleared"]);
    assert_eq!(hub.tick("h"), Vec::<String>::new(), "cleared once");
    assert!(hub.cli(&["health"]).status.success());
    assert!(hub.stop().success());
}

/// Check 12 (fake part): an OMP older than the minimum is named with the minimum in status and
/// health, and no session start is possible.
#[test]
fn old_omp_is_refused_and_health_names_both_versions() {
    let mut hub = hub_with_fake_omp(|_| String::new());
    hub.fixture("omp", "version", Some("19.0.0"));
    hub.start();
    let status = hub.until(Duration::from_secs(10), || {
        let s = hub.json(&["status", "--json"]);
        s["omp"].is_object().then_some(s)
    });
    assert_eq!(status["omp"]["version"], "19.0.0");
    assert_eq!(status["omp"]["meets_minimum"], false);
    let refused = status["sessions_refused"].as_str().unwrap();
    assert!(
        refused.contains("19.0.0") && refused.contains("19.1.1"),
        "{refused}"
    );
    let health = hub.cli(&["health"]);
    assert_eq!(health.status.code(), Some(1));
    let text = String::from_utf8_lossy(&health.stdout);
    let line = text.lines().find(|l| l.contains("omp")).unwrap();
    assert!(
        line.starts_with("WARN") && line.contains("19.0.0") && line.contains("19.1.1"),
        "{text}"
    );
    assert!(hub.stop().success());
}

//! The in-house argument parser (COORD-53): a verb path, then flags. A value flag always takes the next
//! word verbatim, even when it starts with dashes; a value flag at the end, an unknown flag, a missing
//! or extra argument and an empty argument are refused with one line. `--help` prints usage and runs
//! nothing.

use std::fmt::Write as _;

/// One command the CLI knows.
#[derive(Debug)]
pub(crate) struct Spec {
    pub(crate) path: &'static [&'static str],
    pub(crate) args: &'static [&'static str],
    pub(crate) flags: &'static [&'static str],
    pub(crate) values: &'static [&'static str],
    pub(crate) summary: &'static str,
}

pub(crate) const COMMANDS: [Spec; 43] = [
    Spec {
        path: &["work", "interrupt"],
        args: &["key"],
        flags: &["--json"],
        values: &["--revision"],
        summary: "interrupt a work session's turn when it cannot be reached from chat",
    },
    Spec {
        path: &["work", "answer"],
        args: &["key", "dialog", "answer"],
        flags: &["--json"],
        values: &[],
        summary: "answer a work session's dialog with JSON when its question card is unavailable",
    },
    Spec {
        path: &["work", "subagents"],
        args: &["key"],
        flags: &["--json"],
        values: &[],
        summary: "list active OMP subagents in one live headless work session",
    },
    Spec {
        path: &["hub"],
        args: &[],
        flags: &[],
        values: &[],
        summary: "run the hub in the foreground",
    },
    Spec {
        path: &["status"],
        args: &["area?", "key?"],
        flags: &["--json", "--install", "--all"],
        values: &["--prefix", "--dialog"],
        summary: "show the hub, chat, work [key] [--all], discord, telegram, slack, voice, \
                  workers, jobs or stats; work <key> --dialog <id> reads one full dialog as JSON; \
                  --install checks the installation instead",
    },
    Spec {
        path: &["events"],
        args: &[],
        flags: &["--json", "--follow"],
        values: &["--since", "--after", "--limit", "--body"],
        summary: "show events; --since 10m|<instant>, --after <id>, --follow to keep reading, \
                  or --body <id> to write one stored body",
    },
    Spec {
        path: &["job", "run"],
        args: &["name"],
        flags: &["--json"],
        values: &[],
        summary: "run one dry tick of a job now and show its events",
    },
    Spec {
        path: &["config", "check"],
        args: &[],
        flags: &["--json"],
        values: &["--file"],
        summary: "validate the config file (or --file <path>) without applying it",
    },
    Spec {
        path: &["config", "reload"],
        args: &[],
        flags: &["--json"],
        values: &[],
        summary: "apply the config file; an invalid file is refused and the running config kept",
    },
    Spec {
        path: &["version"],
        args: &[],
        flags: &["--json"],
        values: &[],
        summary: "version, commit, target, minimum OMP and bridge protocol; needs no config",
    },
    Spec {
        path: &["extension"],
        args: &[],
        flags: &[],
        values: &[],
        summary: "print the bridge file this binary installs (the release's extension asset)",
    },
    Spec {
        path: &["install"],
        args: &[],
        flags: &[],
        values: &["--from", "--prefix", "--preflight"],
        summary: "install from a folder of release assets (--from); install.sh runs this; --preflight <binary> only checks that binary can read the store (install.sh runs it through the installed version first)",
    },
    Spec {
        path: &["update"],
        args: &[],
        flags: &["--no-restart"],
        values: &["--from", "--tag", "--prefix"],
        summary: "install the latest stable release (or --tag, or --from <folder>) and restart a running hub on it; --no-restart leaves the hub on the old version until it restarts",
    },
    Spec {
        path: &["rollback"],
        args: &[],
        flags: &["--no-restart"],
        values: &["--expect", "--prefix"],
        summary: "switch back to the previous version (--expect <version> to assert which) and restart a running hub on it; --no-restart leaves the hub as it is",
    },
    Spec {
        path: &["check"],
        args: &[],
        flags: &["--json"],
        values: &["--tag"],
        summary: "compare the latest stable release (or --tag) with the installed version; changes nothing",
    },
    Spec {
        path: &["uninstall"],
        args: &[],
        flags: &[],
        values: &["--prefix"],
        summary: "remove the program folder and both links; config and state are kept",
    },
    Spec {
        path: &["service", "enable"],
        args: &[],
        flags: &[],
        values: &[],
        summary: "write and start a user service that runs the hub (systemd user unit or launchd agent)",
    },
    Spec {
        path: &["service", "disable"],
        args: &[],
        flags: &[],
        values: &[],
        summary: "stop and remove the user service Cataly created",
    },
    Spec {
        path: &["service", "refresh"],
        args: &[],
        flags: &[],
        values: &[],
        summary: "rewrite the user service Cataly created from this version (update and rollback run it)",
    },
    Spec {
        path: &["setup"],
        args: &[],
        flags: &["--json", "--yes", "--profile"],
        values: &[
            "--owner",
            "--guild",
            "--wait",
            "--model",
            "--cwd",
            "--approvals",
            "--backup",
            "--backup-repo",
            "--service",
            "--expect",
            "--omp",
            "--log-level",
            "--discord-token-file",
            "--telegram-token-file",
            "--telegram-owner",
            "--telegram-group",
            "--telegram-topic",
            "--slack-token-file",
            "--slack-owner",
            "--voice",
            "--voice-provider",
            "--voice-channel",
            "--voice-daily-minutes",
            "--voice-cap-usd",
            "--voice-key-file",
        ],
        summary: "the whole setup in one run: asks for the Discord bot token, then fills in defaults \
                  (owner, #cataly, #cataly-ops and the #cataly-work forum, Cataly's model, remote approvals, bot avatar and banner, \
                  home backup, health and pressure jobs, user service), shows a short summary and asks \
                  once; again later it changes only what a flag names. --yes answers in scripts; \
                  --owner <id|app>, --guild <id>, --model <provider/id>, --approvals/--backup/--service \
                  on|off, --backup-repo owner/name, --profile re-applies the bot's avatar and banner; \
                  --voice on|off turns Discord voice calls on (paid, on your OpenAI or Gemini key) or \
                  off, with --voice-provider openai|gemini, --voice-channel <id|name>, \
                  --voice-daily-minutes <n>, --voice-cap-usd <usd> and --voice-key-file <path>",
    },
    Spec {
        path: &["health"],
        args: &[],
        flags: &["--json"],
        values: &[],
        summary: "check the hub, OMP, jobs and files; exit 1 while a warning is not ignored",
    },
    Spec {
        path: &["pr", "list"],
        args: &[],
        flags: &["--json"],
        values: &[],
        summary: "list the pull requests followed",
    },
    Spec {
        path: &["chat", "start"],
        args: &[],
        flags: &["--json", "--fresh"],
        values: &[],
        summary: "start Cataly's chat session (resumes its last session; --fresh starts a new one)",
    },
    Spec {
        path: &["chat", "stop"],
        args: &[],
        flags: &["--json", "--force"],
        values: &[],
        summary: "stop Cataly's chat session (--force interrupts a running turn first)",
    },
    Spec {
        path: &["chat", "status"],
        args: &[],
        flags: &["--json"],
        values: &[],
        summary: "show Cataly's chat session and its inbox",
    },
    Spec {
        path: &["chat", "send"],
        args: &["text"],
        flags: &["--json", "--quiet"],
        values: &["--request-id"],
        summary: "give Cataly a message; exit 5 when it is in doubt (never send it again)",
    },
    Spec {
        path: &["chat", "inbox"],
        args: &[],
        flags: &["--json"],
        values: &[],
        summary: "list Cataly's waiting, sent and in-doubt messages and notes for the next wake",
    },
    Spec {
        path: &["chat", "interrupt"],
        args: &[],
        flags: &["--json"],
        values: &[],
        summary: "interrupt Cataly's running turn",
    },
    Spec {
        path: &["chat", "model"],
        args: &["model"],
        flags: &["--json"],
        values: &[],
        summary: "change Cataly's model while idle (provider/id), with readback",
    },
    Spec {
        path: &["chat", "accept-model"],
        args: &[],
        flags: &["--json"],
        values: &[],
        summary: "accept the model OMP reports after a model mismatch hold",
    },
    Spec {
        path: &["chat", "answer"],
        args: &["dialog", "answer"],
        flags: &["--json"],
        values: &[],
        summary: "answer a Cataly dialog with JSON such as '{\"value\":\"Deny\"}'",
    },
    Spec {
        path: &["chat", "events"],
        args: &[],
        flags: &["--json"],
        values: &["--after"],
        summary: "show Cataly's recent chat events after a sequence number",
    },
    Spec {
        path: &["discord", "reset"],
        args: &[],
        flags: &["--json"],
        values: &[],
        summary: "forget Discord intake state (needed after changing the bot or the owner)",
    },
    Spec {
        path: &["telegram", "reset"],
        args: &[],
        flags: &["--json"],
        values: &[],
        summary: "forget Telegram intake state (needed after changing the bot or the owner)",
    },
    Spec {
        path: &["slack", "reset"],
        args: &[],
        flags: &["--json"],
        values: &[],
        summary: "forget Slack intake state (needed after changing the account or the owner)",
    },
    Spec {
        path: &["slack", "upload"],
        args: &["workspace/channel", "file"],
        flags: &["--json"],
        values: &["--thread"],
        summary: "upload a file into a Slack conversation, named <workspace>/<conversation> (optionally a thread)",
    },
    Spec {
        path: &["voice", "reply"],
        args: &["request", "reply"],
        flags: &["--json"],
        values: &["--subject"],
        summary: "queue Cataly's reply to a voice request; it is read aloud at the next pause",
    },
    Spec {
        path: &["worker", "add"],
        args: &["user@host[:port]"],
        flags: &["--json", "--tailscale"],
        values: &["--name", "--host-key", "--repo", "--work"],
        summary: "enrol another machine to run work sessions over SSH: first run makes its key and prints the \
                  `worker init` line to run there; again with --host-key SHA256:… pins it, connects, \
                  checks and writes [workers.<name>]. --tailscale resolves the host with `tailscale \
                  ip`; --repo origin[,origin…]; --work 1-8",
    },
    Spec {
        path: &["worker", "init"],
        args: &[],
        flags: &["--json", "--remove"],
        values: &["--hub-key", "--from", "--host-key-file"],
        summary: "on the worker: allow the hub's key only for worker mode (--hub-key '<line>', \
                  --from <hub addresses>), check omp, git and the bridge link, and print the host-key \
                  fingerprint for `worker add`; --remove takes the line out",
    },
    Spec {
        path: &["worker", "doctor"],
        args: &["name?"],
        flags: &["--json"],
        values: &[],
        summary: "connect to a worker (or every worker) and check its pin, forced command, protocols, \
                  omp, bridge link, git access per repository and disk",
    },
    Spec {
        path: &["worker", "remove"],
        args: &["name"],
        flags: &["--json"],
        values: &[],
        summary: "remove a worker with no live work session: its line on the worker when it answers, then its \
                  key, pin and config section",
    },
    Spec {
        path: &["worker", "update"],
        args: &["name?"],
        flags: &["--json"],
        values: &[],
        summary: "have a worker (or every worker) run its own `cataly update` to this hub's release, \
                  applied once it has no live work session; an incompatible or package-installed worker is \
                  named for a manual update",
    },
    Spec {
        path: &["worker", "serve"],
        args: &[],
        flags: &[],
        values: &["--hub"],
        summary: "worker mode, started by the worker's sshd for the hub's key; never run by hand",
    },
];

/// A parsed command line.
#[derive(Debug)]
pub(crate) struct Parsed {
    pub(crate) spec: &'static Spec,
    pub(crate) args: Vec<String>,
    flags: Vec<&'static str>,
    values: Vec<(&'static str, String)>,
}

impl Parsed {
    pub(crate) fn flag(&self, name: &str) -> bool {
        self.flags.contains(&name)
    }

    pub(crate) fn value(&self, name: &str) -> Option<&str> {
        self.values
            .iter()
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.as_str())
    }

    pub(crate) fn is(&self, path: &[&str]) -> bool {
        self.spec.path == path
    }
}

/// What the command line asks for.
#[derive(Debug)]
pub(crate) enum Invocation {
    Run(Parsed),
    /// Usage to print, for one command or for all (`None`); nothing runs.
    Help(Option<&'static Spec>),
}

fn command(first: &str, words: &[String]) -> Result<&'static Spec, String> {
    let tail = words.iter().skip(1);
    COMMANDS
        .iter()
        .filter(|c| {
            c.path.len() <= words.len()
                && c.path.first() == Some(&first)
                && c.path.iter().skip(1).zip(tail.clone()).all(|(p, w)| p == w)
        })
        .max_by_key(|c| c.path.len())
        .ok_or_else(|| {
            let typed: Vec<&str> = words.iter().take(2).map(String::as_str).collect();
            format!("unknown command '{}'; see cataly --help", typed.join(" "))
        })
}

/// Parses the words after the program name; the error is the one-line refusal.
pub(crate) fn parse(words: &[String]) -> Result<Invocation, String> {
    let first = match words.first().map(String::as_str) {
        None | Some("help" | "--help" | "-h") => return Ok(Invocation::Help(None)),
        Some(first) => first,
    };
    let spec = command(first, words)?;
    let mut parsed = Parsed {
        spec,
        args: Vec::new(),
        flags: Vec::new(),
        values: Vec::new(),
    };
    let mut rest = words.iter().skip(spec.path.len());
    while let Some(word) = rest.next() {
        let word = word.as_str();
        if word == "--help" || word == "-h" {
            return Ok(Invocation::Help(Some(spec)));
        }
        if let Some(name) = spec.values.iter().find(|v| **v == word) {
            let value = rest.next().ok_or_else(|| format!("{word} needs a value"))?;
            if value.trim().is_empty() {
                return Err(format!("{word} needs a non-empty value"));
            }
            if parsed.value(name).is_some() {
                return Err(format!("{word} given twice"));
            }
            parsed.values.push((name, value.clone()));
        } else if let Some(name) = spec.flags.iter().find(|f| **f == word) {
            parsed.flags.push(name);
        } else if word.starts_with('-') && word.len() > 1 {
            return Err(format!("unknown flag {word} for '{}'", spec.path.join(" ")));
        } else if parsed.args.len() < spec.args.len() {
            if word.trim().is_empty() {
                return Err(format!(
                    "empty {} refused",
                    spec.args.get(parsed.args.len()).unwrap_or(&"argument")
                ));
            }
            parsed.args.push(word.to_string());
        } else {
            return Err(format!(
                "unexpected argument '{word}' for '{}'",
                spec.path.join(" ")
            ));
        }
    }
    if let Some(missing) = spec
        .args
        .get(parsed.args.len())
        .filter(|a| !a.ends_with('?'))
    {
        return Err(format!("'{}' needs <{missing}>", spec.path.join(" ")));
    }
    Ok(Invocation::Run(parsed))
}

fn synopsis(spec: &Spec) -> String {
    let mut s = format!("cataly {}", spec.path.join(" "));
    for a in spec.args {
        match a.strip_suffix('?') {
            Some(optional) => {
                let _ = write!(s, " [<{optional}>]");
            }
            None => {
                let _ = write!(s, " <{a}>");
            }
        }
    }
    for v in spec.values {
        let _ = write!(s, " [{v} <value>]");
    }
    for f in spec.flags {
        let _ = write!(s, " [{f}]");
    }
    s
}

/// Usage for one command, or for all.
pub(crate) fn usage(spec: Option<&Spec>) -> String {
    if let Some(spec) = spec {
        return usage_saying(spec, spec.summary);
    }
    let mut text = String::from("usage: cataly <command> [flags]\n\ncommands:\n");
    for c in &COMMANDS {
        let _ = writeln!(text, "  {:<16} {}", c.path.join(" "), c.summary);
    }
    text.push_str(
        "\nflags that take a value use the next word as it is, even when it starts with '-'.\n",
    );
    text
}

/// Usage for one command, with `summary` in place of the command table's English one.
pub(crate) fn usage_saying(spec: &Spec, summary: &str) -> String {
    format!("{}\n  {summary}\n", synopsis(spec))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(s: &[&str]) -> Vec<String> {
        s.iter().map(|w| (*w).to_string()).collect()
    }

    fn run(s: &[&str]) -> Parsed {
        match parse(&words(s)).unwrap() {
            Invocation::Run(p) => p,
            Invocation::Help(h) => panic!("unexpected help: {h:?}"),
        }
    }

    #[test]
    fn verbs_flags_and_values() {
        let p = run(&["events", "--since", "10m", "--follow", "--json"]);
        assert!(p.is(&["events"]) && p.flag("--follow") && p.flag("--json"));
        assert_eq!(p.value("--since"), Some("10m"));
        let p = run(&["status", "work", "nightly", "--all"]);
        assert!(p.is(&["status"]) && p.flag("--all"));
        assert_eq!(p.args, ["work", "nightly"]);
    }

    #[test]
    fn value_flags_take_the_next_word_verbatim() {
        let p = run(&["config", "check", "--file", "--help"]);
        assert_eq!(p.value("--file"), Some("--help"));
        let p = run(&["events", "--after", "-5"]);
        assert_eq!(p.value("--after"), Some("-5"));
        let p = run(&["setup", "--model", "--cwd"]);
        assert_eq!(p.value("--model"), Some("--cwd"));
    }

    #[test]
    fn refusals_are_single_lines() {
        for (input, needle) in [
            (&["events", "--since"][..], "--since needs a value"),
            (&["job", "run"][..], "needs <name>"),
            (&["job", "run", ""][..], "empty name refused"),
            (&["job", "run", "a", "b"][..], "unexpected argument 'b'"),
            (&["status", "--verbose"][..], "unknown flag --verbose"),
            (&["launch"][..], "unknown command 'launch'"),
            (&["events", "--limit", " "][..], "non-empty value"),
            (
                &["events", "--limit", "1", "--limit", "2"][..],
                "given twice",
            ),
        ] {
            let err = parse(&words(input)).unwrap_err();
            assert!(err.contains(needle), "{input:?}: {err}");
            assert!(!err.contains('\n'));
        }
    }

    #[test]
    fn help_runs_nothing() {
        assert!(matches!(parse(&[]).unwrap(), Invocation::Help(_)));
        assert!(matches!(
            parse(&words(&["--help"])).unwrap(),
            Invocation::Help(_)
        ));
        match parse(&words(&["job", "run", "--help"])).unwrap() {
            Invocation::Help(h) => assert!(usage(h).starts_with("cataly job run <name>")),
            Invocation::Run(_) => panic!("help expected"),
        }
        assert!(usage(None).contains("config check"));
    }
}

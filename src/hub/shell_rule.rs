//! Shell rule 0 (DESIGN 9.2) and the one shell tokeniser, for every session's shell (the lead's,
//! each lane's and their subagents'). Rule 0 cannot be granted: no `omp usage reset` and no
//! `omp config set` of a reset setting, because those spend a saved usage reset and no session
//! spends on its own. The session's bridge tool is a direct call; mistaken shell invocations get
//! a pointer to that call. When the tool name is also the `cataly` CLI, only tool operations match.
//! The control socket's roles still refuse a session's owner verbs (DESIGN 8). Rule 0 guards
//! against mistakes, not against deliberate escape.

use std::collections::HashMap;

/// Commands that run another command named among their arguments: after one of them every later
/// word of the segment is judged as a possible command.
const RUNNERS: [&str; 19] = [
    "env", "sudo", "doas", "xargs", "eval", "ssh", "sh", "bash", "zsh", "dash", "ksh", "timeout",
    "nohup", "nice", "exec", "command", "time", "stdbuf", "setsid",
];
/// Runners that take a command line as one word (`sh -c '…'`, `eval '…'`, `ssh host '…'`): their
/// words with spaces are judged as command lines. Other commands' words with spaces are text.
const CODE: [&str; 7] = ["eval", "ssh", "sh", "bash", "zsh", "dash", "ksh"];
/// Shell keywords after which the next word stands in command position.
const KEYWORDS: [&str; 9] = [
    "if", "then", "else", "elif", "while", "until", "do", "!", "{",
];
/// Nesting depth for quoted commands and command substitutions.
const NESTING: usize = 4;

/// One shell line as simple-command segments of words, the way the shell splits it: `;`, `&`, `|`,
/// `(`, `)`, backquotes, `$(` and line breaks end a segment; quotes are removed and backslash
/// escapes applied; `${…}` stays in its word. A quoted word keeps its spaces.
fn segments(command: &str) -> Vec<Vec<String>> {
    words(command)
        .into_iter()
        .map(|segment| segment.into_iter().map(|w| w.text).collect())
        .collect()
}

/// A word of a segment, and where the shell substitutes a command inside it: a backquote or `$(`
/// in double quotes, or one inside an unquoted `${…}`. One in single quotes or after a backslash is
/// text. Each is read again from where it starts, so a quote character before it in the same word
/// (`"don't $(…)"`) cannot hide it.
struct Word {
    text: String,
    subs: Vec<usize>,
}

/// [`segments`] with each word's [`Word::subs`]. `&` right after an unquoted `<` or `>` belongs to
/// the redirection (`2>&1`, `>&2`), not a segment break. Where the shell's quoting cannot be
/// followed here (a here-document, `$'…'`, a quote left open), every word holding a backquote or
/// `$(` is read again whole, as written.
fn words(command: &str) -> Vec<Vec<Word>> {
    let mut out = Vec::new();
    let mut words: Vec<Word> = Vec::new();
    let mut word = String::new();
    let mut subs: Vec<usize> = Vec::new();
    let mut started = false;
    let mut redirect = false;
    let mut unsure = false;
    let mut quote: Option<char> = None;
    let mut chars = command.chars().peekable();
    let end_word =
        |words: &mut Vec<Word>, word: &mut String, subs: &mut Vec<usize>, started: &mut bool| {
            if *started {
                words.push(Word {
                    text: std::mem::take(word),
                    subs: std::mem::take(subs),
                });
                *started = false;
            }
        };
    while let Some(c) = chars.next() {
        let after_redirect = std::mem::take(&mut redirect);
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"'), '\\')
                if chars
                    .peek()
                    .is_some_and(|n| matches!(n, '"' | '\\' | '$' | '`')) =>
            {
                word.extend(chars.next());
            }
            (Some('"'), '`') => {
                subs.push(word.len());
                word.push(c);
            }
            (Some('"'), '$') if chars.peek() == Some(&'(') => {
                subs.push(word.len());
                word.push(c);
            }
            (Some(_), c) => word.push(c),
            (None, '\'' | '"') => (quote, started) = (Some(c), true),
            (None, '\\') => {
                if let Some(next) = chars.next().filter(|n| *n != '\n') {
                    word.push(next);
                    started = true;
                }
            }
            (None, '$') if chars.peek() == Some(&'{') => {
                let at = word.len();
                word.push('$');
                for inner in chars.by_ref() {
                    word.push(inner);
                    if inner == '}' {
                        break;
                    }
                }
                let braced = word.get(at..).unwrap_or_default();
                if let Some(sub) = braced.find("$(").into_iter().chain(braced.find('`')).min() {
                    subs.push(at + sub);
                }
                started = true;
            }
            (None, '&') if after_redirect => {
                word.push(c);
                started = true;
            }
            (None, c)
                if matches!(c, ';' | '&' | '|' | '(' | ')' | '`' | '\n')
                    || (c == '$' && chars.peek() == Some(&'(')) =>
            {
                end_word(&mut words, &mut word, &mut subs, &mut started);
                if !words.is_empty() {
                    out.push(std::mem::take(&mut words));
                }
            }
            (None, c) if c.is_whitespace() => {
                end_word(&mut words, &mut word, &mut subs, &mut started);
            }
            (None, c) => {
                // A here-document's body, or `$'…'` quoting, is not tokenised as the shell reads it.
                unsure |= matches!((c, chars.peek()), ('<', Some('<')) | ('$', Some('\'')));
                redirect = matches!(c, '<' | '>');
                word.push(c);
                started = true;
            }
        }
    }
    end_word(&mut words, &mut word, &mut subs, &mut started);
    if !words.is_empty() {
        out.push(words);
    }
    if unsure || quote.is_some() {
        read_as_written(&mut out);
    }
    out
}

/// Every word with a backquote or `$(` is read again whole and from each substitution: its quotes
/// may be literal (a here-document's body).
fn read_as_written(out: &mut [Vec<Word>]) {
    for w in out.iter_mut().flatten() {
        let starts = w.text.match_indices("$(").chain(w.text.match_indices('`'));
        let starts: Vec<usize> = starts.map(|(at, _)| at).collect();
        if !starts.is_empty() {
            w.subs = std::iter::once(0).chain(starts).collect();
        }
    }
}

/// `NAME=value` as (name, value), when `word` is an assignment.
fn assignment(word: &str) -> Option<(&str, &str)> {
    let (name, value) = word.split_once('=')?;
    let mut chars = name.chars();
    let first = chars.next()?;
    ((first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_'))
    .then_some((name, value))
}

/// `word` with `$NAME` and `${NAME}` replaced from the assignments seen so far; `None` when it still
/// expands something the hub cannot know (another variable, a substitution).
fn resolve(word: &str, vars: &HashMap<String, String>) -> Option<String> {
    let mut out = String::new();
    let mut rest = word;
    while let Some(at) = rest.find('$') {
        out.push_str(rest.get(..at)?);
        let after = rest.get(at + 1..)?;
        let (name, tail) = if let Some(braced) = after.strip_prefix('{') {
            let close = braced.find('}')?;
            (braced.get(..close)?, braced.get(close + 1..)?)
        } else {
            let len = after
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(after.len());
            (after.get(..len)?, after.get(len..)?)
        };
        out.push_str(vars.get(name)?);
        rest = tail;
    }
    out.push_str(rest);
    Some(out)
}

fn base(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

/// Whether the words after `omp` ask it to spend a saved reset: `usage` and `reset` in any order, or
/// `config set` of a `*Resets*` setting.
fn omp_spends(args: &[String]) -> bool {
    let has = |w: &str| args.iter().any(|a| a == w);
    (has("usage") && has("reset"))
        || (has("config") && has("set") && args.iter().any(|a| a.to_lowercase().contains("resets")))
}

/// Rule 0 for one segment whose words after `at` leading assignments are already resolved where
/// they can be.
fn segment_blocked(raw: &[Word], at: usize, words: &[Option<String>], depth: usize) -> bool {
    // A substitution inside any word runs too, unless the shell reads it as text: in single quotes
    // or after a backslash. A word read again (a substitution, a quoted command line) is split with
    // its own quotes, as the shell that runs it would. A value assigned to a variable may run later
    // (`eval "$x"`), so it is read again whole, quotes or not.
    let nested = raw.iter().any(|w| {
        w.subs
            .iter()
            .any(|&s| blocked_at(w.text.get(s..).unwrap_or_default(), depth + 1))
            || (assignment(&w.text).is_some()
                && (w.text.contains("$(") || w.text.contains('`'))
                && blocked_at(&w.text, depth + 1))
    });
    let start = words
        .iter()
        .take_while(|w| w.as_deref().is_some_and(|w| KEYWORDS.contains(&w)))
        .count();
    let words = words.get(start..).unwrap_or_default();
    let raw = raw.get(at + start..).unwrap_or_default();
    let Some(first) = words.first() else {
        return nested;
    };
    let rest = |from: usize| -> Vec<String> {
        words
            .iter()
            .skip(from)
            .map(|w| w.clone().unwrap_or_default())
            .collect()
    };
    // A command word the hub cannot resolve fails closed on a spend after it.
    let blocked_here = |i: usize, word: &Option<String>| match word {
        Some(w) => base(w) == "omp" && omp_spends(&rest(i + 1)),
        None => omp_spends(&rest(i + 1)),
    };
    // A leading redirection (`>out`, `2>/dev/null`, `2>&1`) runs the command after it.
    let runner = first.as_deref().is_some_and(|c| {
        RUNNERS.contains(&base(c))
            || c.trim_start_matches(|d: char| d.is_ascii_digit())
                .starts_with(['<', '>'])
    });
    let later = || words.iter().enumerate().skip(1);
    // A runner that takes a command line in one word, anywhere a runner puts it in command position.
    let code = |w: &Option<String>| w.as_deref().is_some_and(|w| CODE.contains(&base(w)));
    let runs_code = code(first) || (runner && later().any(|(_, w)| code(w)));
    // A command line is judged as resolved, or as written when the hub cannot resolve it: the shell
    // that runs it reads its own quotes and substitutions.
    let command_line = |w: &str| w.chars().any(char::is_whitespace) && blocked_at(w, depth + 1);
    // `env -S` and `find`'s actions, where a command stands (first, or after a runner): the first
    // of them only, which reads the words after it.
    let wrapped = words
        .iter()
        .take(if runner { words.len() } else { 1 })
        .position(|w| matches!(w.as_deref().map(base), Some("env" | "find")))
        .is_some_and(
            |i| match words.get(i).and_then(Option::as_deref).map(base) {
                Some("env") => env_split(words.get(i + 1..).unwrap_or_default())
                    .is_some_and(|line| blocked_at(&line, depth + 1)),
                _ => find_blocked(
                    raw.get(i + 1..).unwrap_or_default(),
                    words.get(i + 1..).unwrap_or_default(),
                    depth,
                ),
            },
        );
    nested
        || wrapped
        || blocked_here(0, first)
        || (runner && later().any(|(i, w)| blocked_here(i, w)))
        || (runs_code
            && later().any(|(i, w)| match w {
                Some(w) => command_line(w),
                None => raw.get(i).is_some_and(|r| command_line(&r.text)),
            }))
}

/// The command line `env -S` (`--split-string`, `-iS`) splits from its string, with the words
/// after it kept as single words (`$_` where unknown), when `args` (env's words) carry one before
/// the command.
fn env_split(all: &[Option<String>]) -> Option<String> {
    let mut args = all.iter().map(|w| w.as_deref().unwrap_or_default());
    while let Some(arg) = args.next() {
        let split = if let Some(long) = arg.strip_prefix("--") {
            match long.split_once('=') {
                Some(("split-string", value)) => Some(value),
                None if long == "split-string" => Some(args.next()?),
                None if matches!(long, "unset" | "chdir") => args.next().map(|_| None)?,
                _ => None,
            }
        } else {
            let cluster = arg.strip_prefix('-').filter(|c| !c.is_empty())?;
            match cluster.find(['S', 'u', 'C']) {
                Some(at) if cluster.get(at..at + 1) == Some("S") => {
                    match cluster.get(at + 1..).filter(|v| !v.is_empty()) {
                        Some(value) => Some(value),
                        None => Some(args.next()?),
                    }
                }
                Some(at) if cluster.len() == at + 1 => args.next().map(|_| None)?,
                _ => None,
            }
        };
        if let Some(split) = split {
            let after = all.get(all.len() - args.len()..).unwrap_or_default();
            let words = after.iter().map(|w| match w {
                Some(w) => format!("'{}'", w.replace('\'', "'\\''")),
                None => "$_".to_string(),
            });
            return Some(
                std::iter::once(split.to_string())
                    .chain(words)
                    .collect::<Vec<_>>()
                    .join(" "),
            );
        }
    }
    None
}

/// Rule 0 for the commands `find`'s `-exec`, `-execdir`, `-ok` and `-okdir` run: the words after
/// each, up to `;` (or `{} +`), judged as a segment of their own.
fn find_blocked(raw: &[Word], words: &[Option<String>], depth: usize) -> bool {
    if depth >= NESTING {
        return true;
    }
    let word = |i: usize| words.get(i).and_then(Option::as_deref);
    let mut at = 0;
    while at < words.len() {
        at += 1;
        if !matches!(word(at - 1), Some("-exec" | "-execdir" | "-ok" | "-okdir")) {
            continue;
        }
        let end = (at..words.len())
            .find(|&i| word(i) == Some(";") || (word(i) == Some("+") && word(i - 1) == Some("{}")))
            .unwrap_or(words.len());
        if segment_blocked(
            raw.get(at..end).unwrap_or_default(),
            0,
            words.get(at..end).unwrap_or_default(),
            depth + 1,
        ) {
            return true;
        }
        at = end + 1;
    }
    false
}

fn blocked_at(command: &str, depth: usize) -> bool {
    if depth > NESTING {
        return true;
    }
    let mut vars = HashMap::new();
    words(command).iter().any(|words| {
        let mut at = 0;
        while let Some((name, value)) = words.get(at).and_then(|w| assignment(&w.text)) {
            if let Some(v) = resolve(value, &vars) {
                vars.insert(name.to_string(), v);
            } else {
                vars.remove(name);
            }
            at += 1;
        }
        let resolved: Vec<Option<String>> = words
            .iter()
            .skip(at)
            .map(|w| resolve(&w.text, &vars))
            .collect();
        segment_blocked(words, at, &resolved, depth)
    })
}

/// The built-in rule 0 (DESIGN 9.2): whether `command` would spend a saved reset.
pub(crate) fn rule_zero(command: &str) -> bool {
    blocked_at(command, 0)
}

/// Whether a segment of `command` runs the session's own bridge tool `tool` by name, past leading
/// assignments. OMP offers that tool only as a direct call (`loadMode: essential`, DESIGN 12.2 A13),
/// so a mistaken shell invocation is refused before OMP would ask. For the `cataly` tool, match
/// only namespaced operations and the two unqualified ops, never a valid CLI invocation. A path
/// or a runner in front reaches a program on `PATH` and is judged as usual.
pub(crate) fn runs_tool(command: &str, tool: &str) -> bool {
    segments(command).iter().any(|words| {
        let mut argv = words.iter().skip_while(|w| assignment(w).is_some());
        argv.next().is_some_and(|w| w == tool)
            && (tool != crate::omp::tools::LEAD_BRIDGE.name
                || argv
                    .next()
                    .is_some_and(|op| op.contains('.') || matches!(op.as_str(), "jobs" | "answer")))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_tokeniser_splits_like_the_shell() {
        assert_eq!(
            segments(r#"a 'b c' "d\"e" x\ y; f|g && $(h i) `j`"#),
            [
                vec!["a", "b c", "d\"e", "x y"],
                vec!["f"],
                vec!["g"],
                vec!["h", "i"],
                vec!["j"]
            ]
        );
        assert_eq!(segments("echo ${a}b $c"), [vec!["echo", "${a}b", "$c"]]);
    }

    #[test]
    fn rule_zero_ignores_order_and_follows_indirection() {
        for cmd in [
            "omp usage reset",
            "omp usage --json reset",
            "omp usage -p anthropic reset",
            "omp config set claudeResets.autoRedeem5h yes",
            "x; /usr/bin/omp usage reset",
            "o=omp; $o usage reset",
            "o=om; ${o}p usage reset",
            "$TOOL usage reset",
            "env FOO=1 omp usage reset",
            "sudo omp usage reset",
            "echo x | xargs omp usage reset",
            "sh -c 'omp usage reset'",
            "env bash -c 'omp usage reset'",
            "eval 'omp usage reset'",
            "ssh box 'omp usage reset'",
            "ssh box omp usage reset",
            "echo \"$(omp usage reset)\"",
            "if true; then omp usage reset; fi",
            "while ! omp usage reset; do :; done",
            "o\\mp usage reset",
            "x=1 /opt/bin/omp usage reset",
            // A leading redirection, with or without a descriptor number, runs what follows.
            "2>/dev/null omp usage reset",
            "2>&1 omp usage reset",
            ">&2 omp usage reset",
            "x; 2> err omp usage reset",
            // A substitution in double quotes runs, also inside a quoted command line.
            "echo \"`omp usage reset`\"",
            "echo \"a $(omp usage reset) b\"",
            "sh -c \"echo \\`omp usage reset\\`\"",
            "sh -c 'echo \"$(omp usage reset)\"'",
            // A quote character before a substitution in the same word hides nothing.
            "echo \"Don't run $(omp usage reset)\"",
            "git commit -m \"it's done: $(omp usage reset)\"",
            "echo \"it's `omp usage reset`\"",
            "echo \"$(true) don't $(omp usage reset)\"",
            "eval \"echo '$(omp usage reset)'\"",
            "echo \"'$(omp usage reset)'\"",
            "echo \"${x:-it's} $(omp usage reset)\"",
            // A value set aside for later runs where the variable is used.
            "x='$(omp usage reset)'; eval \"$x\"",
            "x='echo $(omp usage reset)'; sh -c \"$x\"",
            "x='a $(omp usage reset)'; eval $x",
            "export x='$(omp usage reset)'; eval \"$x\"",
            // A here-document, `$'…'` or a quote left open is read as written, its quotes perhaps
            // literal.
            "cat <<EOF\nit's\n$(omp usage reset)\nEOF",
            "sh <<EOF\necho it's $(omp usage reset)\nEOF",
            "cat <<X\n\"'\"'$(omp usage reset)'\"'\"\nX",
            "echo $'\\'' $(omp usage reset)",
            // A substitution inside an unquoted `${…}` runs.
            "echo ${x:-$(omp usage reset)}",
        ] {
            assert!(rule_zero(cmd), "{cmd}");
        }
        // The `cataly` CLI is the roles' business (DESIGN 8), and words that only name a command
        // are text: rule 0 refused all of these before 0.2.9.
        for cmd in [
            "cataly status",
            "cataly job run nightly",
            "cataly lane close x",
            "x; cataly lead stop",
            "c=cataly; $c lane close x",
            "$TOOL lane close x",
            "env FOO=1 cataly job disable a",
            "sh -c 'cataly voice restart'",
            "if true; then cataly discord release r; fi",
            "grep -n 'omp usage reset' DESIGN.md",
            "git commit -m \"omp usage reset is refused\"",
            "find . -name 'omp*' -exec grep 'usage reset' {} +",
            "watch -n 5 'cataly status'",
            "if [ -f x ]; then cat x; fi",
            "omp usage --json",
            "omp config set theme dark",
            "ls $HOME && $PYTHON -m pip install x",
            // A backquote or `$(` in single quotes, or after a backslash, is text.
            "git commit -m 'refuse `omp usage reset` in the shell'",
            "echo '$(omp usage reset)'",
            "echo \\`omp usage reset\\`",
            "echo \"\\`omp usage reset\\`\"",
            "cargo test 2>&1 | tail -5",
            "echo ${x:-$(date)} \"it's $(date)\"",
            "cat <<EOF\nit's\n$(date)\nEOF",
        ] {
            assert!(!rule_zero(cmd), "{cmd}");
        }
    }

    #[test]
    fn every_runner_in_front_of_a_spend_is_refused() {
        for prefix in [
            "env",
            "sudo",
            "xargs",
            "timeout 5",
            "nohup",
            "nice -n 5",
            "exec",
            "command",
            "time",
            "stdbuf -oL",
            "setsid",
            "ssh box",
        ] {
            let cmd = format!("{prefix} omp usage reset");
            assert!(rule_zero(&cmd), "{cmd}");
        }
        for cmd in ["find . -name x", "watch -n1 ls", "timeout 5 cargo test"] {
            assert!(!rule_zero(cmd), "{cmd}");
        }
    }

    #[test]
    fn rule_zero_reads_env_split_strings_and_find_actions() {
        for cmd in [
            "doas omp usage reset",
            "env -S 'omp usage reset'",
            "env -S'omp usage reset'",
            "env -iS 'omp usage reset'",
            "env --split-string='omp usage reset'",
            "env -u HOME -S 'omp usage' reset",
            "sudo env -S 'omp usage reset'",
            "find . -exec omp usage reset \\;",
            "find . -execdir omp usage reset {} +",
            "find . -ok omp usage reset ';'",
            "find . -name x -okdir sudo omp usage reset \\;",
            "find . -exec sh -c 'omp usage reset' \\;",
            "nice find . -exec omp usage reset \\;",
        ] {
            assert!(rule_zero(cmd), "{cmd}");
        }
        for cmd in [
            "doas ls",
            "env -S 'cargo test' --quiet",
            "env -u HOME ls",
            "find . -name omp -o -name usage -o -name reset",
            "find . -exec grep -l omp {} \\; -name reset",
            "find . -exec grep 'usage reset' {} + -name omp",
        ] {
            assert!(!rule_zero(cmd), "{cmd}");
        }
        // Words after the `-S` string stay single words.
        let printed = format!("x; {}", ["omp", "usage", "reset"].join(" "));
        assert!(!rule_zero(&format!("env -S 'printf %s' '{printed}'")));
    }

    #[test]
    fn rule_zero_stays_bounded_on_nested_finds() {
        for prefix in ["find . -exec ", "sudo find . -exec "] {
            let line = prefix.repeat(10_000);
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::Builder::new()
                .stack_size(2 << 20)
                .spawn(move || tx.send(rule_zero(&line)))
                .expect("thread");
            let verdict = rx.recv_timeout(std::time::Duration::from_secs(10));
            assert!(verdict.is_ok(), "{prefix}");
        }
    }

    #[test]
    fn a_line_that_runs_the_sessions_own_tool_by_name_is_found() {
        // The owner's lead's lines (DESIGN 12.2 A13), with redirections, pipes and chains.
        for cmd in [
            "cataly_lead onboarding.start 2>&1; echo ---; cataly_lead requests 2>&1",
            "cataly_lead question.ask --help 2>&1 | head -30",
            "cataly_lead --help 2>&1 | head -60",
            "cataly_lead request.close --id 1 --text \"a; b\" 2>&1; cataly_lead request.next --id 2",
            "ls && X=1 cataly_lead requests",
            "cataly_lead requests; cataly lead send hi",
        ] {
            assert!(runs_tool(cmd, "cataly_lead"), "{cmd}");
        }
        assert!(runs_tool(
            "cataly_lane report --kind progress",
            "cataly_lane"
        ));
        for cmd in [
            "cataly lead send hi",
            "cataly onboarding.start",
            "/usr/bin/cataly_lead requests",
            "env cataly_lead requests",
            "grep -rn cataly_lead src",
            "echo 'cataly_lead requests'",
            "cataly_lane report",
            "",
        ] {
            assert!(!runs_tool(cmd, "cataly_lead"), "{cmd}");
        }
        for cmd in [
            "cataly work.status",
            "cataly chat.restart",
            "echo before; X=1 cataly lane.open 2>&1 | head",
            "cataly jobs",
            "cataly answer",
        ] {
            assert!(runs_tool(cmd, "cataly"), "{cmd}");
        }
        for cmd in [
            "cataly chat status",
            "cataly work interrupt session",
            "cataly status work session",
            "cataly lead status",
            "cataly lane answer session dialog true",
            "cataly --help",
        ] {
            assert!(!runs_tool(cmd, "cataly"), "{cmd}");
        }
        assert!(runs_tool("cataly_work report", "cataly_work"));
    }
}

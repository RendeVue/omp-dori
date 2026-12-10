//! Report input validation and masked display text.

use std::iter::Peekable;
use std::str::Chars;

use serde::Deserialize;

const TEXT_MAX: usize = 8000;

/// The report tool's input (EVR req. 2).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ReportInput {
    pub(crate) text: String,
    /// Files the thread post carries as attachments (EVR req. 64).
    pub(crate) attach: Vec<String>,
    /// Who the lane needs to hear from, if anyone.
    pub(crate) needs: Option<Needs>,
    /// Optional schema default passed on `report` (only `None` or blank is accepted).
    pub(crate) evidence: Option<String>,
    /// Optional schema default passed on `report` (only `None` or blank is accepted).
    pub(crate) path: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Needs {
    Owner,
    #[serde(rename = "cataly", alias = "lead")]
    Lead,
}

impl Needs {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Lead => "lead",
        }
    }
}

/// Checks report text before any files are opened or anything is stored.
pub(crate) fn check_report(r: &ReportInput) -> Result<(), String> {
    if r.evidence
        .as_deref()
        .is_some_and(|ev| !ev.trim().is_empty())
    {
        return Err("evidence is for op submit, not report".into());
    }
    if r.path.as_deref().is_some_and(|p| !p.trim().is_empty()) {
        return Err("path is for op worktree, not report".into());
    }
    let text = r.text.trim();
    if text.is_empty() || text.chars().count() > TEXT_MAX {
        return Err("text must hold 1 to 8000 characters".into());
    }
    Ok(())
}

/// Display form of stored text: escapes and control characters dropped, line breaks folded into
/// single spaces (EVR req. 6, COORD req. 65).
pub(crate) fn display(text: &str) -> String {
    shown(text, false)
}

/// [`display`] with the line breaks kept: one line break stays one, two or more become one blank
/// line, and the spaces or tabs that indent a line stay as spaces. Every other blank run is one
/// space, as in [`display`].
fn display_lines(text: &str) -> String {
    shown(text, true)
}

fn shown(text: &str, lines: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    // The blank run since the last character shown: whether there is one, its line breaks, and the
    // spaces after its last line break.
    let (mut space, mut breaks, mut indent) = (false, 0usize, 0usize);
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            skip_escape(&mut chars);
            continue;
        }
        let blank = c.is_whitespace()
            || c.is_control()
            || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
        if blank {
            if out.is_empty() {
                continue;
            }
            space = true;
            if lines && c == '\n' {
                breaks += 1;
                indent = 0;
            } else if matches!(c, ' ' | '\t') {
                indent += 1;
            }
            continue;
        }
        if space {
            match breaks {
                0 => out.push(' '),
                1 => out.push('\n'),
                _ => out.push_str("\n\n"),
            }
            if breaks > 0 {
                out.extend(std::iter::repeat_n(' ', indent));
            }
            (space, breaks, indent) = (false, 0, 0);
        }
        out.push(c);
    }
    out
}

/// Consumes the escape sequence after an ESC (ECMA-48): a CSI (`ESC [`) through its final byte; a
/// control string (`ESC ]` such as a title or a hyperlink, `ESC P`, `ESC X`, `ESC ^`, `ESC _`)
/// through BEL or ST (`ESC \`); else intermediate bytes and one final byte. An ESC inside a control
/// string ends it and starts the next sequence; an ESC that starts no sequence, or a control string
/// that never ends, goes alone.
fn skip_escape(chars: &mut Peekable<Chars<'_>>) {
    loop {
        match chars.peek() {
            Some('[') => {
                chars.next();
                for n in chars.by_ref() {
                    if ('@'..='~').contains(&n) {
                        break;
                    }
                }
                return;
            }
            Some(']' | 'P' | 'X' | '^' | '_') => {
                // A control string that never ends keeps its text, so a stray introducer in tool
                // output hides nothing after it.
                let mut ahead = chars.clone();
                if !ahead.any(|n| matches!(n, '\u{7}' | '\u{1b}')) {
                    return;
                }
                chars.next();
                loop {
                    match chars.next() {
                        None | Some('\u{7}') => return,
                        Some('\u{1b}') if chars.next_if_eq(&'\\').is_some() => return,
                        Some('\u{1b}') => break,
                        Some(_) => {}
                    }
                }
            }
            Some(' '..='/') => {
                while chars.next_if(|n| matches!(n, ' '..='/')).is_some() {}
                chars.next_if(|n| matches!(n, '0'..='~'));
                return;
            }
            Some('0'..='~') => {
                chars.next();
                return;
            }
            _ => return,
        }
    }
}

/// First `max` characters with "(truncated)" when cut (EVR req. 17).
pub(crate) fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut s: String = text.chars().take(max).collect();
    s.push_str(" (truncated)");
    s
}

/// Thread text (EVR req. 20, WS req. 15): masked as the hub masks all it shows (secrets, home as
/// `~`), other absolute paths removed, links reduced to origin and path (no query, fragment, user
/// name or password), backticks as plain quotes. Punctuation around a word is kept around its
/// replacement, so "/etc/hosts," becomes "[path removed],".
pub(crate) fn thread_text(text: &str) -> String {
    let shown = clean_words(&crate::sys::secrets::mask_shapes(&display(text)));
    crate::sys::secrets::mask_known(&shown).into_owned()
}

/// [`thread_text`] with the text's lines kept ([`display_lines`]), each line cleaned the same way.
/// A secret that only shows its shape once the lines are folded (`Bearer` at the end of one line,
/// the credential on the next) would go unmasked here, so when masking the kept lines hides other
/// spans than masking the folded text, the text goes folded, as [`thread_text`].
pub(crate) fn thread_lines(text: &str) -> String {
    let kept = display_lines(text);
    let masked = crate::sys::secrets::mask_shapes(&kept);
    if display(&masked) != crate::sys::secrets::mask_shapes(&display(text)) {
        return thread_text(text);
    }
    let lines: Vec<String> = masked.split('\n').map(clean_words).collect();
    crate::sys::secrets::mask_known(&lines.join("\n")).into_owned()
}

/// One line of masked text as the thread shows it: see [`thread_text`].
fn clean_words(flat: &str) -> String {
    let mut out = Vec::new();
    for word in flat.split(' ') {
        let word = word.replace('`', "'");
        let lead = word.len() - word.trim_start_matches(['(', '"', '\'', '[']).len();
        let rest = word.get(lead..).unwrap_or_default();
        let core = rest.trim_end_matches([',', '.', ';', ':', '!', '?', ')', ']', '"', '\'']);
        let trail = rest.get(core.len()..).unwrap_or_default();
        let cleaned = if core.starts_with("http://") || core.starts_with("https://") {
            let (scheme, rest) = core.split_once("://").unwrap_or(("", core));
            let authority = rest
                .get(..rest.find('/').unwrap_or(rest.len()))
                .unwrap_or(rest);
            let origin_and_path = |s: &str| {
                let end = s.find(['?', '#']).unwrap_or(s.len());
                format!("{scheme}://{}", s.get(..end).unwrap_or(s))
            };
            match authority.rfind('@') {
                // A `?` or `#` before the `@`: a raw one in a password, or an `@` in the query.
                // Which one cannot be told, so neither is shown.
                Some(at) if authority.get(..at).is_some_and(|u| u.contains(['?', '#'])) => {
                    "[link removed]".to_string()
                }
                // The user name and password end at the last `@` before the path.
                Some(at) => origin_and_path(rest.get(at + 1..).unwrap_or_default()),
                None => origin_and_path(rest),
            }
        } else if core.starts_with('/') && core.len() > 1 {
            "[path removed]".to_string()
        } else {
            core.to_string()
        };
        out.push(format!(
            "{}{cleaned}{trail}",
            word.get(..lead).unwrap_or_default()
        ));
    }
    out.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_report_refuses_blank_or_oversized_text() {
        for text in ["  ".into(), "é".repeat(TEXT_MAX + 1)] {
            let input = ReportInput {
                text,
                ..ReportInput::default()
            };
            assert!(check_report(&input).is_err());
        }
        let input = ReportInput {
            text: "é".repeat(TEXT_MAX),
            ..ReportInput::default()
        };
        assert!(check_report(&input).is_ok());
    }

    /// A known value is masked in what the thread shows, after the link cleaner cut its query.
    #[test]
    fn thread_text_masks_known_values_after_cleaning() {
        crate::sys::secrets::learn(
            "test-evidence",
            vec!["https://hooks.example.test/T0/B0".into()],
        );
        let text = "hook https://hooks.example.test/T0/B0?access_token=qq77 sent";
        for shown in [thread_text(text), thread_lines(text)] {
            assert!(
                !shown.contains("hooks.example") && !shown.contains("qq77"),
                "{shown}"
            );
            assert!(shown.contains("[masked] sent"), "{shown}");
        }
    }

    /// Thread text is masked by `secrets::mask` (the home directory, secrets), then cleaned.
    #[test]
    fn display_and_thread_text_clean() {
        let home = std::env::var("HOME").unwrap();
        assert_eq!(display("a\u{1b}[31mb\n\nc\u{7}"), "ab c");
        assert_eq!(
            thread_text(&format!(
                "see {home}/x.rs and /etc/passwd at https://h.io/p?q=1 `x` ghp_{}",
                "a1".repeat(18)
            )),
            "see ~/x.rs and [path removed] at https://h.io/p 'x' [masked]"
        );
        assert_eq!(
            thread_text(&format!(
                "(/etc/hosts), {home}/a.txt. see https://h.io/p?q=1."
            )),
            "([path removed]), ~/a.txt. see https://h.io/p."
        );
        assert_eq!(cut("abcdef", 3), "abc (truncated)");
    }

    /// A report's thread post keeps its lines: a blank line stays one, a list stays a list, an
    /// indent stays, and each line is masked and cleaned as the one-line form is. A secret whose
    /// shape spans a line break posts folded, so it is masked as before.
    #[test]
    fn thread_lines_keep_paragraphs_and_still_mask() {
        assert_eq!(
            thread_lines("Done.\r\n\n\n- fmt: ok\n- see /etc/hosts\n\n  indented `x`\t\n"),
            "Done.\n\n- fmt: ok\n- see [path removed]\n\n  indented 'x'"
        );
        let token = format!("ghp_{}", "a1".repeat(18));
        assert_eq!(
            thread_lines(&format!("key:\n{token}\nnext")),
            "key:\n[masked]\nnext"
        );
        let bearer = "t0k".repeat(10);
        assert_eq!(
            thread_lines(&format!("auth: Bearer\n{bearer}\nnext")),
            "auth: Bearer [masked] next"
        );
    }

    /// An escape sequence goes whole: a CSI to its final byte, a control string such as a title
    /// (OSC) or a hyperlink (OSC 8) to its BEL or ST, and a two-character escape with its final.
    #[test]
    fn display_drops_whole_escape_sequences() {
        assert_eq!(display("a\u{1b}]0;title\u{7}b"), "ab");
        assert_eq!(
            display("see \u{1b}]8;;https://h.io/p?t=1\u{1b}\\the log\u{1b}]8;;\u{1b}\\ now"),
            "see the log now"
        );
        assert_eq!(display("a\u{1b}Pq#0\u{1b}\\b\u{1b}7c\u{1b}(Bd"), "abcd");
        // An ESC inside a control string ends it and starts the next sequence.
        assert_eq!(display("a\u{1b}]0;t\u{1b}[31mb"), "ab");
        // An ESC that starts no sequence goes alone, and so does one that opens a control string
        // that never ends: the text after it stays.
        assert_eq!(display("a\u{1b}\nb\u{1b}é"), "a bé");
        assert_eq!(
            display("a\u{1b}]0;rest of the report"),
            "a]0;rest of the report"
        );
        assert_eq!(
            thread_text(
                "see \u{1b}]8;;https://h.io/p?t=1\u{1b}\\https://h.io/p?t=1\u{1b}]8;;\u{1b}\\"
            ),
            "see https://h.io/p"
        );
    }

    /// A link keeps its origin and path: a user name and password before the host go too.
    #[test]
    fn thread_links_lose_their_credentials() {
        assert_eq!(
            thread_text(
                "clone https://bob:hunter2@example.com/r.git?x=1, then http://ci@h.io:8080"
            ),
            "clone https://example.com/r.git, then http://h.io:8080"
        );
        assert_eq!(
            thread_text("see https://h.io/a@b/c#top"),
            "see https://h.io/a@b/c"
        );
        // A `?` or `#` before an `@` may be in a password or the `@` in a query: neither shows.
        assert_eq!(
            thread_text("https://bob:p#ss@example.com/r.git, https://h.io?email=a@b.c"),
            "[link removed], [link removed]"
        );
        assert_eq!(
            thread_text("https://h.io/?email=a@b.c https://h.io#a@b"),
            "https://h.io/ [link removed]"
        );
    }

    #[test]
    fn report_input_accepts_blank_evidence_and_path_defaults_only() {
        let defaults: ReportInput = serde_json::from_str(
            r#"{"attach":[],"evidence":"","needs":"cataly","path":"","text":"built it"}"#,
        )
        .unwrap();
        assert!(check_report(&defaults).is_ok());

        let null_and_whitespace: ReportInput = serde_json::from_str(
            r#"{"attach":[],"evidence":null,"needs":null,"path":"  \t ","text":"built it"}"#,
        )
        .unwrap();
        assert!(check_report(&null_and_whitespace).is_ok());

        let blank_evidence = ReportInput {
            text: "built it".into(),
            evidence: Some("   ".into()),
            ..ReportInput::default()
        };
        assert!(check_report(&blank_evidence).is_ok());

        let bad_evidence: ReportInput = serde_json::from_str(
            r#"{"attach":[],"evidence":"  https://example.com/run/1  ","path":"","text":"built it"}"#,
        )
        .unwrap();
        assert_eq!(
            check_report(&bad_evidence).unwrap_err(),
            "evidence is for op submit, not report"
        );

        let bad_path: ReportInput = serde_json::from_str(
            r#"{"attach":[],"evidence":"","path":"/tmp/wt","text":"built it"}"#,
        )
        .unwrap();
        assert_eq!(
            check_report(&bad_path).unwrap_err(),
            "path is for op worktree, not report"
        );

        let unknown =
            serde_json::from_str::<ReportInput>(r#"{"text":"built it","kind":"progress"}"#);
        assert!(unknown.is_err());
    }
}

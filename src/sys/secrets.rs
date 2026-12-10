//! Secret-shape masking: the one place that recognises token-shaped strings (DESIGN 10.1) and hides
//! the owner's home directory. Built-in shapes, used to mask text and, through [`find_rule`], by the
//! backup scan beside owner patterns; and the secret values the hub holds ([`known`]).

mod known;

use std::borrow::Cow;

pub(crate) use known::{learn, learn_env, mask_known};

/// Replacement text for a masked secret.
pub(crate) const MASK: &str = "[masked]";

type Class = fn(u8) -> bool;

fn alnum(b: u8) -> bool {
    b.is_ascii_alphanumeric()
}
fn word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}
fn url_safe(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}
fn slack(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-'
}
fn upper_digit(b: u8) -> bool {
    b.is_ascii_uppercase() || b.is_ascii_digit()
}
fn bearer(b: u8) -> bool {
    url_safe(b) || matches!(b, b'.' | b'~' | b'+' | b'/' | b'=')
}
fn jwt(b: u8) -> bool {
    url_safe(b) || b == b'.'
}

/// Prefix, the characters allowed after it, and the minimum number of them.
const PREFIXED: [(&[u8], Class, usize, bool); 18] = [
    (b"github_pat_", word, 30, true),
    (b"ghp_", alnum, 30, true),
    (b"gho_", alnum, 30, true),
    (b"ghu_", alnum, 30, true),
    (b"ghs_", alnum, 30, true),
    (b"ghr_", alnum, 30, true),
    (b"glpat-", url_safe, 20, true),
    (b"xoxb-", slack, 10, true),
    (b"xoxp-", slack, 10, true),
    (b"xoxa-", slack, 10, true),
    (b"xoxs-", slack, 10, true),
    (b"xoxe-", slack, 10, true),
    (b"xapp-", slack, 10, true),
    (b"sk-", url_safe, 20, true),
    (b"AKIA", upper_digit, 16, true),
    (b"AIza", url_safe, 30, true),
    (b"eyJ", jwt, 30, true),
    // The prefix itself stays visible; only the credential after it is masked.
    (b"Bearer ", bearer, 20, false),
];

const PEM_BEGIN: &[u8] = b"-----BEGIN ";
const PEM_END: &[u8] = b"-----END ";
const PEM_TAIL: &[u8] = b"PRIVATE KEY-----";

/// The owner's home directory, which [`mask`] shows as `~`: `HOME` without a trailing slash, when
/// it is absolute and not the root.
static HOME: std::sync::LazyLock<Option<String>> = std::sync::LazyLock::new(|| {
    let home = std::env::var("HOME").ok()?;
    let home = home.trim_end_matches('/');
    (home.starts_with('/') && home.len() > 1).then(|| home.to_string())
});

/// Replaces every secret-shaped span and every known secret value with [`MASK`] and shows the
/// owner's home directory as `~`; borrows when nothing matched.
pub(crate) fn mask(text: &str) -> Cow<'_, str> {
    match mask_shapes(text) {
        Cow::Borrowed(text) => mask_known(text),
        Cow::Owned(text) => Cow::Owned(mask_known(&text).into_owned()),
    }
}

/// [`mask`] without the known values, for text cleaned further before [`mask_known`].
pub(crate) fn mask_shapes(text: &str) -> Cow<'_, str> {
    masked(text, HOME.as_deref())
}

/// [`mask`] with `home` as the home directory.
fn masked<'a>(text: &'a str, home: Option<&str>) -> Cow<'a, str> {
    let secrets = mask_secrets(text);
    match home {
        Some(home) if secrets.contains(home) => Cow::Owned(tilde(&secrets, home)),
        _ => secrets,
    }
}

fn mask_secrets(text: &str) -> Cow<'_, str> {
    let bytes = text.as_bytes();
    let Some(first) = next_secret(bytes, 0) else {
        return Cow::Borrowed(text);
    };
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    let mut span = Some(first);
    while let Some((start, end)) = span {
        out.push_str(text.get(copied..start).unwrap_or_default());
        out.push_str(MASK);
        copied = end;
        span = next_secret(bytes, end);
    }
    out.push_str(text.get(copied..).unwrap_or_default());
    Cow::Owned(out)
}

/// `home` as `~` where it starts a path of its own: not inside a longer path or name, so
/// `/x/home/me` and `/home/meg` stay as they are for the home `/home/me`.
fn tilde(text: &str, home: &str) -> String {
    let name = |c: char| c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | '~');
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    for (at, _) in text.match_indices(home) {
        let end = at + home.len();
        let before = text.get(..at).and_then(|t| t.chars().next_back());
        let after = text.get(end..).and_then(|t| t.chars().next());
        if before.is_none_or(|c| !name(c) && c != '/') && after.is_none_or(|c| !name(c)) {
            out.push_str(text.get(copied..at).unwrap_or_default());
            out.push('~');
            copied = end;
        }
    }
    out.push_str(text.get(copied..).unwrap_or_default());
    out
}

/// [`mask`], then Basic credentials and "password/secret/token/api key = value" pairs, whose name
/// stays visible (DISC-IN req. 56).
pub(crate) fn mask_all(text: &str) -> String {
    static PAIRS: std::sync::LazyLock<Option<regex::Regex>> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r#"(?-u:\b)((?i-u:basic)[ \t]+|(?i-u:password|passwd|secret|token|api[ _-]?key)[ \t]*[:=][ \t]*)("[^"\n]*"|'[^'\n]*'|[^ \t\r\n,;]+)"#,
        )
        .ok()
    });
    let masked = mask_shapes(text);
    let out = match PAIRS.as_ref() {
        Some(re) => re
            .replace_all(&masked, |c: &regex::Captures<'_>| {
                let name = c.get(1).map_or("", |m| m.as_str());
                let value = c.get(2).map_or("", |m| m.as_str());
                // "Basic" needs a credential-shaped word, so prose such as "basic idea" stays.
                let credential = value.len() >= 12
                    && value
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
                    && value.bytes().any(|b| b.is_ascii_digit() || b == b'=');
                if name.trim().eq_ignore_ascii_case("basic") && !credential {
                    format!("{name}{value}")
                } else {
                    format!("{name}{MASK}")
                }
            })
            .into_owned(),
        None => masked.into_owned(),
    };
    mask_known(&out).into_owned()
}

/// The name of the first built-in shape found in `bytes`, never the matched text.
pub(crate) fn find_rule(bytes: &[u8]) -> Option<&'static str> {
    let (start, _) = next_secret(bytes, 0)?;
    let rest = bytes.get(start..)?;
    let name = if rest.starts_with(PEM_BEGIN) {
        "private key block"
    } else if rest.starts_with(b"gh") || rest.starts_with(b"github_pat_") {
        "GitHub token"
    } else if rest.starts_with(b"xox") || rest.starts_with(b"xapp-") {
        "Slack token"
    } else if rest.starts_with(b"glpat-") {
        "GitLab token"
    } else if rest.starts_with(b"sk-") {
        "API key"
    } else if rest.starts_with(b"AKIA") {
        "AWS access key"
    } else if rest.starts_with(b"AIza") {
        "Google API key"
    } else if rest.starts_with(b"eyJ") {
        "JSON web token"
    } else if bytes.get(start.saturating_sub(7)..start) == Some(&b"Bearer "[..]) {
        "bearer credential"
    } else if discord(bytes, start).is_some() {
        "Discord bot token"
    } else {
        "Telegram bot token"
    };
    Some(name)
}

fn boundary(bytes: &[u8], at: usize) -> bool {
    at == 0 || bytes.get(at - 1).is_none_or(|b| !url_safe(*b))
}

fn run_len(bytes: &[u8], from: usize, class: Class) -> usize {
    bytes
        .get(from..)
        .map_or(0, |rest| rest.iter().take_while(|b| class(**b)).count())
}

fn next_secret(bytes: &[u8], from: usize) -> Option<(usize, usize)> {
    (from..bytes.len()).find_map(|at| match_at(bytes, at))
}

fn match_at(bytes: &[u8], at: usize) -> Option<(usize, usize)> {
    let rest = bytes.get(at..)?;
    if rest.starts_with(PEM_BEGIN) {
        return pem(bytes, at);
    }
    if !boundary(bytes, at) {
        return None;
    }
    for (prefix, class, min, mask_prefix) in PREFIXED {
        if rest.starts_with(prefix) {
            let body = at + prefix.len();
            let n = run_len(bytes, body, class);
            if n >= min {
                return Some((if mask_prefix { at } else { body }, body + n));
            }
        }
    }
    discord(bytes, at).or_else(|| telegram(bytes, at))
}

/// A private key block from its header through its end line; a block whose end was cut off (a
/// clipped message) is masked through the end of the text.
fn pem(bytes: &[u8], at: usize) -> Option<(usize, usize)> {
    let header_end = at + find(bytes.get(at..)?, b"\n").unwrap_or(bytes.len() - at);
    find(bytes.get(at..header_end)?, PEM_TAIL)?;
    let tail = find(bytes.get(at..)?, PEM_END).and_then(|end| {
        let end_marker = at + end;
        Some(end_marker + find(bytes.get(end_marker..)?, PEM_TAIL)? + PEM_TAIL.len())
    });
    Some((at, tail.unwrap_or(bytes.len())))
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Discord bot token: 24-28, a dot, 6-7, a dot, 27-40 URL-safe characters.
fn discord(bytes: &[u8], at: usize) -> Option<(usize, usize)> {
    let a = run_len(bytes, at, url_safe);
    if !(24..=28).contains(&a) || bytes.get(at + a) != Some(&b'.') {
        return None;
    }
    let b_start = at + a + 1;
    let b = run_len(bytes, b_start, url_safe);
    if !(6..=7).contains(&b) || bytes.get(b_start + b) != Some(&b'.') {
        return None;
    }
    let c_start = b_start + b + 1;
    let c = run_len(bytes, c_start, url_safe);
    (27..=40).contains(&c).then_some((at, c_start + c))
}

/// Telegram bot token: 8-10 digits, a colon, 35 URL-safe characters.
fn telegram(bytes: &[u8], at: usize) -> Option<(usize, usize)> {
    let digits = run_len(bytes, at, |b| b.is_ascii_digit());
    if !(8..=10).contains(&digits) || bytes.get(at + digits) != Some(&b':') {
        return None;
    }
    let start = at + digits + 1;
    let n = run_len(bytes, start, url_safe);
    (n >= 35).then_some((at, start + n))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_known_shapes() {
        let gh = format!("token ghp_{} end", "a1".repeat(18));
        assert_eq!(mask(&gh), "token [masked] end");
        let pat = format!("github_pat_{}", "A_b9".repeat(10));
        assert_eq!(mask(&pat), MASK);
        assert_eq!(mask(&format!("xoxb-{}", "1234-abcd".repeat(3))), MASK);
        assert_eq!(
            mask(&format!("key=sk-ant-{}", "x".repeat(30))),
            "key=[masked]"
        );
        assert_eq!(mask(&format!("AKIA{}", "Q7".repeat(8))), MASK);
        assert_eq!(
            mask(&format!("Authorization: Bearer {}", "t0k".repeat(10))),
            "Authorization: Bearer [masked]"
        );
        let discord = format!("{}.{}.{}", "M".repeat(26), "abcdef", "z".repeat(30));
        assert_eq!(mask(&discord), MASK);
        let telegram = format!("123456789:{}", "A".repeat(35));
        assert_eq!(mask(&telegram), MASK);
        let kind = "RSA PRIVATE KEY-----";
        let pem = format!(
            "a\n-----BEGIN {kind}\n{}\n-----END {kind}\nb",
            "QUJD".repeat(16)
        );
        assert_eq!(mask(&pem), "a\n[masked]\nb");
    }

    /// A private key whose end line was cut off (a clipped message) is masked through the end.
    #[test]
    fn masks_a_key_block_without_its_end() {
        let cut = format!(
            "see\n-----BEGIN OPENSSH PRIVATE KEY-----\n{}",
            "QUJD".repeat(64)
        );
        assert_eq!(mask(&cut), "see\n[masked]");
    }

    /// A known value is masked in posts and in the stored conversation, after every other rule.
    #[test]
    fn masks_known_values_after_the_other_rules() {
        learn("Kx9-velvet-77");
        let shown = mask("a Kx9-velvet-77 b");
        assert!(
            !shown.contains("velvet") && shown.contains("a [masked] b"),
            "{shown}"
        );
        assert!(!mask_all("my password: Kx9-velvet-77 and Kx9-velvet-77").contains("velvet"));
        let beside = format!("ghp_{} Kx9-velvet-77", "a1".repeat(18));
        assert_eq!(mask(&beside), "[masked] [masked]");
    }

    #[test]
    fn leaves_ordinary_text_alone() {
        for text in [
            "plain words and a path /home/o/x",
            "ghp_short",
            "task-123 is done",
            "-----BEGIN PUBLIC KEY-----",
            "risk-free sk-abc",
            "",
        ] {
            assert!(
                matches!(masked(text, Some("/home/me")), Cow::Borrowed(_)),
                "{text}"
            );
        }
        assert_eq!(mask(&format!("x ghs_{}", "9".repeat(36))), "x [masked]");
        // A prefix inside a longer word is not a token start.
        assert!(matches!(
            mask(&format!("mask-{}", "x".repeat(30))),
            Cow::Borrowed(_)
        ));
    }

    /// The home directory shows as `~` where a path starts with it, together with the secrets; a
    /// longer name or a path that only contains it stays.
    #[test]
    fn the_home_directory_shows_as_a_tilde() {
        let home = Some("/home/me");
        assert_eq!(
            masked(
                &format!("see /home/me/x.rs, (/home/me) and ghp_{}", "a1".repeat(18)),
                home
            ),
            "see ~/x.rs, (~) and [masked]"
        );
        for text in ["/home/meg/x", "/srv/home/me/x", "~/home/me", "/home/me.bak"] {
            assert_eq!(masked(text, home), text);
        }
        assert_eq!(masked("cd /home/me", None), "cd /home/me");
    }
}

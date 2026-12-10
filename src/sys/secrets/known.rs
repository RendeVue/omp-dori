//! The exact secret values the hub holds, kept in memory only and masked wherever they appear.

use std::borrow::Cow;
use std::ffi::OsString;
use std::sync::{PoisonError, RwLock};

/// Every value learned since the hub started, each once. A value stays when its source gives
/// another (a new token in its file), so text that still quotes the old one is masked too.
static KNOWN: RwLock<Vec<String>> = RwLock::new(Vec::new());

/// Keeps `value` for masking when it has 8 characters or more and no blank, as shorter ones are
/// ordinary words too.
pub(crate) fn learn(value: &str) {
    if value.chars().count() < 8 || value.chars().any(char::is_whitespace) {
        return;
    }
    let mut known = KNOWN.write().unwrap_or_else(PoisonError::into_inner);
    if !known.iter().any(|k| k == value) {
        known.push(value.to_string());
    }
}

/// Learns the values of `vars`, the hub's environment, whose name says they are secret.
pub(crate) fn learn_env(vars: impl Iterator<Item = (OsString, OsString)>) {
    for (name, value) in vars {
        if let (Some(name), Some(value)) = (name.to_str(), value.to_str())
            && secret_name(name)
        {
            learn(value);
        }
    }
}

/// Whether a variable's name ends like a secret's, in any case.
fn secret_name(name: &str) -> bool {
    const ENDS: [&str; 9] = [
        "TOKEN", "SECRET", "PASSWORD", "PASSWD", "PHRASE", "APIKEY", "_KEY", "_PAT", "_PASS",
    ];
    ENDS.iter()
        .any(|end| name.to_ascii_uppercase().ends_with(end))
}

/// `text` with every known value masked where it appears as written, overlapping ones once.
pub(crate) fn mask_known(text: &str) -> Cow<'_, str> {
    let known = KNOWN.read().unwrap_or_else(PoisonError::into_inner);
    let mut spans: Vec<(usize, usize)> = known
        .iter()
        .filter(|v| v.len() <= text.len())
        .flat_map(|v| {
            text.match_indices(v.as_str())
                .map(|(at, v)| (at, at + v.len()))
        })
        .collect();
    drop(known);
    if spans.is_empty() {
        return Cow::Borrowed(text);
    }
    spans.sort_unstable();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0;
    for (start, end) in spans {
        if start >= copied {
            out.push_str(text.get(copied..start).unwrap_or_default());
            out.push_str(super::MASK);
        }
        copied = copied.max(end);
    }
    out.push_str(text.get(copied..).unwrap_or_default());
    Cow::Owned(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn learns_secret_named_values_of_eight_characters_without_blanks() {
        for name in [
            "OPENAI_API_KEY",
            "GH_PAT",
            "PGPASSWORD",
            "deploy_token",
            "CLIENT_SECRET",
            "DB_PASSWD",
            "SEED_PHRASE",
            "STRIPE_APIKEY",
            "SMTP_PASS",
        ] {
            assert!(secret_name(name), "{name}");
        }
        for name in ["KEY_FILE", "TOKEN_LIMIT", "PATH", "MONKEY"] {
            assert!(!secret_name(name), "{name}");
        }
        let vars = [
            ("SERVICE_API_KEY", "kept-a1-value"),
            ("BUILD_ROOT", "plain-a1-path"),
            ("GH_PAT", "short"),
            ("PGPASSWORD", "two words"),
        ];
        learn_env(
            vars.into_iter()
                .map(|(name, value)| (OsString::from(name), OsString::from(value))),
        );
        let shown = mask_known("kept-a1-value plain-a1-path short two words");
        assert_eq!(shown, "[masked] plain-a1-path short two words");
    }

    /// A value stays masked when its source gives another later (a token changed in its file),
    /// and is kept once however often it is learned; a value inside another is masked with it.
    #[test]
    fn keeps_each_value_once_for_the_life_of_the_hub() {
        learn("kept-b1-value");
        learn("kept-b2-value");
        learn("kept-b1-value");
        let shown = mask_known("kept-b1-value kept-b2-value");
        assert_eq!(shown, "[masked] [masked]");
        learn("kept-c1-value-tail");
        learn("pt-c1-value");
        assert_eq!(mask_known("kept-c1-value-tail"), "[masked]");
        let known = KNOWN.read().unwrap();
        assert_eq!(known.iter().filter(|v| *v == "kept-b1-value").count(), 1);
    }
}

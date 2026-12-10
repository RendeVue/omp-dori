//! The exact secret values the hub holds, kept in memory only and masked wherever they appear.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::{PoisonError, RwLock};

/// What each source (the environment, a relay token) gave, by source.
static KNOWN: RwLock<BTreeMap<String, Vec<String>>> = RwLock::new(BTreeMap::new());

/// Keeps `values` as what `source` holds: those of 8 characters or more without a blank, as
/// shorter ones are ordinary words too. A source that gives none keeps what it gave before.
pub(crate) fn learn(source: &str, values: Vec<String>) {
    let values: Vec<String> = values
        .into_iter()
        .filter(|v| v.chars().count() >= 8 && !v.chars().any(char::is_whitespace))
        .collect();
    if !values.is_empty() {
        let known = &mut KNOWN.write().unwrap_or_else(PoisonError::into_inner);
        known.insert(source.to_string(), values);
    }
}

/// Learns the values of the hub's environment variables whose name says they are secret.
pub(crate) fn learn_env() {
    let values = std::env::vars_os()
        .filter_map(|(name, value)| {
            secret_name(name.to_str()?).then(|| value.into_string().ok())?
        })
        .collect();
    learn("environment", values);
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
        .values()
        .flatten()
        .filter(|v| v.len() <= text.len())
        .flat_map(|v| {
            text.match_indices(v.as_str())
                .map(|(at, v)| (at, at + v.len()))
        })
        .collect();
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
        for name in ["OPENAI_API_KEY", "GH_PAT", "PGPASSWORD", "deploy_token"] {
            assert!(secret_name(name), "{name}");
        }
        for name in ["KEY_FILE", "TOKEN_LIMIT", "PATH", "MONKEY"] {
            assert!(!secret_name(name), "{name}");
        }
        learn(
            "test-a",
            vec!["kept-a1-value".into(), "short".into(), "two words".into()],
        );
        learn("test-a", vec!["short".into()]);
        let shown = mask_known("kept-a1-value short two words");
        assert!(shown.starts_with("[masked] short two"), "{shown}");
    }
}

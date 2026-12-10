//! Work-session rows and their owner-only stop controls.

use serde_json::{Value, json};

use super::{Language, button, cut, plain, t, text_display};
use crate::lanes::ThreadStatus;

pub(crate) const STOP: &str = "ops:stop:";
pub(crate) const LIST: &str = "ops:work:";
const SHOWN: usize = 2;
const PAGE: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Line {
    pub(crate) key: String,
    pub(crate) run: String,
    pub(crate) title: String,
    pub(crate) status: ThreadStatus,
    /// Finished and total TODOs, when the live OMP session reports a list.
    pub(crate) todo_counts: Option<(usize, usize)>,
    pub(crate) context_percent: Option<u64>,
}

pub(crate) fn stop(key: &str, run: &str, lang: Language) -> Value {
    button(
        t(lang, "중지", "Stop"),
        "⏹",
        &format!("{STOP}{run}:{key}"),
        4,
    )
}

/// The same title and state shown in the owner panel and `status lanes`.
pub(crate) fn summary(title: &str, status: ThreadStatus, lang: Language) -> String {
    let title = cut(&crate::sys::secrets::mask(title), 100);
    let title = title.replace(char::is_control, " ");
    format!("{title} · {}", status.word(lang))
}

fn row(line: &Line, lang: Language) -> (String, Value) {
    let mut text = plain(&summary(&line.title, line.status, lang));
    let todos = line
        .todo_counts
        .map(|(done, total)| format!("{} {done}/{total}", t(lang, "할 일", "TODO")));
    let context = line
        .context_percent
        .map(|used| format!("{} {used}%", t(lang, "컨텍스트", "Context")));
    let facts: Vec<_> = [todos, context].into_iter().flatten().collect();
    if !facts.is_empty() {
        text.push('\n');
        text.push_str(&facts.join(" · "));
    }
    (text, stop(&line.key, &line.run, lang))
}

pub(crate) fn rows(lines: &[Line], error: Option<&str>, lang: Language) -> Vec<(String, Value)> {
    if error.is_some() {
        return vec![(
            t(
                lang,
                "작업 세션을 읽지 못했습니다.",
                "Could not read work sessions.",
            )
            .into(),
            button(t(lang, "다시 읽기", "Reload"), "🔄", &format!("{LIST}0"), 2),
        )];
    }
    let mut rows: Vec<_> = lines
        .iter()
        .take(SHOWN)
        .map(|line| row(line, lang))
        .collect();
    if lines.len() > SHOWN {
        rows.push((
            match lang {
                Language::Korean => format!("작업 세션 {}개 더", lines.len() - SHOWN),
                Language::English => format!("{} more work sessions", lines.len() - SHOWN),
            },
            button(
                t(lang, "전체 목록", "All sessions"),
                "📋",
                &format!("{LIST}0"),
                2,
            ),
        ));
    }
    rows
}

pub(crate) fn page(lines: &[Line], offset: usize, lang: Language) -> Value {
    let start = offset.min(lines.len().saturating_sub(1)) / PAGE * PAGE;
    let mut parts: Vec<Value> = lines
        .iter()
        .skip(start)
        .take(PAGE)
        .map(|line| {
            let (text, control) = row(line, lang);
            json!({"type": 9, "components": [text_display(&text)], "accessory": control})
        })
        .collect();
    if parts.is_empty() {
        parts.push(text_display(t(
            lang,
            "열린 작업 세션이 없습니다.",
            "No open work sessions.",
        )));
    }
    let mut navigation = Vec::new();
    if start > 0 {
        navigation.push(button(
            t(lang, "이전", "Previous"),
            "⬅️",
            &format!("{LIST}{}", start - PAGE),
            2,
        ));
    }
    if lines.len().saturating_sub(start) > PAGE {
        navigation.push(button(
            t(lang, "다음", "Next"),
            "➡️",
            &format!("{LIST}{}", start + PAGE),
            2,
        ));
    }
    if !navigation.is_empty() {
        parts.push(json!({"type": 1, "components": navigation}));
    }
    json!({"flags": super::COMPONENTS_V2 | 64, "components": [{"type": 17, "components": parts}]})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(n: usize) -> Vec<Line> {
        (0..n)
            .map(|i| Line {
                key: format!("k{i}"),
                run: format!("r{i}"),
                title: format!("session {i}"),
                status: ThreadStatus::Working,
                todo_counts: None,
                context_percent: None,
            })
            .collect()
    }

    fn emoji(button: &Value) -> &str {
        button["emoji"]["name"].as_str().unwrap_or_default()
    }

    /// Discord refuses a button whose emoji is not one (`≡`, `↻`, `←`, `→` fail the whole panel
    /// edit with 50035 `COMPONENT_INVALID_EMOJI`); these are the ones it accepts.
    #[test]
    fn work_buttons_use_emoji_discord_accepts() {
        let lang = Language::English;
        let three = rows(&lines(3), None, lang);
        assert_eq!(emoji(&three[0].1), "⏹");
        assert_eq!(emoji(&three[2].1), "📋");
        assert_eq!(emoji(&rows(&[], Some("boom"), lang)[0].1), "🔄");
        let page = page(&lines(12), 5, lang);
        let parts = page["components"][0]["components"].as_array().unwrap();
        let nav = parts.last().unwrap()["components"].as_array().unwrap();
        let nav: Vec<&str> = nav.iter().map(emoji).collect();
        assert_eq!(nav, ["⬅️", "➡️"]);
    }
}

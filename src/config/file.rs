//! Text-preserving edits of the config file, shared by the hub and `cataly setup`. A write
//! snapshots the file (identity and bytes), validates the result as `cataly config check` does,
//! re-checks the snapshot just before an atomic replace (or a create that never overwrites), and
//! reads the file back, so a hand edit made meanwhile is never clobbered.

use std::fmt::Write as _;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use super::{FILE_MAX, WORK_CAPACITY, describe, parse, sha256_hex};
use crate::sys::fs::{create_atomic, read_private, write_atomic};

mod lead_model;
mod source;

pub(crate) use lead_model::{
    Thinking, add_lead_instructions, cataly_section, set_cataly_cwd, set_lead_model,
};

/// Device, inode, mode, owner, group, size and the modification and change times.
type Identity = (u64, u64, u32, u32, u32, u64, i64, i64, i64, i64);

/// What identifies the file: any change of it means someone else wrote meanwhile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Snapshot {
    identity: Option<Identity>,
    pub(crate) bytes: Option<Vec<u8>>,
}

impl Snapshot {
    pub(crate) fn digest(&self) -> String {
        self.bytes
            .as_deref()
            .map_or_else(|| "none".to_string(), sha256_hex)
    }
}

fn check_size(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > FILE_MAX {
        return Err(format!("{} is larger than 1 MiB", path.display()));
    }
    Ok(())
}

pub(crate) fn snapshot(path: &Path) -> Result<Snapshot, String> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Snapshot {
                identity: None,
                bytes: None,
            });
        }
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    // The same rule the hub applies when it reads the file: refuse, naming the fix.
    crate::sys::fs::check_private_file(path, &meta)
        .map_err(|e| format!("{e}; nothing is written to it"))?;
    let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
    check_size(path, &bytes)?;
    Ok(Snapshot {
        identity: Some((
            meta.dev(),
            meta.ino(),
            meta.mode(),
            meta.uid(),
            meta.gid(),
            meta.size(),
            meta.mtime(),
            meta.mtime_nsec(),
            meta.ctime(),
            meta.ctime_nsec(),
        )),
        bytes: Some(bytes),
    })
}

/// A TOML basic string.
pub(crate) fn toml_string(value: &str) -> String {
    let mut out = String::from("\"");
    for c in value.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04X}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A TOML array of basic strings, such as `["1", "2"]`.
pub(crate) fn string_list<T: ToString>(items: &[T]) -> String {
    let quoted: Vec<String> = items.iter().map(|i| toml_string(&i.to_string())).collect();
    format!("[{}]", quoted.join(", "))
}

/// Sets `key` in `[section]` to `value`, replacing its line or adding it; everything else is kept.
pub(crate) fn set_key(text: &str, section: &str, key: &str, value: &str) -> String {
    set_rendered(text, section, key, &toml_string(value))
}

/// [`set_key`] with a value already written as TOML. A table header's trailing comment is kept,
/// not treated as part of its name.
pub(crate) fn set_rendered(text: &str, section: &str, key: &str, rendered: &str) -> String {
    let line = format!("{key} = {rendered}");
    let header = format!("[{section}]");
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    let start = lines
        .iter()
        .position(|l| l.split('#').next().unwrap_or_default().trim() == header);
    let Some(start) = start else {
        return append_setting(text, section, key, rendered);
    };
    let end = lines
        .iter()
        .enumerate()
        .skip(start + 1)
        .find(|(_, l)| l.trim_start().starts_with('['))
        .map_or(lines.len(), |(i, _)| i);
    let existing = (start + 1..end).find(|i| {
        lines
            .get(*i)
            .and_then(|l| l.trim_start().strip_prefix(key))
            .is_some_and(|rest| rest.trim_start().starts_with('='))
    });
    if let Some(i) = existing {
        // A value may go on over several lines (an array, a multi-line string): all of them go,
        // and a comment after the value stays, even when it ends on the first line.
        let (last, tail) = value_lines(text, section, key)
            .filter(|v| v.first == i)
            .map_or((i, ""), |v| (v.last, v.tail));
        let line = if tail.trim_start().starts_with('#') {
            format!("{line}{}", tail.trim_end_matches('\r'))
        } else {
            line
        };
        lines.splice(i..=last, [line]);
    } else {
        let last = (start..end)
            .rev()
            .find(|i| lines.get(*i).is_some_and(|l| !l.trim().is_empty()))
            .unwrap_or(start);
        lines.insert(last + 1, line);
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

/// Where `key`'s value in `[section]` lies, from the parsed document: its first and last line
/// (from 0) and the rest of its last line after it. `None` when the text does not parse or has no
/// such value.
fn value_lines<'a>(text: &'a str, section: &str, key: &str) -> Option<ValueLines<'a>> {
    let document = source::document(text).ok()?;
    let mut table = document.get_ref();
    for name in section.split('.') {
        table = table.get(name)?.get_ref().as_table()?;
    }
    let span = table.get(key)?.span();
    let line = |at: usize| text.get(..at).map(|before| before.matches('\n').count());
    let after = text.get(span.end..)?;
    Some(ValueLines {
        first: line(span.start)?,
        last: line(span.end)?,
        tail: after.get(..after.find('\n').unwrap_or(after.len()))?,
    })
}

struct ValueLines<'a> {
    first: usize,
    last: usize,
    tail: &'a str,
}

/// Adds a table already known to be missing from the parsed document.
fn append_setting(text: &str, section: &str, key: &str, rendered: &str) -> String {
    let newline = source::newline(text);
    let mut out = text.to_owned();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push_str(newline);
    }
    // Keep existing blank lines, adding a separator only after a non-blank line.
    if out
        .lines()
        .next_back()
        .is_some_and(|line| !line.trim().is_empty())
    {
        out.push_str(newline);
    }
    let _ = write!(out, "[{section}]{newline}{key} = {rendered}{newline}");
    out
}

/// Writes a setting to the existing `[workers.NAME]`, including a legacy capacity key.
pub(crate) fn set_worker_setting(
    text: &str,
    name: &str,
    key: &str,
    rendered: &str,
) -> Result<String, String> {
    let document = source::document(text)?;
    if let Some(workers) = document.get_ref().get("workers") {
        let workers_table = workers
            .get_ref()
            .as_table()
            .ok_or("[workers] must be a table")?;
        if let Some(worker) = workers_table.get(name) {
            let settings = worker
                .get_ref()
                .as_table()
                .ok_or_else(|| format!("[workers.{name}] must be a table"))?;
            let key = if key == WORK_CAPACITY.canonical {
                WORK_CAPACITY
                    .select(|key| settings.contains_key(key))
                    .ok_or_else(|| {
                        format!(
                            "workers.{name}.work cannot be declared together with workers.{name}.lanes"
                        )
                    })?
            } else {
                key
            };
            let span = worker.span();
            let form = text.get(span.clone()).ok_or("invalid worker table span")?;
            let layout = if form.starts_with(['[', '{']) {
                span
            } else {
                workers.span()
            };
            return source::set_table_setting(text, settings, layout, key, rendered, "destination");
        }
    }
    let segment = if name.contains('.') {
        toml_string(name)
    } else {
        name.to_string()
    };
    Ok(append_setting(
        text,
        &format!("workers.{segment}"),
        key,
        rendered,
    ))
}

/// Edits the file as it is now: `change` gets its text (`missing` when there is no file) and
/// returns the new text, which must be a valid config; the write follows the snapshot, atomic-write
/// and read-back rules of [`publish`]. Returns the text written.
pub(crate) fn edit(
    path: &Path,
    missing: &str,
    change: impl FnOnce(&str) -> Result<String, String>,
) -> Result<String, String> {
    let before = snapshot(path)?;
    let text = match &before.bytes {
        Some(b) => {
            String::from_utf8(b.clone()).map_err(|_| format!("{} is not UTF-8", path.display()))?
        }
        None => missing.to_string(),
    };
    let text = change(&text)?;
    parse(&text)
        .map_err(|e| format!("the result would not be a valid config: {}", describe(&e)))?;
    publish(path, &before, text.as_bytes())?;
    Ok(text)
}

/// Re-checks the snapshot, writes atomically (never overwriting a file that appeared meanwhile), and
/// reads the result back.
pub(crate) fn publish(path: &Path, before: &Snapshot, bytes: &[u8]) -> Result<(), String> {
    check_size(path, bytes)?;
    if let Some(dir) = path.parent() {
        crate::sys::fs::ensure_private_dir(dir).map_err(|e| e.to_string())?;
    }
    publish_in_place(path, before, bytes)
}

/// [`publish`] without requiring or creating an owner-only parent directory.
pub(crate) fn publish_in_place(path: &Path, before: &Snapshot, bytes: &[u8]) -> Result<(), String> {
    check_size(path, bytes)?;
    check_unchanged(path, before)?;
    let written = if before.bytes.is_some() {
        write_atomic(path, bytes)
    } else {
        create_atomic(path, bytes)
    };
    written.map_err(|e| e.to_string())?;
    match read_private(path, FILE_MAX) {
        Ok(Some(back)) if back == bytes => Ok(()),
        _ => Err(format!("{} did not read back as written", path.display())),
    }
}

/// Verifies that the exact config checked earlier is still the one on disk.
pub(crate) fn check_unchanged(path: &Path, before: &Snapshot) -> Result<(), String> {
    if snapshot(path)? != *before {
        return Err(format!(
            "{} changed meanwhile; your edit is kept, try again",
            path.display()
        ));
    }
    Ok(())
}

/// Removes the actual worker table, whether it is header-based, inline or defined by dotted keys.
pub(crate) fn remove_worker_section(text: &str, name: &str) -> Result<String, String> {
    let mut output = text.to_owned();
    loop {
        let document = source::document(&output)?;
        let Some(workers) = document.get_ref().get("workers") else {
            return Ok(output);
        };
        let workers_table = workers
            .get_ref()
            .as_table()
            .ok_or("[workers] must be a table")?;
        let Some((worker_key, worker)) = workers_table.get_key_value(name) else {
            return Ok(output);
        };
        let span = worker.span();
        let form = output
            .get(span.clone())
            .ok_or("invalid worker table span")?;
        if form.starts_with('[') {
            return source::remove_header_table(&output, worker);
        }
        let (key_start, value_end) = if form.starts_with('{') {
            (worker_key.span().start, span.end)
        } else {
            let (key, value) = worker
                .get_ref()
                .as_table()
                .and_then(|settings| settings.iter().next())
                .ok_or_else(|| format!("cannot remove [workers.{name}]: not a worker table"))?;
            (key.span().start, value.span().end)
        };
        // Reparse after each assignment, so separators use the current source positions.
        output = source::remove_assignment(&output, workers.span(), key_start, value_end)?;
    }
}

/// Removes a voice setting, including a price table defined with a header or dotted keys.
pub(crate) fn remove_voice_setting(text: &str, key: &str) -> Result<String, String> {
    let mut output = text.to_owned();
    loop {
        let document = source::document(&output)?;
        let Some(voice) = document.get_ref().get("voice") else {
            return Ok(output);
        };
        let settings = voice
            .get_ref()
            .as_table()
            .ok_or("[voice] must be a table")?;
        let Some((name, value)) = settings.get_key_value(key) else {
            return Ok(output);
        };
        let span = value.span();
        let form = output
            .get(span.clone())
            .ok_or("invalid voice setting span")?;
        if let Some(fields) = value.get_ref().as_table()
            && !form.starts_with('{')
        {
            let explicit = form.starts_with('[');
            if let Some((field, entry)) = fields.iter().next() {
                // Voice price tables have direct numeric fields. Do not remove arbitrary nested
                // tables, whose declarations can be separated by unrelated settings.
                if entry.get_ref().as_table().is_some() {
                    return Err(format!("cannot remove voice.{key}: nested table"));
                }
                let layout = if explicit { span } else { voice.span() };
                output = source::remove_assignment(
                    &output,
                    layout,
                    field.span().start,
                    entry.span().end,
                )?;
                continue;
            }
            if explicit {
                // At this point only the header remains. Keep its comment, if any.
                output.replace_range(span, "");
                return Ok(output);
            }
            return Err(format!("cannot remove voice.{key}: no assignment"));
        }
        return source::remove_assignment(&output, voice.span(), name.span().start, span.end);
    }
}

/// Sets a voice key without changing the spelling of its table or keys. Non-inline price tables
/// are removed before their replacement is written as a value.
pub(crate) fn set_voice_setting(text: &str, key: &str, rendered: &str) -> Result<String, String> {
    let document = source::document(text)?;
    let Some(voice) = document.get_ref().get("voice") else {
        return Ok(append_setting(text, "voice", key, rendered));
    };
    let settings = voice
        .get_ref()
        .as_table()
        .ok_or("[voice] must be a table")?;
    if let Some(value) = settings.get(key)
        && value.get_ref().as_table().is_some()
        && !text
            .get(value.span())
            .ok_or("invalid voice setting span")?
            .starts_with('{')
    {
        return set_voice_setting(&remove_voice_setting(text, key)?, key, rendered);
    }
    source::set_table_setting(text, settings, voice.span(), key, rendered, "enabled")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config;

    /// A 0.2.3 config with the retired `hold` still loads; the key is named for one notice.
    #[test]
    fn a_config_with_the_retired_hold_still_loads() {
        let loaded = config::parse("[jobs.q]\nkind = \"quota\"\nhold = 85\n").unwrap();
        assert_eq!(loaded.obsolete_hold(), ["jobs.q.hold"]);
        assert!(
            config::obsolete_notice("jobs.q.hold")
                .starts_with("jobs.q.hold no longer does anything")
        );
    }

    /// A write whose snapshot predates another write is refused instead of undoing it.
    #[test]
    fn a_stale_snapshot_is_refused() {
        let dir = crate::sys::fs::tests::scratch("stale-write");
        let path = dir.join("config.toml");
        let old = "[hub]\nlog_level = \"info\"\n";
        crate::sys::fs::create_atomic(&path, old.as_bytes()).unwrap();
        let stale = snapshot(&path).unwrap();
        let changed = set_rendered(old, "hub", "log_level", "\"warn\"");
        publish(&path, &snapshot(&path).unwrap(), changed.as_bytes()).unwrap();
        let refused = publish(&path, &stale, old.as_bytes()).unwrap_err();
        assert!(refused.contains("changed meanwhile"), "{refused}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), changed);
    }

    #[test]
    fn an_oversized_model_edit_preserves_the_last_readable_config() {
        let dir = crate::sys::fs::tests::scratch("config-size-limit");
        let path = dir.join("config.toml");
        let mut text = String::from("[lead]\nmodel = \"fake/a\"\n#");
        let limit = usize::try_from(FILE_MAX).unwrap();
        text.extend(std::iter::repeat_n('x', limit - text.len()));
        publish(&path, &snapshot(&path).unwrap(), text.as_bytes()).unwrap();
        let before = snapshot(&path).unwrap();

        let result = edit(&path, "", |current| {
            set_lead_model(current, "fake/ab", Thinking::Clear)
        });

        assert!(
            result.is_err(),
            "the new config exceeds the startup size limit"
        );
        assert!(
            snapshot(&path).is_ok_and(|after| after == before),
            "the old config was replaced"
        );
    }

    #[test]
    fn removing_a_worker_leaves_the_other_worker_and_settings_intact() {
        for text in [
            "[hub]\nlog_level = 'warn'\n[workers.\"box.dev\"]\ndestination = 'd@a'\nlanes = 2\n\
             [workers.other]\ndestination = 'd@b'\n",
            "workers = { 'box.dev' = { destination = 'd@a', lanes = 2 }, other = { destination = 'd@b' } }\n\
             [hub]\nlog_level = 'warn'\n",
            "workers = { 'box.dev'.destination = 'd@a', 'box.dev'.lanes = 2, other.destination = 'd@b' }\n\
             [hub]\nlog_level = 'warn'\n",
            "workers.'box.dev'.destination = 'd@a'\nworkers.'box.dev'.lanes = 2\n\
             workers.other.destination = 'd@b'\n[hub]\nlog_level = 'warn'\n",
        ] {
            let configured = config::parse(text).unwrap();
            let removed = remove_worker_section(text, "box.dev").unwrap();
            let remaining = config::parse(&removed).unwrap();
            assert_eq!(remaining.workers.len(), 1, "{removed}");
            assert_eq!(remaining.workers["other"], configured.workers["other"]);
            assert_eq!(remaining.hub.log_level, configured.hub.log_level);
            assert_eq!(remove_worker_section(&removed, "box.dev").unwrap(), removed);
        }
    }

    #[test]
    fn set_key_replaces_adds_and_keeps_the_rest() {
        let text = "# mine\n[hub]\nlog_level = \"warn\" # loud\n\n[jobs.x]\nkind = \"once\"\n";
        let out = set_key(text, "hub", "log_level", "debug");
        assert_eq!(
            out,
            "# mine\n[hub]\nlog_level = \"debug\" # loud\n\n[jobs.x]\nkind = \"once\"\n"
        );
        let out = set_key(&out, "omp", "path", "/opt/omp \"x\"");
        assert!(
            out.ends_with("[omp]\npath = \"/opt/omp \\\"x\\\"\"\n"),
            "{out}"
        );
        let out = set_key("[omp]\n# keep\n\n[hub]\n", "omp", "path", "omp");
        assert_eq!(out, "[omp]\n# keep\npath = \"omp\"\n\n[hub]\n");
    }

    #[test]
    fn appending_a_missing_table_preserves_whitespace_and_line_endings() {
        let dir = crate::sys::fs::tests::scratch("append-config");
        for (i, (before, separator, newline)) in [
            ("[hub]\r\nlog_level = 'warn'  \r\n", "\r\n", "\r\n"),
            ("[hub]\r\nlog_level = 'warn'\r\n\r\n \t\r\n\r\n", "", "\r\n"),
            (" \t\r\n\t", "\r\n", "\r\n"),
            (" \t", "\n", "\n"),
            ("[hub]\r\nlog_level = 'warn'  ", "\r\n\r\n", "\r\n"),
            ("[hub]\nlog_level = 'warn'  ", "\n\n", "\n"),
            ("# mine", "\n\n", "\n"),
            ("[hub]\nlog_level = 'warn'\n", "\n", "\n"),
            ("[hub]\nlog_level = 'warn'\n\n", "", "\n"),
            ("", "", "\n"),
        ]
        .into_iter()
        .enumerate()
        {
            let path = dir.join(format!("config-{i}.toml"));
            create_atomic(&path, before.as_bytes()).unwrap();
            edit(&path, "", |current| {
                set_lead_model(current, "fake/a", Thinking::Keep)
            })
            .unwrap();
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                format!("{before}{separator}[cataly]{newline}model = \"fake/a\"{newline}")
            );
            assert_eq!(
                set_cataly_cwd(before, "/work").unwrap(),
                format!("{before}{separator}[cataly]{newline}cwd = \"/work\"{newline}")
            );
            assert_eq!(
                set_worker_setting(before, "box", "destination", "'dev@box'").unwrap(),
                format!(
                    "{before}{separator}[workers.box]{newline}destination = 'dev@box'{newline}"
                )
            );
        }
    }

    /// A value written over several lines is replaced whole, and everything around it is kept.
    #[test]
    fn set_key_replaces_a_value_over_several_lines() {
        let text = "[discord]\nowner = \"2\"\nchannels = [\n  \"3\", # home\n  \"4\",\n]\nhome = \"3\"\n\
                    \n[hub]\nnote = \"\"\"\nfirst\nsecond\"\"\"\nlog_level = \"warn\"\n";
        let out = set_rendered(text, "discord", "channels", &string_list(&["3", "5"]));
        assert_eq!(
            out,
            "[discord]\nowner = \"2\"\nchannels = [\"3\", \"5\"]\nhome = \"3\"\n\
             \n[hub]\nnote = \"\"\"\nfirst\nsecond\"\"\"\nlog_level = \"warn\"\n"
        );
        let out = set_key(&out, "hub", "note", "one line");
        assert_eq!(
            out,
            "[discord]\nowner = \"2\"\nchannels = [\"3\", \"5\"]\nhome = \"3\"\n\
             \n[hub]\nnote = \"one line\"\nlog_level = \"warn\"\n"
        );
        // A comment after the value's last line stays; a literal string and an inline table
        // written over several lines go whole too.
        let text = "[hub]\nnote = '''\nfirst\nsecond''' # why\nt = {\n  a = 1,\n  b = 2 }\n\
                    c = [\n  1,\n] # keep\nlog_level = \"warn\"\n";
        let out = set_rendered(text, "hub", "note", "\"x\"");
        let out = set_rendered(&out, "hub", "t", "{ a = 3 }");
        let out = set_rendered(&out, "hub", "c", "[2]");
        assert_eq!(
            out,
            "[hub]\nnote = \"x\" # why\nt = { a = 3 }\nc = [2] # keep\nlog_level = \"warn\"\n"
        );
    }

    #[test]
    fn replace_single_line_value_keeps_only_its_trailing_comment() {
        let before =
            "[hub]\ncount = 1  # number\nnote = 'old#inside' # keep\nbare = 'only#value'\n";
        let updated = set_rendered(before, "hub", "count", "2");
        let updated = set_key(&updated, "hub", "note", "new");
        let updated = set_key(&updated, "hub", "bare", "plain");
        assert_eq!(
            updated,
            "[hub]\ncount = 2  # number\nnote = \"new\" # keep\nbare = \"plain\"\n"
        );
    }

    #[test]
    fn set_key_reuses_table_headers_with_comments() {
        for header in [
            "[lead] # main",
            " \t[lead]\t# main  ",
            "[lead]#main",
            "[lead]\t ",
        ] {
            for model in ["model = \"a\"\n", ""] {
                let text = format!("# mine\n{header}\n{model}\n[omp] # next\npath = \"omp\"\n");
                let out = set_key(&text, "lead", "model", "b");
                let parsed: toml::Value = toml::from_str(&out).unwrap();
                assert_eq!(
                    parsed.get("lead").unwrap().get("model").unwrap().as_str(),
                    Some("b")
                );
                assert_eq!(out.matches("[lead]").count(), 1);
                assert_eq!(
                    out,
                    format!("# mine\n{header}\nmodel = \"b\"\n\n[omp] # next\npath = \"omp\"\n")
                );
            }
        }
    }

    #[test]
    fn worker_enrollment_writes_capacity_without_creating_an_alternate_key() {
        for (text, key) in [
            (
                "[workers.\"box.dev\"]\ndestination = 'dev@box'\n\"la\\u006ees\" = 2\n",
                "lanes",
            ),
            (
                "workers.'box.dev' = { destination = 'dev@box', work = 2 }\n",
                "work",
            ),
            (
                "workers = { 'box.dev'.destination = 'dev@box', 'box.dev'.lanes = 2 }\n",
                "lanes",
            ),
            ("", "work"),
        ] {
            let text = set_worker_setting(text, "box.dev", "destination", "'dev@other'").unwrap();
            let text = set_worker_setting(&text, "box.dev", "port", "2222").unwrap();
            let text = set_worker_setting(&text, "box.dev", "work", "3").unwrap();
            let parsed = config::parse(&text).unwrap();
            let worker = &parsed.workers["box.dev"];
            assert_eq!(worker.destination, "dev@other");
            assert_eq!(worker.lanes, 3);
            assert_eq!(worker.port, 2222);
            let raw: toml::Table = toml::from_str(&text).unwrap();
            assert_eq!(raw["workers"]["box.dev"][key].as_integer(), Some(3));
        }
    }

    #[test]
    fn snapshot_refuses_a_group_readable_file_like_the_hub() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = crate::sys::fs::tests::scratch("setup-perm");
        let path = dir.join("config.toml");
        assert!(std::fs::write(&path, "[hub]\n").is_ok());
        assert!(std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).is_ok());
        let err = snapshot(&path).err().unwrap_or_default();
        assert!(err.contains("chmod go="), "{err}");
        assert!(read_private(&path, FILE_MAX).is_err());
        assert!(std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).is_ok());
        assert!(snapshot(&path).is_ok());
    }
}

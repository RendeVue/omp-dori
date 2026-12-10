//! Every parameter the hub's OMP tools offer, in one table (DESIGN 10.6; WS-02, EVR-22 to EVR-25).
//!
//! The schema a tool is registered with is generated from this table, and every operation reads its
//! input through it, so a parameter cannot be read without being declared with its JSON type. The
//! tests below prove that from the parsers: they walk the functions reachable from each tool's
//! entry, refuse a raw read of the input, and check the typed inputs and the checks against the
//! table. A derive would need a crate the hub does not have; one table with a test that proves it
//! complete is the contract.

use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

/// The tools the hub registers for an OMP session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Tool {
    /// The `cataly` tool.
    Lead,
    /// The work session's `cataly_work` tool.
    Lane,
}

/// The JSON type of a parameter, as the schema declares it.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Type {
    /// A string.
    Text,
    /// An integer.
    Int,
    /// A number, integer or not.
    Number,
    /// `true` or `false`.
    Flag,
    /// An array of strings.
    Texts,
    /// Any JSON object: the answer to a dialog, whose shape the dialog fixes.
    Open,
    /// One of these strings.
    Choice(&'static [&'static str]),
    /// An object with exactly these fields.
    Object(&'static [Prop]),
    /// An array whose items are all of this type.
    Each(&'static Type),
}

/// One field of an object parameter.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Prop {
    pub(crate) name: &'static str,
    pub(crate) ty: Type,
    pub(crate) about: &'static str,
    pub(crate) required: bool,
}

/// One parameter of one or both tools.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Param {
    name: &'static str,
    ty: Type,
    about: &'static str,
    tools: &'static [Tool],
    required: bool,
}

impl Param {
    /// The parameter's name in the input.
    pub(crate) fn name(&self) -> &'static str {
        self.name
    }

    /// The JSON type the schema declares.
    pub(crate) fn ty(&self) -> Type {
        self.ty
    }

    /// The one-line description.
    pub(crate) fn about(&self) -> &'static str {
        self.about
    }

    /// Whether the tool offers this parameter.
    pub(crate) fn offered(&self, tool: Tool) -> bool {
        self.tools.contains(&tool)
    }

    /// Whether this parameter belongs to the tool's input, offered or not.
    #[cfg(test)]
    pub(crate) fn declared_for(&self, tool: Tool) -> bool {
        self.tools.contains(&tool)
    }

    /// Whether every call must give it.
    pub(crate) fn required(&self) -> bool {
        self.required
    }

    /// The trimmed, non-empty text.
    pub(crate) fn text<'a>(&self, input: &'a Value) -> Option<&'a str> {
        input
            .get(self.name)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty())
    }

    /// A required text.
    pub(crate) fn some<'a>(&self, input: &'a Value) -> Result<&'a str, String> {
        self.text(input)
            .ok_or_else(|| format!("{} is required", self.name))
    }

    /// A required text of 1 to `max` characters; `line` also refuses line breaks.
    pub(crate) fn need<'a>(
        &self,
        input: &'a Value,
        max: usize,
        line: bool,
    ) -> Result<&'a str, String> {
        let text = self
            .text(input)
            .ok_or_else(|| format!("{} is required", self.name))?;
        if text.chars().count() > max {
            return Err(format!("{} is longer than {max} characters", self.name));
        }
        if line && text.contains('\n') {
            return Err(format!("{} must be one line", self.name));
        }
        Ok(text)
    }

    /// An integer; a number written as text counts too.
    pub(crate) fn int(&self, input: &Value) -> Option<i64> {
        input.get(self.name).and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|t| t.trim().parse().ok()))
        })
    }

    /// An integer of at least 0.
    pub(crate) fn uint(&self, input: &Value) -> Option<u64> {
        input.get(self.name).and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|t| t.trim().parse().ok()))
        })
    }

    /// A flag: absent is false.
    pub(crate) fn flag(&self, input: &Value) -> bool {
        input
            .get(self.name)
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    /// The strings of a list, in order.
    pub(crate) fn list(&self, input: &Value) -> Vec<String> {
        input
            .get(self.name)
            .and_then(Value::as_array)
            .map_or_else(Vec::new, |a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
    }

    /// The value as it came.
    pub(crate) fn raw<'a>(&self, input: &'a Value) -> Option<&'a Value> {
        input.get(self.name)
    }

    /// Writes this parameter into an input.
    pub(crate) fn set(&self, input: &mut Value, value: Value) {
        if let Some(map) = input.as_object_mut() {
            map.insert(self.name.to_string(), value);
        }
    }

    /// Removes this parameter from an input.
    pub(crate) fn clear(&self, input: &mut Value) {
        if let Some(map) = input.as_object_mut() {
            map.remove(self.name);
        }
    }

    /// Moves a legacy key to this parameter before parsing.
    pub(crate) fn rename_alias(&self, input: &mut Value, legacy: &str) -> Result<bool, String> {
        let Some(map) = input.as_object_mut() else {
            return Ok(false);
        };
        let Some(value) = map.remove(legacy) else {
            return Ok(false);
        };
        if map.contains_key(self.name) {
            return Err(format!("give only {}, not {legacy} as well", self.name));
        }
        map.insert(self.name.to_string(), value);
        Ok(true)
    }
}

/// Tool compatibility warnings go to the hub log without altering result payloads.
pub(crate) fn deprecated(old: &str, canonical: &str) {
    crate::log::warn(
        "deprecated tool input; supported for one version",
        &[("old", &old), ("use", &canonical)],
    );
}

/// Parses a tool's input into a typed input, dropping the operation name.
pub(crate) fn parse<T: DeserializeOwned>(input: &Value) -> Result<T, String> {
    let mut value = input.clone();
    if let Some(map) = value.as_object_mut() {
        map.remove(OP.name());
    }
    serde_json::from_value(value).map_err(|e| e.to_string())
}

/// `superkit.set` has one global scope: a call naming any other field is refused.
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SuperkitInput {
    pub(crate) enabled: bool,
    pub(crate) message: String,
}

/// The `checks` item: one completion signal; `kind` fixes which fields apply.
pub(crate) const CHECK_FIELDS: &[Prop] = &[
    Prop {
        name: "kind",
        ty: Type::Choice(SIGNAL_KINDS),
        about: "which signal: it fixes the fields below",
        required: true,
    },
    Prop {
        name: "argv",
        ty: Type::Texts,
        about: "the command and its arguments (no shell)",
        required: false,
    },
    Prop {
        name: "pattern",
        ty: Type::Text,
        about: "a regular expression the output must match",
        required: false,
    },
    Prop {
        name: "expected_exit",
        ty: Type::Int,
        about: "the expected exit code (default 0)",
        required: false,
    },
    Prop {
        name: "timeout",
        ty: Type::Int,
        about: "command timeout in seconds (default 30)",
        required: false,
    },
    Prop {
        name: "text",
        ty: Type::Text,
        about: "what the owner should confirm",
        required: false,
    },
];

/// The `worktree` object.
pub(crate) const WORKTREE_FIELDS: &[Prop] = &[
    Prop {
        name: "path",
        ty: Type::Text,
        about: "an absolute path",
        required: true,
    },
    Prop {
        name: "branch",
        ty: Type::Text,
        about: "the new branch",
        required: true,
    },
    Prop {
        name: "base",
        ty: Type::Text,
        about: "the commit it starts at",
        required: true,
    },
];

/// The signals a completion check may be.
pub(crate) const SIGNAL_KINDS: &[&str] = &["command", "owner"];

/// Declares the parameters: name, JSON type, description, tools, and whether it is required.
macro_rules! params {
    ($($(#[$doc:meta])* $const:ident: $key:literal, $ty:expr, $about:literal, [$($tool:ident),*], $req:literal;)*) => {
        $(
            $(#[$doc])*
            pub(crate) const $const: Param = Param {
                name: $key,
                ty: $ty,
                about: $about,
                tools: &[$(Tool::$tool),*],
                required: $req,
            };
        )*

        /// Every parameter of both tools, in declaration order.
        pub(crate) const PARAMS: &[&Param] = &[$(&$const),*];

        /// Every parameter by the name the operations call it, for the tests that walk them.
        #[cfg(test)]
        pub(crate) const BY_NAME: &[(&str, &Param)] = &[$((stringify!($const), &$const)),*];
    };
}

params! {
    /// The operation.
    OP: "op", Type::Text, "the operation", [Lead, Lane], true;
    /// Include closed, retired and inactive ones.
    ALL: "all", Type::Flag, "include closed and inactive ones", [Lead], false;
    /// A message's idempotency key.
    ID: "id", Type::Text, "work.send: a stable message ID; answer: only the occurrence ID a timer.fired event names for that message (each occurrence's follow-up posts once)", [Lead], false;
    WORKFLOW: "workflow", Type::Choice(crate::host::Workflow::NAMES), "work.open or work.send: one managed Superkit workflow for authorized work; omit for ordinary messages", [Lead], false;
    /// An inbox entry's number.
    INDEX: "index", Type::Int, "inbox.confirm: the entry's number as op inbox lists it", [Lead], false;
    /// A voice reply's subject.
    TITLE: "title", Type::Text, "voice.reply: the subject", [Lead], false;
    /// The work session's existing thread.
    THREAD: "thread", Type::Text, "the work session's thread", [Lead], false;
    /// The text of the operation.
    TEXT: "text", Type::Text, "the report or answer text; timer.set: the note handed back when it fires", [Lead, Lane], false;
    /// Another room to answer in.
    ROOM: "room", Type::Text, "answer: another room to post the answer in; relay.recover: the held room as <relay>:<id>; phone.call: where you asked the question", [Lead], false;
    /// Files posted as Discord attachments.
    ATTACH: "attach", Type::Texts, "files to show as Discord attachments (images inline): at most 10, 24 MiB together; relative to your working directory", [Lead, Lane], false;
    /// A message ID.
    MESSAGE: "message", Type::Text, "the owner's message as received (discord:<room>/<message>), or the announcing message ID", [Lead], false;
    FOLLOW_UP: "follow_up", Type::Text, "hub.restart: the one check or report the owner asked for after restart", [Lead], false;
    /// Why.
    REASON: "reason", Type::Text, "why; phone.call with urgent: what is lost by waiting", [Lead], false;
    /// A job, integration or worker name.
    NAME: "name", Type::Text, "a name: the job's, the timer's, the integration's, the worker's or (persona.set) Cataly's own", [Lead], false;
    /// When a one-shot timer fires.
    AT: "at", Type::Text, "timer.set: an instant with its offset (2026-12-06T09:00:00+09:00) or a delay from now (20m, 1h30m, 2d)", [Lead], false;
    /// A repeating timer's schedule.
    CRON: "cron", Type::Text, "timer.set: five-field cron expression of a repeating timer; with zone", [Lead], false;
    /// The time zone of a cron timer.
    ZONE: "zone", Type::Text, "timer.set: the IANA time zone of cron, such as Asia/Seoul; phone.setup: the zone of the call hours; phone.call: the zone of the person called when abroad", [Lead], false;
    /// A job's command.
    ARGV: "argv", Type::Texts, "the command and its arguments, run without a shell", [Lead], false;
    /// A line filter.
    FILTER: "filter", Type::Text, "regular expression an output line must match", [Lead], false;
    /// Restarts allowed.
    RESTARTS: "restarts", Type::Int, "restarts allowed, 0 to 100 (default 5)", [Lead], false;
    /// The first restart delay.
    DELAY: "delay", Type::Int, "first restart delay in seconds (default 10)", [Lead], false;
    /// The quiet time before an alert.
    SILENCE: "silence", Type::Int, "alert after this many quiet minutes", [Lead], false;
    /// A quiet job.
    LOW: "low", Type::Flag, "matches wait for the next wake", [Lead], false;
    /// Where the digest starts.
    SINCE: "since", Type::Text, "ISO instant the digest starts at", [Lead], false;
    /// The work session's key.
    KEY: "key", Type::Text, "the work session's key", [Lead], false;
    /// The request, from callers before 0.2.11.
    REQUEST: "request", Type::Text, "deprecated for one version: give origin instead", [Lead], false;
    /// A request file, from callers before 0.2.11.
    REQUEST_FILE: "request_file", Type::Text, "deprecated for one version: give origin instead", [Lead], false;
    /// The completion signals.
    CHECKS: "checks", Type::Each(&Type::Object(CHECK_FIELDS)), "the completion signals: a non-empty list", [Lead], false;
    /// Where the work session starts from.
    THREAD_FROM: "thread_from", Type::Text, "discord:<room>/<message>: the message the work session starts from", [Lead], false;
    /// The first line in a new thread.
    KICKOFF: "kickoff", Type::Text, "one line posted first in the new thread; with thread_from", [Lead], false;
    /// The working directory.
    CWD: "cwd", Type::Text, "the working directory", [Lead], false;
    /// The model.
    MODEL: "model", Type::Text, "the model, such as provider/name", [Lead], false;
    /// The owner's message a work session comes from; its words start the session.
    ORIGIN: "origin", Type::Text, "the owner's Discord, Telegram or Slack message the work comes from: his words start the session", [Lead], false;
    /// A read-only work session.
    LOOK_ONLY: "look_only", Type::Flag, "read only: no edits and no pushes", [Lead], false;
    /// A worktree.
    WORKTREE: "worktree", Type::Object(WORKTREE_FIELDS), "a worktree the session works in", [Lead], false;
    /// A worker.
    WORKER: "worker", Type::Text, "a configured worker from work.workers, only on evidence", [Lead], false;
    /// An empty workspace on a named worker.
    WORKSPACE: "workspace", Type::Choice(&["empty"]), "empty starts in a worker directory without a Git checkout; give worker and omit cwd and worktree", [Lead], false;
    /// How long a queued launch waits.
    EXPIRES_HOURS: "expires_hours", Type::Number, "a queued launch expires after this many hours", [Lead], false;
    /// The request ID.
    REQUEST_ID: "request_id", Type::Text, "a request ID: one open per ID", [Lead], false;
    /// One of Cataly's own tool calls.
    CALL: "call", Type::Text, "call.result: the tool call ID of your own call the tool gave up waiting for", [Lead], false;
    /// A repository.
    REPO: "repo", Type::Text, "the repository, as owner/name; worker.add: its origins, comma-separated", [Lead], false;
    /// A pull request.
    PR: "pr", Type::Text, "the pull request, as owner/name#N", [Lead], false;
    /// A close note.
    NOTE: "note", Type::Text, "a note: for work.open one line after the owner's words", [Lead], false;
    /// A work session's revision.
    REVISION: "revision", Type::Text, "opened:length, the revision the caller saw", [Lead], false;
    /// Steering a message.
    STEER: "steer", Type::Flag, "steer the work session now instead of queueing the message", [Lead], false;
    /// How many lines to read.
    COUNT: "count", Type::Int, "how many lines to read", [Lead], false;
    /// A dialog.
    DIALOG: "dialog", Type::Text, "the dialog ID", [Lead], false;
    /// The answer to a dialog.
    ANSWER: "answer", Type::Open, "the answer, in the shape the dialog asks for", [Lead], false;
    /// A submission's evidence.
    EVIDENCE: "evidence", Type::Text, "what shows it (a link or path), and what you did not check", [Lead, Lane], false;
    /// A worktree path.
    PATH: "path", Type::Text, "a worktree path", [Lane], false;
    /// Who the work session needs a reply from.
    NEEDS: "needs", Type::Choice(&["owner", "cataly", "lead"]), "who needs to respond: owner or cataly (lead is deprecated)", [Lane], false;
    /// A voice request ID.
    VOICE: "voice", Type::Text, "voice.reply: the ID in [voice request <id>]", [Lead], false;
    /// A worker's address.
    HOST: "host", Type::Text, "worker.add: user@host[:port]", [Lead], false;
    /// A worker's host key.
    HOST_KEY: "host_key", Type::Text, "worker.add: the SHA256:… fingerprint `worker init` printed there", [Lead], false;
    /// A worker's work-session count.
    WORK: "work", Type::Int, "worker.add: work sessions it runs at once, 1 to 8", [Lead], false;
    /// Resolve the worker through Tailscale.
    TAILSCALE: "tailscale", Type::Flag, "worker.add: resolve the host with tailscale ip", [Lead], false;
    /// A phone call's question.
    QUESTION: "question", Type::Text, "phone.call: the question and the few facts Cataly needs on the phone", [Lead], false;
    /// Someone else's number, for a call on the owner's request.
    NUMBER: "number", Type::Text, "phone.call: someone else's number, matching the cited owner's APPROVE PHONE message and exact purpose in question", [Lead], false;
    /// A phone call's options.
    OPTIONS: "options", Type::Texts, "phone.call: numbered options such as \"1 ship now\", at most 9", [Lead], false;
    /// An urgent call in avoid hours.
    URGENT: "urgent", Type::Flag, "phone.call: truly urgent; needs reason (what is lost by waiting)", [Lead], false;
    /// The phone carrier.
    PROVIDER: "provider", Type::Text, "phone.setup: the carrier, twilio or koreaaitel (한국AI통신, Korean 070 numbers)", [Lead], false;
    /// 한국AI통신's account ID.
    ACCOUNT_ID: "account_id", Type::Text, "phone.setup: the 한국AI통신 Account ID (console, Developer, API keys)", [Lead], false;
    /// 한국AI통신's API key.
    API_KEY: "api_key", Type::Text, "phone.setup: the 한국AI통신 API key", [Lead], false;
    /// Twilio's account SID.
    ACCOUNT_SID: "account_sid", Type::Text, "phone.setup: the Twilio Account SID (AC…)", [Lead], false;
    /// Twilio's auth token.
    AUTH_TOKEN: "auth_token", Type::Text, "phone.setup: the Twilio Auth Token", [Lead], false;
    /// The `OpenAI` key of phone calls.
    OPENAI_KEY: "openai_key", Type::Text, "phone.setup: the OpenAI API key (sk-…)", [Lead], false;
    /// The owner's phone.
    TO: "to", Type::Text, "phone.setup: the owner's phone number with its country code", [Lead], false;
    /// The Twilio number.
    FROM: "from", Type::Text, "phone.setup: the carrier number Cataly calls from (Twilio number or 한국AI통신 070)", [Lead], false;
    /// Hours Cataly may call.
    CALL_HOURS: "call_hours", Type::Texts, "phone.setup: windows Cataly may call, such as \"mon-fri 09:00-21:00\"", [Lead], false;
    /// Hours to avoid.
    AVOID_HOURS: "avoid_hours", Type::Texts, "phone.setup: windows only for truly urgent calls", [Lead], false;
    /// Hours never to call.
    NEVER_HOURS: "never_hours", Type::Texts, "phone.setup: windows Cataly never calls", [Lead], false;
    /// How long a question waits before the call.
    ESCALATE_AFTER: "escalate_after", Type::Text, "phone.setup: how long a channel question waits before the call (30m, 1h, 0s)", [Lead], false;
    /// When to call.
    CALL_FOR: "call_for", Type::Texts, "phone.setup: the owner's own lines for when to call", [Lead], false;
    /// When never to call.
    SKIP_FOR: "skip_for", Type::Texts, "phone.setup: the owner's own lines for what never makes a call", [Lead], false;
    /// Phone on or off.
    ENABLED: "enabled", Type::Flag, "phone.setup: turn phone calls on or off", [Lead], false;
    INBOUND: "inbound", Type::Flag, "phone.setup: 한국AI통신 only: keep the number's line and answer the owner's calls to Cataly", [Lead], false;
    /// A saved reset.
    RESET: "reset", Type::Text, "omp.reset: the saved reset to spend, <provider>/<credential id> as listed", [Lead], false;
    /// The explicit requested setting for Superkit.
    ENABLED: "enabled", Type::Flag, "superkit.set: true to load managed Superkit, false to omit it from future Cataly-hosted OMP starts", [Lead], false;
}

/// The `parameters` object of one tool's schema.
pub(crate) fn parameters(tool: Tool) -> Value {
    let mut properties = Map::new();
    let mut required = Vec::new();
    for p in PARAMS.iter().copied().filter(|p| p.offered(tool)) {
        properties.insert(p.name().to_string(), schema(&p.ty(), p.about()));
        if p.required() {
            required.push(p.name());
        }
    }
    json!({ "type": "object", "properties": properties, "required": required })
}

/// The JSON Schema of one type.
fn schema(ty: &Type, about: &str) -> Value {
    let mut node = match ty {
        Type::Text => json!({ "type": "string" }),
        Type::Int => json!({ "type": "integer" }),
        Type::Number => json!({ "type": "number" }),
        Type::Flag => json!({ "type": "boolean" }),
        Type::Texts => json!({ "type": "array", "items": { "type": "string" } }),
        Type::Open => json!({ "type": "object" }),
        Type::Choice(choices) => json!({ "type": "string", "enum": choices }),
        Type::Object(fields) => object(fields),
        Type::Each(inner) => json!({ "type": "array", "items": schema(inner, "") }),
    };
    if let Value::Object(map) = &mut node {
        map.insert("description".to_string(), json!(about));
    }
    node
}

/// The JSON Schema of an object with exactly these fields.
fn object(fields: &[Prop]) -> Value {
    let mut properties = Map::new();
    let mut required = Vec::new();
    for f in fields {
        properties.insert(f.name.to_string(), schema(&f.ty, f.about));
        if f.required {
            required.push(f.name);
        }
    }
    json!({ "type": "object", "properties": properties, "required": required })
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use super::*;

    /// The files whose functions read a tool's input.
    const OP_FILES: &[&str] = &[
        "src/hub/tool.rs",
        "src/hub/owner.rs",
        "src/hub/persona.rs",
        "src/hub/phone.rs",
        "src/hub/streams.rs",
        "src/hub/timers.rs",
        "src/hub/updater.rs",
        "src/lanes/board.rs",
        "src/lanes/mod.rs",
        "src/lanes/oversight.rs",
        "src/lanes/queue.rs",
        "src/lanes/remote.rs",
    ];

    /// The functions each tool's input enters through.
    fn entries(tool: Tool) -> Vec<(&'static str, &'static str)> {
        match tool {
            Tool::Lead => vec![
                ("src/hub/tool.rs", "call"),
                ("src/hub/streams.rs", "start"),
                ("src/hub/timers.rs", "set"),
                // The hub delegates lane operations across a receiver boundary.
                ("src/lanes/mod.rs", "call"),
            ],
            Tool::Lane => vec![("src/lanes/mod.rs", "lane_call")],
        }
    }

    /// One function of the operation files.
    struct Func {
        file: &'static str,
        name: String,
        body: String,
        takes_input: bool,
    }

    impl Func {
        fn key(&self) -> (&'static str, String) {
            (self.file, self.name.clone())
        }
    }

    /// What one tool's operations read, found in their own source.
    #[derive(Default)]
    struct Reads {
        /// Parameter identifier to the accessors used on it.
        params: BTreeMap<String, BTreeSet<String>>,
        /// The typed inputs parsed.
        parsed: BTreeSet<String>,
    }

    fn chars(source: &str) -> Vec<char> {
        source.chars().collect()
    }

    /// A source with comments, string bodies and character literals blanked out.
    fn strip(source: &str) -> String {
        let c = chars(source);
        let mut out = String::with_capacity(source.len());
        let mut i = 0;
        while i < c.len() {
            if c[i] == '/' && c.get(i + 1) == Some(&'/') {
                while i < c.len() && c[i] != '\n' {
                    i += 1;
                }
            } else if c[i] == '/' && c.get(i + 1) == Some(&'*') {
                i += 2;
                while i + 1 < c.len() && !(c[i] == '*' && c[i + 1] == '/') {
                    i += 1;
                }
                i = (i + 2).min(c.len());
            } else if c[i] == '"' {
                out.push('"');
                i += 1;
                while i < c.len() && c[i] != '"' {
                    i += if c[i] == '\\' { 2 } else { 1 };
                }
                out.push('"');
                i += 1;
            } else if c[i] == '\'' && is_char_literal(&c, i) {
                i += 1;
                while i < c.len() && c[i] != '\'' {
                    i += if c[i] == '\\' { 2 } else { 1 };
                }
                out.push_str("' '");
                i += 1;
            } else {
                out.push(c[i]);
                i += 1;
            }
        }
        out
    }

    fn is_char_literal(c: &[char], i: usize) -> bool {
        matches!(
            (c.get(i + 1), c.get(i + 2), c.get(i + 3)),
            (_, Some('\''), _) | (Some('\\'), _, Some('\''))
        )
    }

    /// The body of the block that opens at `open`, without its braces.
    fn block(c: &[char], open: usize) -> String {
        let mut depth = 0;
        let mut out = String::new();
        for (n, ch) in c.iter().enumerate().skip(open) {
            if *ch == '{' {
                depth += 1;
            } else if *ch == '}' {
                depth -= 1;
                if depth == 0 {
                    return out;
                }
            }
            if n > open {
                out.push(*ch);
            }
        }
        out
    }

    fn functions(file: &'static str, source: &str) -> Vec<Func> {
        let c = chars(source);
        let mut out = Vec::new();
        let mut i = 0;
        while i + 2 < c.len() {
            if c[i] == 'f' && c[i + 1] == 'n' && c[i + 2].is_whitespace() {
                let mut j = i + 2;
                while j < c.len() && c[j].is_whitespace() {
                    j += 1;
                }
                let start = j;
                while j < c.len() && (c[j].is_alphanumeric() || c[j] == '_') {
                    j += 1;
                }
                let name: String = c[start..j].iter().collect();
                let mut open = j;
                while open < c.len() && c[open] != '{' {
                    open += 1;
                }
                if !name.is_empty() && open < c.len() {
                    let sig: String = c[j..open].iter().collect();
                    out.push(Func {
                        file,
                        name,
                        body: block(&c, open),
                        takes_input: sig.contains("input:"),
                    });
                }
                i = j;
            } else {
                i += 1;
            }
        }
        out
    }

    fn sources() -> Vec<(&'static str, String)> {
        OP_FILES
            .iter()
            .map(|file| {
                let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(file);
                let source = std::fs::read_to_string(&path)
                    .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
                let source = match source.find("#[cfg(test)]") {
                    Some(at) => &source[..at],
                    None => &source[..],
                };
                (*file, strip(source))
            })
            .collect()
    }

    fn is_ident(c: char) -> bool {
        c.is_alphanumeric() || c == '_'
    }

    /// The identifier that ends at `end` (exclusive).
    fn word_before(c: &[char], end: usize) -> String {
        let mut start = end;
        while start > 0 && (is_ident(c[start - 1]) || c[start - 1] == ':') {
            start -= 1;
        }
        c[start..end].iter().collect()
    }

    /// The call whose argument list holds the token at `at`, as its callee.
    fn callee(c: &[char], at: usize) -> Option<String> {
        let mut depth = 0;
        let mut i = at;
        while i > 0 {
            i -= 1;
            match c[i] {
                ')' => depth += 1,
                '(' if depth == 0 => {
                    let mut end = i;
                    while end > 0 && c[end - 1].is_whitespace() {
                        end -= 1;
                    }
                    // A turbofish (`parse::<T>`) names the function before it.
                    if end > 0 && c[end - 1] == '>' {
                        let mut depth = 0;
                        while end > 0 {
                            end -= 1;
                            match c[end] {
                                '>' => depth += 1,
                                '<' => {
                                    depth -= 1;
                                    if depth == 0 {
                                        break;
                                    }
                                }
                                _ => {}
                            }
                        }
                        while end > 0 && c[end - 1].is_whitespace() {
                            end -= 1;
                        }
                    }
                    // A method's arguments are not another function's input.
                    let mut start = end;
                    while start > 0 && (is_ident(c[start - 1]) || c[start - 1] == ':') {
                        start -= 1;
                    }
                    if start > 0 && c[start - 1] == '.' {
                        // `self.open(input)` is this type's own function, not a method elsewhere.
                        let receiver = word_before(c, start - 1);
                        if !matches!(receiver.as_str(), "self" | "Self") {
                            return None;
                        }
                    }
                    return Some(word_before(c, end));
                }
                '(' => depth -= 1,
                _ => {}
            }
        }
        None
    }

    /// The input tokens of one body: every parameter read and every parsed type.
    #[allow(clippy::too_many_lines, clippy::many_single_char_names)]
    fn scan(file: &str, body: &str, reads: &mut Reads) -> Vec<String> {
        let c = chars(body);
        let mut calls = Vec::new();
        let mut i = 0;
        while i < c.len() {
            if c[i] == 'p'
                && (i == 0 || !is_ident(c[i - 1]))
                && c.get(i + 1) == Some(&':')
                && c.get(i + 2) == Some(&':')
            {
                let after = i + 3;
                let mut j = after;
                while j < c.len() && is_ident(c[j]) {
                    j += 1;
                }
                let ident: String = c[after..j].iter().collect();
                if ident == "parse" {
                    let mut k = j;
                    let rest: String = c[k..].iter().take(40).collect();
                    if let Some(start) = rest.find("::<") {
                        let tail = &rest[start + 3..];
                        if let Some(end) = tail.find('>') {
                            reads.parsed.insert(tail[..end].to_string());
                            k += start + 3 + end;
                        }
                    }
                    i = k;
                    continue;
                }
                // A table reference is a constant; anything else after `p::` is not one.
                if ident.is_empty()
                    || ident == "Param"
                    || !ident.chars().all(|ch| ch.is_ascii_uppercase() || ch == '_')
                {
                    i = j;
                    continue;
                }
                let mut k = j;
                while k < c.len() && c[k].is_whitespace() {
                    k += 1;
                }
                let mut method = String::new();
                if c.get(k) == Some(&'.') {
                    let mut m = k + 1;
                    while m < c.len() && is_ident(c[m]) {
                        m += 1;
                    }
                    method = c[k + 1..m].iter().collect();
                    k = m;
                    // The arguments of an accessor hold nothing else to read.
                    while k < c.len() && c[k].is_whitespace() {
                        k += 1;
                    }
                    if c.get(k) == Some(&'(') {
                        let mut depth = 0;
                        while k < c.len() {
                            if c[k] == '(' {
                                depth += 1;
                            } else if c[k] == ')' {
                                depth -= 1;
                                if depth == 0 {
                                    k += 1;
                                    break;
                                }
                            }
                            k += 1;
                        }
                    }
                }
                reads.params.entry(ident).or_default().insert(method);
                i = k;
                continue;
            }
            if is_ident(c[i]) && (i == 0 || !is_ident(c[i - 1])) {
                let mut j = i;
                while j < c.len() && is_ident(c[j]) {
                    j += 1;
                }
                let word: String = c[i..j].iter().collect();
                if word.starts_with("input") {
                    let mut k = j;
                    while k < c.len() && c[k].is_whitespace() {
                        k += 1;
                    }
                    if c.get(k) == Some(&'.') {
                        let mut m = k + 1;
                        while m < c.len() && is_ident(c[m]) {
                            m += 1;
                        }
                        let method: String = c[k + 1..m].iter().collect();
                        assert!(
                            !matches!(method.as_str(), "get" | "remove" | "pointer"),
                            "{file}: `{word}.{method}` reads the input around the table; \
                             use a parameter"
                        );
                        i = m;
                        continue;
                    }
                    match callee(&c, i) {
                        None => {
                            i = j;
                            continue;
                        }
                        Some(callee) => {
                            let last = callee.rsplit(['.', ':']).next().unwrap_or(&callee);
                            let allowed = callee.starts_with("p::")
                                || matches!(
                                    last,
                                    "Ok" | "Some"
                                        | "Err"
                                        | "json"
                                        | "format"
                                        | "write"
                                        | "writeln"
                                        | "parse"
                                );
                            if !allowed {
                                calls.push(last.to_string());
                            }
                        }
                    }
                }
                i = j;
                continue;
            }
            i += 1;
        }
        calls
    }

    /// What one tool's operations read, walking from its entry points.
    fn reads_of(tool: Tool) -> Reads {
        let index: Vec<Func> = sources()
            .iter()
            .flat_map(|(file, source)| functions(file, source))
            .collect();
        let mut reads = Reads::default();
        let mut queue: Vec<(&'static str, String)> = entries(tool)
            .into_iter()
            .map(|(f, n)| (f, n.to_string()))
            .collect();
        let mut seen: BTreeSet<(&'static str, String)> = queue.iter().cloned().collect();
        while let Some(key) = queue.pop() {
            let Some(found) = index.iter().find(|f| f.key() == key) else {
                panic!("{tool:?}: no function {} in {}", key.1, key.0);
            };
            for callee in scan(found.file, &found.body, &mut reads) {
                let candidates: Vec<&Func> = index
                    .iter()
                    .filter(|f| f.name == callee && f.takes_input)
                    .collect();
                assert!(
                    !candidates.is_empty(),
                    "{}: `{callee}` receives the input, but no function named {callee} in the \
                     operation files takes one; the scan cannot follow it",
                    found.file
                );
                for candidate in candidates {
                    if seen.insert(candidate.key()) {
                        queue.push(candidate.key());
                    }
                }
            }
        }
        reads
    }

    /// The parameter with this JSON name.
    fn by_name(name: &str) -> &'static Param {
        PARAMS
            .iter()
            .copied()
            .find(|p| p.name() == name)
            .unwrap_or_else(|| panic!("`{name}` is not a parameter of the table"))
    }

    fn param(ident: &str) -> &'static Param {
        BY_NAME.iter().find(|(name, _)| *name == ident).map_or_else(
            || panic!("`p::{ident}` is not a parameter of the table; declare it in params!"),
            |(_, p)| *p,
        )
    }

    /// The JSON types each accessor reads.
    fn accessor_types(method: &str) -> &'static [Type] {
        match method {
            "text" | "some" | "need" => &[Type::Text, Type::Choice(&[])],
            "int" | "uint" => &[Type::Int],
            "flag" => &[Type::Flag],
            "list" => &[Type::Texts],
            _ => &[],
        }
    }

    /// The typed inputs a tool parses, by name, as fields and their declared types.
    fn typed_inputs(tool: Tool, reads: &Reads) -> BTreeMap<String, Vec<(String, Type)>> {
        let mut out = BTreeMap::new();
        for name in &reads.parsed {
            let fields = match name.as_str() {
                "OpenInput" => {
                    let fields = serde_fields::<crate::lanes::record::OpenInput>("OpenInput");
                    fields
                        .iter()
                        .map(|f| (f.clone(), param_for(tool, f).ty()))
                        .collect()
                }
                "ReportInput" => {
                    let fields = serde_fields::<crate::lanes::evidence::ReportInput>("ReportInput");
                    fields
                        .iter()
                        .map(|f| (f.clone(), param_for(tool, f).ty()))
                        .collect()
                }
                "SuperkitInput" => serde_fields::<SuperkitInput>("SuperkitInput")
                    .into_iter()
                    .map(|field| {
                        let ty = param_for(tool, &field).ty();
                        (field, ty)
                    })
                    .collect(),
                other => panic!(
                    "{other} is parsed from a tool input but the test does not know its fields; \
                     add it to parsed_types()"
                ),
            };
            out.insert(name.clone(), fields);
        }
        out
    }

    fn param_for(tool: Tool, field: &str) -> &'static Param {
        PARAMS
            .iter()
            .copied()
            .find(|p| p.name() == field)
            .unwrap_or_else(|| panic!("{tool:?}: field `{field}` is not a parameter"))
    }

    /// The field names of a `Deserialize` struct, from serde's own refusal of an unknown one.
    fn serde_fields<T: DeserializeOwned + std::fmt::Debug>(what: &str) -> Vec<String> {
        let refused = serde_json::from_str::<T>(r#"{"__probe__": 1}"#);
        let err = match refused {
            Ok(v) => panic!("{what} accepted an unknown field: {v:?}"),
            Err(e) => e.to_string(),
        };
        names_after("expected ", &err)
    }

    /// The backticked names after `marker` in a serde error.
    fn names_after(marker: &str, err: &str) -> Vec<String> {
        let tail = match err.find(marker) {
            Some(at) => &err[at + marker.len()..],
            None => panic!("{err}: no `{marker}`"),
        };
        tail.split('`')
            .skip(1)
            .step_by(2)
            .map(str::to_string)
            .collect()
    }
    /// A value of one declared type.
    fn sample(ty: &Type) -> Value {
        match ty {
            Type::Text => json!("x"),
            Type::Int => json!(1),
            Type::Number => json!(1.5),
            Type::Flag => json!(true),
            Type::Texts => json!(["x"]),
            Type::Open => json!({"value": "x"}),
            Type::Choice(list) => json!(list[0]),
            Type::Object(fields) => {
                let mut map = Map::new();
                for f in *fields {
                    map.insert(f.name.to_string(), sample(&f.ty));
                }
                Value::Object(map)
            }
            Type::Each(inner) => json!([sample(inner)]),
        }
    }

    /// The schema properties one tool is registered with.
    fn properties(tool: Tool) -> Map<String, Value> {
        let parameters = parameters(tool);
        parameters["properties"]
            .as_object()
            .cloned()
            .unwrap_or_else(|| panic!("{tool:?}: no properties"))
    }

    /// Every parameter an operation reads is declared for its tool, with the type it reads.
    #[test]
    fn the_operations_read_only_declared_parameters() {
        for tool in [Tool::Lead, Tool::Lane] {
            let reads = reads_of(tool);
            for (ident, methods) in &reads.params {
                let declared = param(ident);
                assert!(
                    declared.declared_for(tool),
                    "{tool:?}: `p::{ident}` is read, but the parameter is not declared for {tool:?}"
                );
                for method in methods {
                    let allowed = accessor_types(method);
                    if allowed.is_empty() {
                        continue;
                    }
                    assert!(
                        allowed.iter().any(|t| accepts(&declared.ty(), t)),
                        "{tool:?}: `p::{ident}.{method}` reads a {:?}, but the schema declares it {:?}",
                        declared.ty(),
                        allowed
                    );
                }
            }
            let parsed = typed_inputs(tool, &reads);
            for (name, fields) in &parsed {
                for (field, ty) in fields {
                    let declared = param_for(tool, field);
                    assert!(
                        declared.declared_for(tool),
                        "{tool:?}: {name}.{field} is parsed, but the parameter is not declared \
                         for {tool:?}"
                    );
                    assert!(
                        same_type(&declared.ty(), ty),
                        "{tool:?}: {name}.{field} is declared {:?}",
                        declared.ty()
                    );
                }
            }
        }
    }

    /// Whether a value of the declared type is what the accessor reads.
    fn accepts(declared: &Type, read: &Type) -> bool {
        match (declared, read) {
            (Type::Choice(_), Type::Text) => true,
            (declared, read) => same_type(declared, read),
        }
    }

    fn same_type(a: &Type, b: &Type) -> bool {
        match (a, b) {
            (Type::Choice(x), Type::Choice(y)) => x == y,
            (Type::Object(x), Type::Object(y)) => {
                x.len() == y.len()
                    && x.iter().zip(*y).all(|(a, b)| {
                        a.name == b.name && a.required == b.required && same_type(&a.ty, &b.ty)
                    })
            }
            (Type::Each(x), Type::Each(y)) => same_type(x, y),
            (a, b) => std::mem::discriminant(a) == std::mem::discriminant(b),
        }
    }

    /// Nothing is declared for a tool that its operations do not read, and nothing it reads is
    /// left out of the schema the model sees.
    #[test]
    fn the_schema_is_exactly_what_the_operations_read() {
        for tool in [Tool::Lead, Tool::Lane] {
            let reads = reads_of(tool);
            let parsed = typed_inputs(tool, &reads);
            let mut used: BTreeSet<&str> = reads
                .params
                .keys()
                .map(|ident| param(ident).name())
                .collect();
            for fields in parsed.values() {
                for (field, _) in fields {
                    used.insert(field.as_str());
                }
            }
            let offered = properties(tool);
            for name in offered.keys() {
                assert!(
                    used.contains(name.as_str()),
                    "{tool:?}: the schema offers `{name}`, which no operation reads"
                );
            }
            for ident in &used {
                let p = by_name(ident);
                assert!(
                    offered.contains_key(p.name()),
                    "{tool:?}: `p::{ident}` (`{}`) is read, but the schema does not offer it",
                    p.name()
                );
            }
            let offered_used = used.len();
            assert_eq!(
                offered.len(),
                offered_used,
                "{tool:?}: the schema and the reads differ"
            );
        }
    }

    /// Every parameter name is unique, and `op` is the one every call must give.
    #[test]
    fn the_table_has_no_duplicates_and_one_required_parameter() {
        let mut seen = BTreeSet::new();
        for (ident, p) in BY_NAME {
            assert!(
                seen.insert(p.name()),
                "`{ident}` repeats the name {}",
                p.name()
            );
        }
        let required: Vec<&str> = PARAMS
            .iter()
            .filter(|p| p.required())
            .map(|p| p.name())
            .collect();
        assert_eq!(required, ["op"]);
    }

    /// The typed inputs deserialize from what the schema declares, field for field.
    #[test]
    fn the_typed_inputs_match_the_table() {
        let open = serde_fields::<crate::lanes::record::OpenInput>("OpenInput");
        check_struct::<crate::lanes::record::OpenInput>("OpenInput", &open, &|f| {
            param_for(Tool::Lead, f).ty()
        });
        let report = serde_fields::<crate::lanes::evidence::ReportInput>("ReportInput");
        check_struct::<crate::lanes::evidence::ReportInput>("ReportInput", &report, &|f| {
            param_for(Tool::Lane, f).ty()
        });
        let superkit = serde_fields::<SuperkitInput>("SuperkitInput");
        check_struct::<SuperkitInput>("SuperkitInput", &superkit, &|f| {
            param_for(Tool::Lead, f).ty()
        });
        let worktree = serde_fields::<crate::lanes::record::Worktree>("Worktree");
        check_props("Worktree", &worktree, WORKTREE_FIELDS);
    }

    /// One struct's fields are exactly the declared ones, and it accepts a sample of each type.
    fn check_struct<T: DeserializeOwned + std::fmt::Debug>(
        what: &str,
        fields: &[String],
        declared: &dyn Fn(&str) -> Type,
    ) {
        let mut map = Map::new();
        for field in fields {
            map.insert(field.clone(), sample(&declared(field)));
        }
        let value = Value::Object(map);
        match serde_json::from_value::<T>(value.clone()) {
            Ok(_) => {}
            Err(e) => panic!("{what} refuses what the schema declares: {e}: {value}"),
        }
    }

    /// An object parameter's fields are exactly its struct's, with the declared types.
    fn check_props(what: &str, fields: &[String], props: &[Prop]) {
        let declared: Vec<&str> = props.iter().map(|p| p.name).collect();
        for field in fields {
            assert!(
                declared.contains(&field.as_str()),
                "{what}: field `{field}` is not declared"
            );
        }
        for prop in props {
            assert!(
                fields.iter().any(|f| f == prop.name),
                "{what}: `{}` is declared but the struct has no such field",
                prop.name
            );
        }
    }

    /// The checks offered by the tools match exactly what a new lane accepts.
    #[test]
    fn the_checks_match_the_signals() {
        use crate::lanes::checks::Signal;
        let tags = names_after(
            "expected ",
            &serde_json::from_value::<Signal>(json!({ "kind": "__probe__" }))
                .err()
                .map_or_else(
                    || panic!("a signal accepted an unknown kind"),
                    |e| e.to_string(),
                ),
        );
        assert_eq!(tags, SIGNAL_KINDS, "the kinds the schema offers");
        let kind = CHECK_FIELDS
            .iter()
            .find(|p| p.name == "kind")
            .map_or_else(|| panic!("the checks item has no kind"), |p| p.ty);
        assert!(same_type(&kind, &Type::Choice(SIGNAL_KINDS)));
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        for tag in &tags {
            let probe = json!({ "kind": tag, "__probe__": 1 });
            let err = match serde_json::from_value::<Signal>(probe) {
                Ok(_) => panic!("signal {tag} accepted an unknown field"),
                Err(e) => e.to_string(),
            };
            let fields = names_after("expected ", &err);
            assert!(!fields.is_empty(), "{tag}: {err}");
            let mut map = Map::new();
            map.insert("kind".to_string(), json!(tag));
            for field in &fields {
                let prop = CHECK_FIELDS
                    .iter()
                    .find(|p| p.name == field)
                    .unwrap_or_else(|| panic!("check `{field}` of {tag} is not declared"));
                map.insert(field.clone(), sample(&prop.ty));
                seen.insert(prop.name);
            }
            let value = Value::Object(map);
            match serde_json::from_value::<Signal>(value.clone()) {
                Ok(_) => {}
                Err(e) => panic!("{tag} refuses what the schema declares: {e}: {value}"),
            }
        }
        for prop in CHECK_FIELDS {
            assert!(
                prop.name == "kind" || seen.contains(prop.name),
                "the check `{}` is declared but no signal reads it",
                prop.name
            );
        }
    }
}

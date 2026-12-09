//! Selection and live readback for OMP models. The bridge reports the exact catalog and active
//! identities as OMP exposes them. The host interprets selectors and verifies readback.

use serde_json::{Map, Value, json};

use super::dialogs::same_model;
use crate::config::Language;

/// The legacy bridge sends its own classification. Version 2 sends OMP's underlying facts.
pub(crate) const VERSION: u64 = 1;
pub(super) const FACTS_VERSION: u64 = 2;

pub(crate) fn model_version(hello: &Value) -> Option<u64> {
    let version = hello
        .get("model_resolution_version")
        .and_then(Value::as_u64)?;
    matches!(version, VERSION | FACTS_VERSION).then_some(version)
}

const MISMATCH: &str = "model mismatch";
const UNVERIFIED: &str = "model unverified";

#[derive(Clone, Copy)]
pub(crate) enum Selection<'a> {
    Resolve {
        selector: &'a str,
        thinking: Option<&'a str>,
    },
    Change {
        selector: &'a str,
        exact: bool,
    },
}

impl Selection<'_> {
    pub(crate) fn resolve_fields(self) -> Map<String, Value> {
        match self {
            Self::Resolve { selector, thinking } => Map::from_iter([
                ("selector".into(), json!(selector)),
                ("thinking".into(), json!(thinking)),
            ]),
            Self::Change { selector, exact } => Map::from_iter([
                ("selector".into(), json!(selector)),
                ("change".into(), json!(true)),
                ("exact".into(), json!(exact)),
            ]),
        }
    }

    pub(crate) fn check_bridge(self, supports_change_proof: bool) -> Result<(), String> {
        let Self::Change { selector, exact } = self else {
            return Ok(());
        };
        // Version 1 can still handle ordinary CLI selections. Extended proof is necessary where
        // it could discard part of an ID, silently unpin a route, or miss a configured auto mode.
        let colon_requires_proof = selector.rsplit_once(':').is_some_and(|(base, suffix)| {
            base.split_once('/').is_some_and(|(_, id)| id.contains(':'))
                || suffix == "auto"
                || !crate::config::session::THINKING.contains(&suffix)
        });
        if supports_change_proof
            || !(exact || selector.trim_start_matches('@').contains('@') || colon_requires_proof)
        {
            return Ok(());
        }
        Err("this Cataly extension cannot verify the requested model change; update the extension and restart the session".into())
    }

    pub(crate) fn proof(self, reply: &Value) -> Result<Proof, String> {
        let mut proof = Proof::from_reply(reply)?;
        let Proof::Resolved(r) = &mut proof else {
            return Ok(proof);
        };
        let result = match self {
            Self::Resolve { selector, thinking } if r.reports_facts() => {
                r.resolve_startup(selector, thinking)
            }
            Self::Change { selector, exact } => r.verify_change(selector, exact),
            Self::Resolve { .. } => Ok(()),
        };
        match result {
            Ok(()) => Ok(proof),
            Err(why) => Ok(Proof::Unverified(why)),
        }
    }
}

pub(crate) fn supports_change_proof(hello: &Value) -> bool {
    model_version(hello) == Some(FACTS_VERSION)
        || hello.get("model_change_proof").and_then(Value::as_bool) == Some(true)
}

/// The conversation selected on a panel and the check to run before sending a change.
#[derive(Clone, Copy)]
pub(crate) struct ChangeTarget<'a> {
    pub(crate) session_id: &'a str,
    pub(crate) authorized: &'a (dyn Fn() -> bool + Sync),
}

impl ChangeTarget<'_> {
    pub(crate) fn check_session(self, current: Option<&str>) -> Result<(), String> {
        if current == Some(self.session_id) {
            Ok(())
        } else {
            Err("the session changed".into())
        }
    }

    pub(crate) fn authorize(self) -> Result<(), String> {
        if (self.authorized)() {
            Ok(())
        } else {
            Err("the model change is no longer authorized".into())
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModelEvidence {
    Legacy,
    Catalog { route_collision: bool },
}

/// The model OMP resolved a selector to, and the thinking levels it requests and runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Resolution {
    pub(crate) selector: String,
    pub(crate) provider: String,
    pub(crate) id: String,
    pub(crate) upstream: Option<String>,
    /// A routed headless switch needs the catalog row's confirmed upstream.
    catalog_upstream: Option<String>,
    evidence: ModelEvidence,
    pub(crate) observed_upstream: Option<String>,
    /// Older bridge resolutions only proved the base model.
    routing_known: bool,
    /// Explicit panel choices and their pins compare the two canonical IDs literally.
    exact: bool,
    /// The level the selector's suffix (or the explicit thinking setting) asks for.
    pub(crate) requested: Option<String>,
    /// The level OMP runs at when it answered.
    pub(crate) observed: Option<String>,
    /// The configured selector, which can remain auto at a concrete observed effort.
    pub(crate) configured: Option<String>,
    /// Configured launch mode, independent of the lane's subsequently accepted selections.
    pub(crate) launch_mode: Option<EffortMode>,
}

/// Live OMP model identity and effort. Upstream is separate from an ID that contains a literal @.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ModelState<'a> {
    pub(crate) model: Option<&'a str>,
    pub(crate) upstream: Option<&'a str>,
    pub(crate) effective: Option<&'a str>,
    pub(crate) configured: Option<&'a str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EffortMode {
    Auto,
    Fixed,
}

impl EffortMode {
    pub(crate) fn from_level(level: &str) -> Self {
        if level == "auto" {
            Self::Auto
        } else {
            Self::Fixed
        }
    }

    pub(crate) fn from_bridge(facts: &Value, launch: Option<Self>) -> Option<Self> {
        let journal = facts.get("thinking_journal")?;
        let mode = |field| {
            journal
                .get(field)
                .and_then(Value::as_bool)
                .map(|auto| if auto { Self::Auto } else { Self::Fixed })
        };
        mode("changed_auto")
            .or(launch.filter(|_| journal["launch"] == true))
            .or_else(|| mode("saved_auto"))
    }
}

impl<'a> ModelState<'a> {
    pub(crate) fn from_bridge(facts: &'a Value, launch: Option<EffortMode>) -> Self {
        let fact = |key| {
            facts
                .get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        };
        let effective = fact("thinking");
        let configured = if facts.get("thinking_journal").is_some() {
            match EffortMode::from_bridge(facts, launch) {
                Some(EffortMode::Auto) => Some("auto"),
                Some(EffortMode::Fixed) => effective,
                None => None,
            }
        } else {
            fact("configured_thinking")
        };
        Self {
            model: fact("model"),
            upstream: fact("upstream"),
            effective,
            configured,
        }
    }

    pub(crate) fn reported_effort(self, requested: &str) -> Option<&'a str> {
        match self.configured {
            configured if requested == "auto" => configured,
            Some(configured) if configured != requested => Some(configured),
            _ => self.effective,
        }
    }

    pub(crate) fn routed_model(self) -> Option<String> {
        let model = self.model?;
        Some(match self.upstream {
            Some(upstream) => format!("{model}@{upstream}"),
            None => model.to_owned(),
        })
    }

    /// Matches an OMP fallback report against the model and upstream actually in use.
    pub(crate) fn matches_fallback(self, selector: &str) -> bool {
        self.model.is_some_and(|model| {
            let matches = |base: &str| base == model;
            // OMP reports the raw chain entry, which can omit a built-in route.
            selector_effort(selector, self.upstream, &matches).is_some()
                || self.upstream.is_some() && selector_effort(selector, None, &matches).is_some()
        })
    }

    /// Compatibility for a startup or lane pin which has no canonical proof yet.
    pub(crate) fn matches_legacy_selector(self, selector: &str) -> bool {
        self.model.is_some_and(|model| {
            selector_effort(selector, self.upstream, &|base| same_model(base, model)).is_some()
        })
    }
}

/// What the bridge proved about a selector.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Proof {
    Resolved(Resolution),
    /// Why the model could not be checked.
    Unverified(String),
}

fn text(v: &Value, key: &str) -> Option<String> {
    v.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

#[derive(Clone, Copy)]
enum SelectorEffort<'a> {
    Inherited,
    Explicit(&'a str),
}

impl<'a> SelectorEffort<'a> {
    fn level(self) -> Option<&'a str> {
        match self {
            Self::Inherited => None,
            Self::Explicit(level) => Some(level),
        }
    }
}

/// Reads the effort only after matching the complete known ID and route. OMP accepts an effort
/// on either side of the route, and both the ID and route may themselves contain separators.
fn selector_effort<'a>(
    selector: &'a str,
    upstream: Option<&str>,
    matches: &dyn Fn(&str) -> bool,
) -> Option<SelectorEffort<'a>> {
    let without_route = |selector: &'a str| match upstream {
        Some(route) => selector.strip_suffix(route)?.strip_suffix('@'),
        None => Some(selector),
    };
    let effort = |selector: &'a str| {
        let (base, level) = selector.rsplit_once(':')?;
        crate::config::session::THINKING
            .contains(&level)
            .then_some((base, level))
    };
    if let Some(base) = without_route(selector) {
        if matches(base) {
            return Some(SelectorEffort::Inherited);
        }
        if let Some((base, level)) = effort(base)
            && matches(base)
        {
            return Some(SelectorEffort::Explicit(level));
        }
    }
    let (base, level) = effort(selector)?;
    (upstream.is_some() && without_route(base).is_some_and(matches))
        .then_some(SelectorEffort::Explicit(level))
}

impl Resolution {
    /// A durable selector for the proved model, with its upstream pin if present.
    pub(crate) fn model(&self) -> String {
        let mut model = format!("{}/{}", self.provider, self.id);
        if let Some(upstream) = &self.upstream {
            model.push('@');
            model.push_str(upstream);
        }
        model
    }

    pub(crate) fn matches_model(&self, live: ModelState<'_>) -> bool {
        live.model.is_some_and(|model| {
            self.matches_base(model, self.exact)
                && (!self.routing_known || live.upstream == self.upstream.as_deref())
        })
    }

    fn matches_base(&self, model: &str, exact: bool) -> bool {
        model.split_once('/').is_some_and(|(provider, id)| {
            provider == self.provider
                && if exact {
                    id == self.id
                } else {
                    id.eq_ignore_ascii_case(&self.id)
                }
        })
    }

    fn selector_base(&self, base: &str, exact: bool) -> bool {
        self.matches_base(base, exact) || (!exact && base.eq_ignore_ascii_case(&self.id))
    }

    fn preserved_tail(&self, tail: &str) -> bool {
        self.id
            .get(self.id.len().saturating_sub(tail.len())..)
            .is_some_and(|part| part.eq_ignore_ascii_case(tail))
    }

    fn accepts_alias(&self, base: &str, changing: bool) -> bool {
        let name = base.trim_start_matches('@');
        if changing
            && !base.starts_with('@')
            && let Some((_, id)) = name.split_once('/')
        {
            return id
                .find(['@', ':'])
                .and_then(|start| id.get(start..))
                .is_none_or(|tail| self.preserved_tail(tail));
        }
        // Unqualified and role aliases are OMP's to resolve, but a route cannot disappear.
        if let Some(at) = name.find('@') {
            return name.get(at..).is_some_and(|tail| self.preserved_tail(tail));
        }
        !changing
            || !name
                .rsplit_once(':')
                .is_some_and(|(_, level)| crate::config::session::THINKING.contains(&level))
    }

    fn selector_suffix<'a>(
        &self,
        selector: &'a str,
        exact: bool,
        changing: bool,
    ) -> Result<SelectorEffort<'a>, String> {
        let read = |matches: &dyn Fn(&str) -> bool| {
            selector_effort(selector, None, matches).or_else(|| {
                self.upstream
                    .as_deref()
                    .and_then(|route| selector_effort(selector, Some(route), matches))
            })
        };
        if let Some(effort) = read(&|base| self.selector_base(base, exact)) {
            return Ok(effort);
        }
        if !exact && let Some(effort) = read(&|base| self.accepts_alias(base, changing)) {
            return Ok(if changing {
                effort
            } else {
                SelectorEffort::Inherited
            });
        }
        Err(format!(
            "OMP does not have the exact model or upstream {selector} (resolved {})",
            self.model()
        ))
    }

    fn resolve_startup(&mut self, selector: &str, explicit: Option<&str>) -> Result<(), String> {
        let effort = self.selector_suffix(selector, false, false)?.level();
        if let Some(level) = explicit
            && !crate::config::session::THINKING.contains(&level)
        {
            return Err(format!("{level} is not a thinking level"));
        }
        selector.clone_into(&mut self.selector);
        self.requested = explicit.or(effort).map(str::to_owned);
        Ok(())
    }

    /// Checks the resolution against the requested change and keeps panel readback exact.
    fn verify_change(&mut self, selector: &str, exact: bool) -> Result<(), String> {
        if let ModelEvidence::Catalog {
            route_collision: true,
        } = self.evidence
        {
            return Err(format!(
                "OMP cannot save the upstream of {selector}: {} also identifies a literal model",
                self.model()
            ));
        }
        let effort = self.selector_suffix(selector, exact, true)?.level();
        if self.reports_facts() {
            self.requested = effort.map(str::to_owned);
        } else if effort != self.requested.as_deref() {
            return Err(format!(
                "{selector} does not match OMP's model change proof for {}",
                self.model()
            ));
        }
        selector.clone_into(&mut self.selector);
        // New mutations lock onto the one exact row proved by OMP, even for fuzzy CLI inputs.
        self.exact = exact || self.reports_facts();
        self.routing_known = true;
        Ok(())
    }

    pub(super) fn reports_facts(&self) -> bool {
        matches!(self.evidence, ModelEvidence::Catalog { .. })
    }

    pub(super) fn terminal_command(&self) -> Value {
        json!({ "model": self.selector, "provider": self.provider, "id": self.id,
            "upstream": self.upstream, "thinking": self.requested })
    }

    /// Headless `set_model` selects the unmodified catalog row by provider and ID.
    pub(super) fn check_headless_switch(&self) -> Result<(), String> {
        if self.catalog_upstream == self.upstream {
            return Ok(());
        }
        Err(format!(
            "OMP's headless model command cannot select the upstream of {}; nothing was changed",
            self.model()
        ))
    }

    pub(crate) fn bridge_state<'a>(&'a self, model: Option<&'a str>) -> ModelState<'a> {
        ModelState {
            model,
            upstream: self.observed_upstream.as_deref(),
            effective: self.observed.as_deref(),
            configured: self.configured.as_deref(),
        }
    }

    pub(crate) fn record_readback(&mut self, live: ModelState<'_>) {
        self.observed_upstream = live.upstream.map(str::to_owned);
        if !self.routing_known && self.matches_model(live) {
            // Old startup proofs omitted routing, but this RPC readback observes it directly.
            self.upstream.clone_from(&self.observed_upstream);
            self.routing_known = true;
        }
        self.observed = live.effective.map(str::to_owned);
        self.configured = live.configured.map(str::to_owned);
    }

    pub(super) fn record_headless_start(&mut self, selector: &str, live: ModelState<'_>) {
        selector.clone_into(&mut self.selector);
        self.record_readback(live);
        self.launch_mode = live.configured.map(EffortMode::from_level);
    }

    pub(crate) fn judge(&self, live: ModelState<'_>) -> Option<String> {
        if !self.matches_model(live) {
            let running = live.routed_model().unwrap_or_else(|| "none".into());
            return Some(format!(
                "{MISMATCH}: {} resolves to {}, OMP reports {running}",
                self.selector,
                self.model()
            ));
        }
        let requested = self.requested.as_deref()?;
        if requested == "auto" && live.configured.is_none() {
            return Some(format!(
                "{UNVERIFIED}: OMP did not report its configured thinking setting"
            ));
        }
        let effort = live.reported_effort(requested);
        (effort != Some(requested)).then(|| {
            format!(
                "{MISMATCH}: thinking {requested} requested, OMP reports {}",
                effort.unwrap_or("none")
            )
        })
    }
}

impl Proof {
    /// Reads a bridge's answer to `model.resolve` or to the `model` command.
    pub(crate) fn from_reply(reply: &Value) -> Result<Self, String> {
        if let Some(r) = reply.get("model_resolution") {
            let version = r.get("version").and_then(Value::as_u64).unwrap_or(0);
            if !matches!(version, VERSION | FACTS_VERSION) {
                return Ok(Self::Unverified(format!(
                    "the bridge answered model resolution version {version}, this hub reads {VERSION} and {FACTS_VERSION}"
                )));
            }
            let thinking = r.get("thinking").unwrap_or(&Value::Null);
            return match (text(r, "provider"), text(r, "id")) {
                (Some(provider), Some(id)) => Ok(Self::Resolved(Resolution {
                    selector: text(r, "selector").unwrap_or_default(),
                    provider,
                    id,
                    upstream: text(r, "upstream"),
                    catalog_upstream: text(r, "catalog_upstream"),
                    evidence: if version == FACTS_VERSION {
                        ModelEvidence::Catalog {
                            route_collision: r["route_collision"] == true,
                        }
                    } else {
                        ModelEvidence::Legacy
                    },
                    observed_upstream: text(r, "observed_upstream"),
                    routing_known: r.get("upstream").is_some(),
                    exact: false,
                    requested: text(thinking, "requested"),
                    observed: text(thinking, "observed"),
                    configured: text(thinking, "configured"),
                    launch_mode: None,
                })),
                _ => Err("the bridge's model resolution names no provider/id".into()),
            };
        }
        if let Some(why) = text(reply, "model_unverified") {
            return Ok(Self::Unverified(why));
        }
        Err(text(reply, "refused").unwrap_or_else(|| "the bridge sent no model resolution".into()))
    }

    pub(crate) fn require(self) -> Result<Resolution, String> {
        match self {
            Self::Resolved(r) => Ok(r),
            Self::Unverified(why) => Err(format!("{UNVERIFIED}: {why}")),
        }
    }

    pub(crate) fn hold(&self, live: ModelState<'_>) -> Option<String> {
        match self {
            Self::Resolved(r) => r.judge(live),
            Self::Unverified(why) => Some(format!("{UNVERIFIED}: {why}")),
        }
    }
}

/// Why a bridge whose hello lacks the capability cannot prove the model; `version` is the
/// extension's own.
pub(crate) fn old_bridge(version: &str) -> String {
    let version = if version.is_empty() {
        String::new()
    } else {
        format!(" ({version})")
    };
    format!(
        "the Cataly extension{version} in this session is older than the hub, so the model OMP runs could not be checked"
    )
}

/// Why a session whose bridge never said hello within the startup deadline is unverified.
pub(crate) const NO_BRIDGE: &str =
    "the Cataly extension didn't connect, so the model OMP runs could not be checked";

/// Whether the owner may accept the model OMP reports for a hold with this reason.
pub(crate) fn accepts(reason: &str) -> bool {
    reason.starts_with(MISMATCH) || reason.starts_with(UNVERIFIED)
}

/// Whether a hold is an unverified model (told to the owner once, not on every start).
pub(crate) fn unverified(reason: &str) -> bool {
    reason.starts_with(UNVERIFIED)
}

/// What the owner hears once about an unverified lead model: what happened (an extension older
/// than the hub, or none that connected) in plain words and the fix. A `held` session (a terminal
/// one) also names the accept command; a headless one keeps working on the model OMP runs and
/// shows the check in its status (O11). The raw reason stays in the log, the event's `reason` and
/// `cataly chat status --json`.
pub(crate) fn unverified_text(language: Language, reason: &str, held: bool) -> String {
    let silent = reason.contains(NO_BRIDGE);
    match language {
        Language::Korean => {
            let cause = if silent {
                "이 세션의 Cataly 확장이 연결되지 않았어요."
            } else {
                "이 세션의 Cataly 확장이 허브보다 오래되었어요."
            };
            let (state, accept) = if held {
                (
                    "세션은 열려 있지만 더 이상 아무것도 전달하지 않습니다.",
                    " OMP가 보고하는 모델을 그대로 쓰려면 `cataly chat accept-model`을 실행하세요.",
                )
            } else {
                (
                    "Cataly는 OMP가 고른 모델로 계속 일하고, 확인 결과는 `cataly chat status`에 보입니다.",
                    "",
                )
            };
            format!(
                "Cataly: OMP가 이 세션에서 쓰는 모델을 확인할 수 없습니다. {state}\n\
                 원인: {cause}\n\
                 해결: `cataly update`를 실행하거나 Cataly를 다시 시작하세요(`cataly chat stop` 후 `cataly chat start`).{accept}"
            )
        }
        Language::English => {
            let cause = if silent {
                "The Cataly extension in this session didn't connect."
            } else {
                "The Cataly extension in this session is older than the hub."
            };
            let (state, accept) = if held {
                (
                    "The session stays open, but nothing more is delivered to it.",
                    " To keep the model OMP reports, run `cataly chat accept-model`.",
                )
            } else {
                (
                    "Cataly keeps working on the model OMP chose, and `cataly chat status` shows the check.",
                    "",
                )
            };
            format!(
                "Cataly: the model OMP runs in this session could not be checked. {state}\n\
                 Reason: {cause}\n\
                 Fix: run `cataly update`, or restart Cataly (`cataly chat stop`, then `cataly chat start`).{accept}"
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn resolved(reply: &Value) -> Resolution {
        match Proof::from_reply(reply).unwrap() {
            Proof::Resolved(r) => r,
            other @ Proof::Unverified(_) => panic!("{other:?}"),
        }
    }

    fn answer(selector: &str, model: (&str, &str), thinking: (Option<&str>, &str)) -> Value {
        json!({ "model_resolution": { "version": 1, "selector": selector, "provider": model.0,
            "id": model.1, "thinking": { "requested": thinking.0, "observed": thinking.1 } } })
    }

    fn live<'a>(model: Option<&'a str>, effective: &'a str) -> ModelState<'a> {
        ModelState {
            model,
            effective: Some(effective),
            ..ModelState::default()
        }
    }

    /// `x:high` is the base model at high; a clamped level, another model or a missing report
    /// is a mismatch; literal colon IDs match literally; an unreadable answer is no proof.
    #[test]
    fn selectors_are_judged_by_what_omp_resolved() {
        let high = resolved(&answer(
            "anthropic/claude-opus-5-5:high",
            ("anthropic", "claude-opus-5-5"),
            (Some("high"), "high"),
        ));
        assert_eq!(high.model(), "anthropic/claude-opus-5-5");
        assert_eq!(
            high.judge(live(Some("anthropic/Claude-Opus-5-5"), "high")),
            None
        );
        let clamped = high
            .judge(live(Some("anthropic/Claude-Opus-5-5"), "medium"))
            .unwrap();
        assert!(
            accepts(&clamped) && clamped.contains("thinking high requested, OMP reports medium"),
            "{clamped}"
        );
        let other = high.judge(live(Some("anthropic/other"), "high")).unwrap();
        assert!(other.starts_with("model mismatch") && other.contains("anthropic/other"));
        assert!(high.judge(live(None, "high")).unwrap().contains("none"));
        for (selector, provider, id) in [
            ("ollama/qwen:14b", "ollama", "qwen:14b"),
            ("fake/glm:high", "fake", "glm:high"),
        ] {
            let literal = resolved(&answer(selector, (provider, id), (None, "high")));
            assert_eq!(literal.model(), selector);
            assert_eq!(literal.judge(live(Some(selector), "high")), None);
            assert_eq!(literal.judge(live(Some(selector), "off")), None);
        }
        let unverified = Proof::from_reply(&json!({ "model_unverified": "OMP does not know x/y" }))
            .unwrap()
            .hold(ModelState::default())
            .unwrap();
        assert!(
            super::unverified(&unverified) && accepts(&unverified),
            "{unverified}"
        );
        let newer = Proof::from_reply(&json!({ "model_resolution": { "version": 3 } })).unwrap();
        assert!(matches!(newer, Proof::Unverified(_)), "{newer:?}");
        assert!(Proof::from_reply(&json!({ "refused": "not current" })).is_err());
        assert!(!accepts("OMP switched transcripts"));
    }

    #[test]
    fn panel_pins_compare_canonical_case_and_cli_keeps_tolerant_readback() {
        let mut proof = resolved(&answer("p/Foo", ("p", "Foo"), (None, "high")));
        proof.verify_change("p/foo", false).unwrap();
        let other = live(Some("p/foo"), "high");
        assert_eq!(proof.judge(other), None);

        assert!(proof.verify_change("p/foo", true).is_err());
        proof.verify_change("p/Foo", true).unwrap();
        assert!(!proof.matches_model(other));
        assert_eq!(proof.judge(live(Some("p/Foo"), "high")), None);
    }

    #[test]
    fn a_cli_proof_preserves_literal_tags_and_requested_effort() {
        for (selector, id, effort, verified) in [
            ("p/base:missing:high", "base", None, false),
            ("p/alias:missing:high", "base", Some("high"), false),
            ("p/base:tag:high", "base:tag", Some("high"), true),
            ("p/base:tag:high", "base:tag:high", None, true),
            ("p/alias:high", "base", Some("high"), true),
        ] {
            let mut proof = resolved(&answer(selector, ("p", id), (effort, "high")));
            assert_eq!(
                proof.verify_change(selector, false).is_ok(),
                verified,
                "{selector} to {id}"
            );
        }
    }

    fn catalog(id: &str, upstream: Option<&str>) -> Value {
        json!({ "model_resolution": { "version": 2, "provider": "p", "id": id, "upstream": upstream } })
    }

    #[test]
    fn startup_interprets_catalog_ids_before_effort_and_keeps_permissive_omp_aliases() {
        for (selector, id, explicit, requested) in [
            ("p/base:high", "base", None, Some("high")),
            ("p/base:high", "base", Some("low"), Some("low")),
            ("p/base:high", "base:high", None, None),
            ("p/base:14b", "base:14b", None, None),
            ("p/base:missing", "base", None, None),
            ("p/base:auto", "base", None, Some("auto")),
        ] {
            let selection = Selection::Resolve {
                selector,
                thinking: explicit,
            };
            let proof = selection
                .proof(&catalog(id, None))
                .unwrap()
                .require()
                .unwrap();
            assert_eq!(
                proof.requested.as_deref(),
                requested,
                "{selector} resolved to {id}"
            );
        }
        let bad = Selection::Resolve {
            selector: "p/base",
            thinking: Some("turbo"),
        };
        let error = bad
            .proof(&catalog("base", None))
            .unwrap()
            .require()
            .unwrap_err();
        assert!(error.contains("turbo"), "{error}");
    }

    #[test]
    fn current_catalog_proofs_require_every_literal_tag_and_route_to_survive() {
        let verify = |selector, id, upstream, exact| {
            Selection::Change { selector, exact }
                .proof(&catalog(id, upstream))
                .unwrap()
                .require()
        };
        for (selector, id, upstream, exact, requested) in [
            (
                "p/base:14b:tag:high",
                "base:14b:tag",
                None,
                true,
                Some("high"),
            ),
            ("p/base:14b:tag:high", "base:14b:tag:high", None, true, None),
            (
                "p/base:tag@east:high",
                "base:tag",
                Some("east"),
                true,
                Some("high"),
            ),
            (
                "p/base:tag:high@east",
                "base:tag",
                Some("east"),
                true,
                Some("high"),
            ),
            ("p/literal@east", "literal@east", None, true, None),
            ("p/alias:high", "base", None, false, Some("high")),
            (
                "vendor/model:high",
                "vendor/model",
                None,
                false,
                Some("high"),
            ),
        ] {
            let resolution = verify(selector, id, upstream, exact).unwrap();
            assert_eq!(resolution.requested.as_deref(), requested, "{selector}");
            assert_eq!(resolution.id, id);
            assert_eq!(resolution.upstream.as_deref(), upstream);
        }
        for (selector, id, upstream, exact) in [
            ("p/base:missing:high", "base", None, false),
            ("p/base:missing:high", "base", None, true),
            ("p/base:one:tag:high", "base:tag", None, false),
            ("p/base@east:high", "base", Some("west"), false),
            ("p/base@east:high", "base", Some("west"), true),
            ("p/alias", "base", None, true),
            ("p/Foo", "foo", None, true),
        ] {
            assert!(
                verify(selector, id, upstream, exact).is_err(),
                "{selector} resolved to {id}"
            );
        }
        let canonical = verify("p/Foo", "Foo", None, false).unwrap();
        assert!(canonical.judge(live(Some("p/foo"), "high")).is_some());
    }

    #[test]
    fn a_routed_name_that_identifies_a_literal_row_cannot_be_saved() {
        let mut reply = catalog("base", Some("east"));
        reply["model_resolution"]["route_collision"] = json!(true);
        let change = Selection::Change {
            selector: "p/base@east",
            exact: true,
        };
        let error = change.proof(&reply).unwrap().require().unwrap_err();
        assert!(error.contains("also identifies a literal model"), "{error}");
    }

    #[test]
    fn configured_mode_uses_the_launch_then_any_real_journal_append() {
        for (journal, launch, thinking, want) in [
            (
                json!({ "launch": true, "saved_auto": true }),
                Some(EffortMode::Fixed),
                Some("high"),
                Some("high"),
            ),
            (
                json!({ "launch": true, "saved_auto": false }),
                Some(EffortMode::Auto),
                Some("medium"),
                Some("auto"),
            ),
            (
                json!({ "launch": true }),
                Some(EffortMode::Auto),
                None,
                Some("auto"),
            ),
            (
                json!({ "launch": true, "changed_auto": false }),
                Some(EffortMode::Auto),
                Some("medium"),
                Some("medium"),
            ),
            (
                json!({ "launch": true, "changed_auto": false }),
                Some(EffortMode::Auto),
                None,
                None,
            ),
            (
                json!({ "launch": false, "saved_auto": false }),
                Some(EffortMode::Auto),
                Some("medium"),
                Some("medium"),
            ),
            (
                json!({ "launch": false, "saved_auto": true }),
                Some(EffortMode::Fixed),
                Some("medium"),
                Some("auto"),
            ),
        ] {
            let facts = json!({ "thinking": thinking, "thinking_journal": journal });
            assert_eq!(
                ModelState::from_bridge(&facts, launch).configured,
                want,
                "{facts}: {launch:?}"
            );
        }
    }

    #[test]
    fn the_unverified_notice_names_cause_fix_and_accept_only_when_held() {
        let reason = format!("{UNVERIFIED}: {}", old_bridge("0.2.6"));
        assert!(reason.contains("(0.2.6)"), "{reason}");
        for language in [Language::English, Language::Korean] {
            for held in [true, false] {
                let text = unverified_text(language, &reason, held);
                for needle in ["`cataly update`", "`cataly chat start`"] {
                    assert!(text.contains(needle), "{needle}: {text}");
                }
                // Only a held (terminal) session has a hold to accept; a headless one keeps
                // working and points at its status (O11).
                assert_eq!(text.contains("`cataly chat accept-model`"), held, "{text}");
                assert_eq!(text.contains("`cataly chat status`"), !held, "{text}");
                // The raw reason is not quoted: it stays in the log and `chat status --json`.
                assert!(
                    !text.contains(UNVERIFIED) && !text.contains("(0.2.6)"),
                    "{text}"
                );
            }
        }
        let en = unverified_text(Language::English, &reason, true);
        assert!(
            en.contains("\nReason: The Cataly extension in this session is older than the hub.\n"),
            "{en}"
        );
        let ko = unverified_text(
            Language::Korean,
            &format!("{UNVERIFIED}: {NO_BRIDGE}"),
            false,
        );
        assert!(
            ko.contains("\n원인: 이 세션의 Cataly 확장이 연결되지 않았어요.\n"),
            "{ko}"
        );
    }
}

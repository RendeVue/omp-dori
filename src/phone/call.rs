//! One call from start to result: the record, the way in (Twilio: the local listener and the
//! tunnel; 한국AI통신: the number's control connection), the carrier's call, the conversation, the
//! call's end and the result. Whatever ends it (the owner, a hang-up, an error, the hub stopping),
//! the record is closed with a result, the call is hung up and the way in is closed.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, sleep_until};

use super::answer::{Live, Reader};
use super::bridge::{self, EndedBy, Setup};
use super::listen::Arrival;
use super::record::Record;
use super::twilio::stream_twiml;
use super::{Line, koreaaitel, listen, tunnel};
use crate::config::phone::TunnelKind;

/// How often the carrier is asked about the call.
const POLL: Duration = Duration::from_secs(3);
/// Past the call's time limit, how long before the call is given up locally.
const GRACE: Duration = Duration::from_secs(90);
/// How long an answered call may stay without its media stream before it is ended.
const NO_STREAM: Duration = Duration::from_secs(12);

/// Why an answered call has no media stream.
fn no_stream(line: &Line) -> String {
    match line {
        Line::Twilio(_) => "the call was answered but Twilio never opened the media stream (check \
                            the tunnel log)"
            .into(),
        Line::KoreaAiTel(_) => "the call was answered but 한국AI통신 sent its media to another \
                                connection: another program holds this number's agent connection \
                                (stop it while Cataly calls)"
            .into(),
    }
}

/// How long the final answer may take after the call.
const FINAL_ANSWER: Duration = Duration::from_secs(30);

/// Everything one call needs.
#[derive(Debug, Clone)]
pub(crate) struct Plan {
    pub(crate) id: String,
    pub(crate) dir: std::path::PathBuf,
    pub(crate) line: Line,
    pub(crate) to: String,
    pub(crate) from: String,
    pub(crate) tunnel: TunnelKind,
    pub(crate) cloudflared: String,
    pub(crate) max_call: Duration,
    pub(crate) ring: Duration,
    pub(crate) talk: Setup,
    pub(crate) reader: Reader,
    /// Why the call was placed: `requested`, `escalated` or `urgent: <reason>`.
    pub(crate) why: String,
    /// 한국AI통신: the hub's resident agent connection, when it holds one.
    pub(crate) agent: Option<koreaaitel::Agent>,
    /// An incoming call the hub accepted, instead of a call Cataly places.
    pub(crate) incoming: Option<Incoming>,
}

/// An incoming call the hub accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Incoming {
    pub(crate) call: String,
    pub(crate) media_url: String,
}

/// The call's end, as the event body and the result file carry it.
#[derive(Debug, Clone)]
pub(crate) struct Outcome {
    pub(crate) id: String,
    pub(crate) status: String,
    pub(crate) ended_by: String,
    pub(crate) answer: Option<String>,
    pub(crate) choice: Option<String>,
    pub(crate) value: Value,
}

fn random_token() -> String {
    let mut bytes = [0u8; 16];
    if ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes).is_err() {
        // Not expected; a token from the clock still differs per call.
        bytes.copy_from_slice(&crate::sys::now_ms().to_le_bytes().repeat(2));
    }
    crate::sys::hex(&bytes)
}

/// What keeps the call's way in open until it ends: Twilio's listener and tunnel, or the
/// 한국AI통신 control connection.
enum Way {
    Twilio {
        listener: listen::Listener,
        tunnel: tunnel::Tunnel,
    },
    KoreaAiTel {
        arrivals: mpsc::Receiver<Arrival>,
        relay: JoinHandle<()>,
    },
}

impl Way {
    fn arrivals(&mut self) -> &mut mpsc::Receiver<Arrival> {
        match self {
            Self::Twilio { listener, .. } => &mut listener.streams,
            Self::KoreaAiTel { arrivals, .. } => arrivals,
        }
    }

    async fn close(self) {
        match self {
            Self::Twilio { listener, tunnel } => {
                drop(listener);
                tunnel.close().await;
            }
            Self::KoreaAiTel {
                arrivals,
                mut relay,
            } => {
                drop(arrivals);
                // The relay ends with the call's end event; past that, it is cut off.
                if tokio::time::timeout(Duration::from_secs(5), &mut relay)
                    .await
                    .is_err()
                {
                    relay.abort();
                }
            }
        }
    }
}

/// Opens the way in and starts the call; returns the call's ID.
async fn connect(plan: &Plan, token: &str, log: &std::path::Path) -> Result<(String, Way), String> {
    match &plan.line {
        Line::Twilio(twilio) => {
            let listener = listen::bind(token.to_string()).await?;
            let life = plan.max_call + plan.ring + GRACE + Duration::from_mins(5);
            let tunnel =
                tunnel::open(plan.tunnel, &plan.cloudflared, listener.port, log, life).await?;
            let twiml = stream_twiml(&tunnel.ws_url(&format!("/stream/{token}")), token);
            let created = twilio
                .create(
                    &plan.to,
                    &plan.from,
                    &twiml,
                    plan.max_call.as_secs(),
                    plan.ring.as_secs(),
                )
                .await;
            match created {
                Ok(sid) => Ok((sid, Way::Twilio { listener, tunnel })),
                Err(e) => {
                    tunnel.close().await;
                    Err(e)
                }
            }
        }
        Line::KoreaAiTel(kat) => {
            let (tx, arrivals) = mpsc::channel(1);
            if let Some(incoming) = &plan.incoming {
                // An answered incoming call: its media URL is already known.
                let relay = tokio::spawn(koreaaitel::answer(
                    kat.base().clone(),
                    incoming.media_url.clone(),
                    tx,
                ));
                return Ok((incoming.call.clone(), Way::KoreaAiTel { arrivals, relay }));
            }
            // The hub's resident agent connection when it holds one, else one for this call.
            let (agent, resident) = match plan.agent.as_ref().filter(|a| a.is_open()) {
                Some(a) => (a.clone(), true),
                None => (kat.agent(&plan.from).await?, false),
            };
            let events = agent.subscribe();
            let sid = kat
                .create(&plan.to, &plan.from, plan.ring.as_secs(), &plan.id)
                .await?;
            let relay = tokio::spawn(koreaaitel::relay(agent, events, sid.clone(), tx, !resident));
            Ok((sid, Way::KoreaAiTel { arrivals, relay }))
        }
    }
}

/// Runs the call to its end. `cancel` ends it early (hub shutdown).
#[allow(clippy::too_many_lines)]
pub(crate) async fn run(plan: Plan, cancel: watch::Receiver<bool>) -> Outcome {
    let record = if plan.incoming.is_some() {
        Record::intake(&plan.dir, &plan.id, &plan.talk.question)
    } else {
        match Record::create(&plan.dir, &plan.id, &plan.talk.question, &plan.talk.options) {
            Ok(r) => r,
            Err(e) => return refused(&plan, &e),
        }
    };
    let record = Arc::new(Mutex::new(record));
    let rec = || record.lock().unwrap_or_else(PoisonError::into_inner);
    let token = random_token();
    let mut talk = plan.talk.clone();
    if matches!(plan.line, Line::Twilio(_)) {
        // 한국AI통신's media URL carries its own one-time token; Twilio's stream carries ours.
        talk.token.clone_from(&token);
    }
    let log = rec().files.tunnel_log.clone();
    let (sid, mut way) = match connect(&plan, &token, &log).await {
        Ok(c) => c,
        Err(e) => return finish(&plan, &record, None, None, Some(&e), &[]),
    };
    {
        let mut r = rec();
        r.call_sid = Some(sid.clone());
        r.set_status("ringing");
    }
    // GPT-Live starts while it rings, so Cataly speaks as soon as the call is answered.
    let mut prepared = Some(tokio::spawn({
        let talk = talk.clone();
        async move { bridge::prepare(&talk).await }
    }));
    let live = plan
        .incoming
        .is_none()
        .then(|| Live::start(Arc::new(plan.reader.clone()), Arc::clone(&record)));
    let deadline = Instant::now() + plan.ring + plan.max_call + GRACE;
    let mut cancel_wait = cancel.clone();
    let mut conversation = None;
    let mut ended: Option<String> = None;
    let mut last_state = None;
    let mut error = None;
    // Until the media stream arrives, the call can only ring, fail or be refused. An answered
    // call whose stream never comes would be silence on his phone: it is ended with the reason.
    let mut answered: Option<Instant> = None;
    loop {
        tokio::select! {
            arrival = way.arrivals().recv() => {
                match arrival {
                    Some(Ok(stream)) => {
                        let (talk, record, cancel) = (talk.clone(), Arc::clone(&record), cancel.clone());
                        let ready = prepared.take();
                        conversation = Some(tokio::spawn(async move {
                            // A session that failed to start is opened again on the answer.
                            let model = match ready {
                                Some(opening) => opening.await.ok().and_then(Result::ok),
                                None => None,
                            };
                            bridge::run(&talk, stream, record, cancel, model).await
                        }));
                    }
                    Some(Err(e)) => error = Some(e),
                    None => {}
                }
                break;
            }
            () = sleep(POLL) => {
                if let Ok(state) = plan.line.state(&sid).await {
                    rec().set_status(&state.status);
                    if state.ended() {
                        ended = Some(state.status.clone());
                        last_state = Some(state);
                        break;
                    }
                    if state.status == "in-progress" {
                        let at = *answered.get_or_insert_with(Instant::now);
                        if at.elapsed() > NO_STREAM {
                            error = Some(no_stream(&plan.line));
                            break;
                        }
                    }
                }
            }
            () = sleep_until(deadline) => {
                error = Some("the call never connected".into());
                break;
            }
            _ = cancel_wait.changed() => {
                error = Some("the hub stopped".into());
                break;
            }
        }
    }
    if let Some(task) = prepared {
        task.abort();
    }
    let mut by = None;
    let mut latency = Vec::new();
    if let Some(mut task) = conversation {
        // The conversation runs until it ends; the carrier's state is watched beside it. The
        // time limit counts from the answer (한국AI통신 has no limit of its own).
        let limit = (Instant::now() + plan.max_call).min(deadline);
        loop {
            tokio::select! {
                done = &mut task => {
                    if let Ok(end) = done {
                        by = Some(end.by);
                        latency = end.latency_ms;
                        error = error.or(end.error);
                    }
                    break;
                }
                () = sleep(POLL) => {
                    if let Ok(state) = plan.line.state(&sid).await
                        && state.ended()
                    {
                        // The stream stops with the call; give the conversation a moment to see it.
                        let _ = tokio::time::timeout(Duration::from_secs(3), &mut task).await;
                        task.abort();
                        by = by.or(Some(EndedBy::StreamStop));
                        last_state = Some(state);
                        break;
                    }
                }
                () = sleep_until(limit) => {
                    task.abort();
                    error = Some("the call outlasted its time limit".into());
                    break;
                }
            }
        }
    }
    if by == Some(EndedBy::StreamStop) && last_state.is_none() {
        // The stream stopped first: the call is likely over, and the carrier's state follows soon.
        for _ in 0..4 {
            if let Ok(state) = plan.line.state(&sid).await
                && state.ended()
            {
                last_state = Some(state);
                break;
            }
            sleep(Duration::from_millis(500)).await;
        }
    }
    if last_state.as_ref().is_none_or(|s| !s.ended()) {
        if let Err(e) = plan.line.hang_up(&sid).await {
            rec().event(&format!("hang-up failed: {e}"));
        }
        last_state = plan.line.state(&sid).await.ok();
    }
    way.close().await;
    if let Some(state) = &last_state {
        rec().set_status(&state.status);
        if let Some((source, cause)) = &state.ended_by {
            let who = hung_up_by(source, plan.incoming.is_some());
            rec().event(&format!("the carrier says {who} ended the call ({cause})"));
        }
    }
    if let Some(live) = live {
        let _ = tokio::time::timeout(FINAL_ANSWER, live.finish(&plan.reader, &record)).await;
    }
    let ended_by = by
        .map(EndedBy::name)
        .map(str::to_string)
        .or(ended.map(|s| format!("call-{s}")));
    let duration = last_state.and_then(|s| s.duration_s);
    finish(
        &plan,
        &record,
        ended_by,
        duration,
        error.as_deref(),
        &latency,
    )
}

/// Who a 한국AI통신 `hangupSource` names: `caller` and `callee` are the call's two ends, so their
/// meaning turns with its direction.
fn hung_up_by(source: &str, incoming: bool) -> &str {
    match (source, incoming) {
        ("caller", true) | ("callee", false) => "the other phone",
        ("caller", false) | ("callee", true) => "Cataly's number",
        ("carrier", _) => "the phone network",
        ("app" | "system", _) => "한국AI통신's system",
        (other, _) => other,
    }
}

/// A call that could not even start a record.
fn refused(plan: &Plan, error: &str) -> Outcome {
    let value = json!({"id": plan.id, "ok": false, "status": "not-started", "error": error,
        "question": plan.talk.question});
    Outcome {
        id: plan.id.clone(),
        status: "not-started".into(),
        ended_by: String::new(),
        answer: None,
        choice: None,
        value,
    }
}

fn finish(
    plan: &Plan,
    record: &Mutex<Record>,
    ended_by: Option<String>,
    duration_s: Option<u64>,
    error: Option<&str>,
    latency_ms: &[u64],
) -> Outcome {
    let mut r = record.lock().unwrap_or_else(PoisonError::into_inner);
    if r.call_sid.is_none() {
        r.set_status("not-started");
    }
    let status = r.status.clone();
    let ended_by = ended_by.unwrap_or_default();
    if let Some(intake) = &r.intake {
        let message = intake.trim();
        return Outcome {
            id: plan.id.clone(),
            status,
            ended_by,
            answer: (!message.is_empty()).then(|| message.to_string()),
            choice: None,
            value: json!({"id": plan.id, "call_sid": r.call_sid, "error": error}),
        };
    }
    let value = json!({
        "id": plan.id,
        "ok": r.answer.text.is_some(),
        "why": plan.why,
        "callee": plan.talk.other.is_some().then(|| super::mask(&plan.to)),
        "call_sid": r.call_sid,
        "status": status,
        "ended_by": ended_by,
        "started_at": r.started_at(),
        "ended_at": jiff::Timestamp::now().to_string(),
        "duration_s": duration_s,
        "question": r.question(),
        "options": r.options(),
        "answer": r.answer.text,
        "choice": r.answer.choice,
        "summary": r.answer.summary,
        "error": error,
        "latency_ms": latency_ms,
        "transcript": r.transcript(),
        "files": {"live": r.files.live, "journal": r.files.journal, "result": r.files.result},
    });
    r.close(&value);
    if let Some(e) = &r.file_error {
        crate::log::warn(
            "phone record incomplete",
            &[("call", &plan.id), ("error", e)],
        );
    }
    Outcome {
        id: plan.id.clone(),
        status,
        ended_by,
        answer: r.answer.text.clone(),
        choice: r.answer.choice.clone(),
        value,
    }
}

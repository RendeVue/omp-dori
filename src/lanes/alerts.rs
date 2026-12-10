//! Lane alerts (COORD req. 8-10; WS req. 18-27): where an alert for the owner goes and its words.
//! An alert the owner should see posts in the lane's own thread, else in the Discord room the lane
//! started from, where he follows the lane; his home room gets it only when the lane has neither
//! or that post fails, so the owner still hears of a held lane while no lead runs. Detailed facts
//! stay in the event log; the owner sees plain words in the configured language, plus the
//! terminal result when an acknowledged reopen owes one.

use std::fmt::Write as _;

use super::{Lanes, Posted};
use crate::config::Language;
use crate::host::Runtime;
use crate::jobs::event::{Emit, EventKind, Severity, TEXT_MAX, one_line};
use crate::log;
use crate::sys::now_ms;

const COST_WARNING: &str = "cost warning";
const COST_WARNING_WORDS: (&str, &str) = (
    "OMP 비용 경고 기준에 도달했습니다. 작업은 계속합니다.",
    "OMP reached its cost warning threshold. Work continues.",
);

/// What the owner reads for one alert, in each language.
#[derive(Debug)]
struct Said {
    korean: String,
    english: String,
}

impl Said {
    fn of(key: &str, korean: &str, english: &str) -> Self {
        Self {
            korean: format!("{key}: {korean}"),
            english: format!("{key}: {english}"),
        }
    }

    fn into_words(self, language: Language) -> String {
        match language {
            Language::Korean => self.korean,
            Language::English => self.english,
        }
    }
}

/// One lane alert before routing.
struct Alert<'a> {
    /// The alert's name, English, for the event log.
    what: &'a str,
    /// The facts behind the notice, English, for the event log.
    detail: &'a str,
    /// A hold, a dialog waiting, a delivery in doubt: the owner hears it even with
    /// `[lanes] owner_alerts` off.
    urgent: bool,
    /// Off for an alert about a post to the lane's thread that failed: it goes to the home room.
    thread: bool,
    /// An acknowledged reopen owes the reason for its terminal outcome, not just a heading.
    recovery_result: bool,
}

impl<'a> Alert<'a> {
    fn new(what: &'a str, detail: &'a str, urgent: bool) -> Self {
        Self {
            what,
            detail,
            urgent,
            thread: true,
            recovery_result: false,
        }
    }
}

/// The owner's words for an alert of kind `what` on lane `key`.
fn said(key: &str, what: &str) -> Said {
    let (korean, english) = match what {
        "start held" => ("시작이 보류되었습니다.", "Its start is on hold."),
        "start held: model" => (
            "지정한 모델과 다른 모델이 잡혀 시작을 보류했습니다.",
            "Its start is on hold: OMP is on another model than the one set.",
        ),
        "failed start record not saved" => (
            "시작이 실패했는데 그 기록을 저장하지 못했습니다.",
            "Its start failed, and the record of it could not be saved.",
        ),
        "start unconfirmed" => (
            "시작됐는지 확인하지 못했습니다.",
            "Its start could not be confirmed.",
        ),
        "session starting" => (
            "세션을 아직 여는 중입니다. 대화와 작업은 그대로 있습니다.",
            "Its session is still starting; its conversation and work are kept.",
        ),
        "model hold" => (
            "지정한 모델과 다른 모델이 잡혀 이번 턴을 멈췄습니다.",
            "This turn is on hold: OMP is on another model than the one set.",
        ),
        "model check" => (
            "OMP가 지정한 모델과 다른 모델로 시작했거나 모델을 확인하지 못했습니다. 작업은 계속합니다.",
            "OMP runs it on another model than the one set, or the model could not be checked; it keeps working.",
        ),
        "goal not set" => (
            "OMP가 목표를 받지 않아 목표 없이 진행합니다.",
            "OMP did not take its goal; it goes on without one.",
        ),
        "goal resumed" => (
            "멈춰 두었던 목표를 새 메시지에 맞춰 다시 이어 갑니다.",
            "It took up its paused goal again for a new message.",
        ),
        "held lane active" => (
            "보류 중에 턴을 시작했습니다. 계속하라고 하실 때까지 보류 상태입니다.",
            "It started a turn while on hold; it stays on hold until you continue it.",
        ),
        COST_WARNING => COST_WARNING_WORDS,
        // Short first line; the ways to go on follow on lines of their own, so a post that cuts
        // each line at 400 characters keeps them whatever the key.
        "cost cap reached" => (
            "OMP 비용 한도에 닿았습니다. 한도를 올리기 전까지 OMP가 모델 요청을 보내지 않아, 모델이 답해야 하는 이후 메시지도 모두 같은 오류로 끝납니다.\n\
             - 한도가 OMP 설정 session.maxCost라면 거기서 올리세요. 다음 요청부터 적용되며 다시 시작할 필요가 없습니다.\n\
             - [sessions] extra_flags의 --max-cost라면 고친 뒤 `cataly config reload`를 하고 Cataly에게 이 작업 세션을 다시 시작해 달라고 하세요.",
            "It reached OMP's cost cap: until the cap is raised, OMP sends no model requests for it, and every later message that needs one ends with the same error.\n\
             - If the cap is OMP's session.maxCost setting, raise it there: the next request uses it, no restart needed.\n\
             - If it is --max-cost in [sessions] extra_flags, change it, run `cataly config reload` and ask Cataly to restart this work session.",
        ),
        "connection lost" => (
            "세션 연결에서 응답이 없습니다. 작업 프로세스는 아직 실행 중일 수 있습니다.",
            "Its connection is not responding. Its process may still be running.",
        ),
        "lane restored" => (
            "끊겼던 연결이 같은 세션으로 돌아왔습니다.",
            "Its connection is back, on the same session.",
        ),
        "held by a dialog" => (
            "확인 창의 답을 기다리고 있습니다.",
            "It waits for an answer to a dialog.",
        ),
        "messages undelivered" => (
            "주인님이나 Cataly의 메시지를 아직 받지 못하고 있습니다.",
            "Messages from you or Cataly wait undelivered.",
        ),
        "goal idle" => (
            "목표는 진행 중인데 턴 없이 멈춰 있습니다. 확인이 필요합니다.",
            "Its goal is active, but it has stopped taking turns; it needs a look.",
        ),
        "delivery in doubt" => (
            "보낸 메시지가 닿았는지 확실하지 않아 다시 보내지 않았습니다.",
            "A message to it may not have arrived; it is not sent again.",
        ),
        "kickoff not posted" => (
            "시작 안내를 스레드에 올리지 못했습니다.",
            "Its kickoff could not be posted in its thread.",
        ),
        "report not posted" => (
            "보고를 스레드에 올리지 못했습니다.",
            "A report could not be posted in its thread.",
        ),
        "last words not posted" => (
            "턴을 마치며 남긴 말을 스레드에 올리지 못했습니다.",
            "What it said at the end of a turn could not be posted in its thread.",
        ),
        "worker note not posted" => (
            "작업 PC 소식을 스레드에 올리지 못했습니다.",
            "A note about its work PC could not be posted in its thread.",
        ),
        "recovery result thread unavailable" => (
            "복구 결과를 올릴 스레드를 찾지 못했습니다.",
            "No thread was found for its recovery result.",
        ),
        "recovery result not posted" => (
            "복구 결과를 스레드에 올리지 못했습니다.",
            "Its recovery result could not be posted in its thread.",
        ),
        other => return Said::of(key, &format!("알림: {other}"), &format!("Alert: {other}.")),
    };
    Said::of(key, korean, english)
}

impl<R: Runtime> Lanes<R> {
    /// A notice for the owner, in the lane's room ([`super::record::Record::room`]) when it is
    /// urgent or `[lanes] owner_alerts` is on; otherwise kept in the event log only.
    pub(super) async fn alert(&self, key: &str, what: &str, detail: &str, urgent: bool) {
        self.raise(key, Alert::new(what, detail, urgent)).await;
    }

    pub(super) async fn cost_warning(&self, key: &str, detail: &str) {
        self.alert(key, COST_WARNING, detail, false).await;
    }

    pub(super) async fn alert_reopen_held(&self, key: &str, detail: &str) {
        let alert = Alert {
            recovery_result: true,
            ..Alert::new("start held", detail, true)
        };
        self.raise(key, alert).await;
    }

    /// [`Lanes::alert`] for a post to the lane's thread that failed: the owner hears it in his home
    /// room, never in that thread.
    pub(super) async fn alert_home(&self, key: &str, what: &str, detail: &str, urgent: bool) {
        let alert = Alert {
            thread: false,
            ..Alert::new(what, detail, urgent)
        };
        self.raise(key, alert).await;
    }

    /// Words and routes one alert. The home room gets it when the lane's room is unknown or its
    /// post failed or may have failed: a doubled alert is better than a lost one. One the owner is
    /// not told (`owner_alerts` off, not urgent) goes to the lead, so someone hears it.
    async fn raise(&self, key: &str, alert: Alert<'_>) {
        let config = self.cfg();
        let mut words = said(key, alert.what).into_words(config.hub.language);
        if alert.recovery_result {
            let _ = write!(
                words,
                "\nheld: {}; the work and worktree are kept",
                alert.detail
            );
        }
        if alert.what == COST_WARNING {
            words.push('\n');
            words.push_str(alert.detail);
        }
        let tell_owner = alert.urgent || config.lanes.owner_alerts;
        let emit = Emit::new(EventKind::LaneAlert, Severity::Warning, alert.urgent, key)
            .with("lane", key)
            .with("what", alert.what)
            .with("detail", alert.detail)
            .with("notice", &words)
            .with("to", if tell_owner { "owner" } else { "lead" });
        let posted = tell_owner && alert.thread && self.post_alert(key, alert.what, &words).await;
        self.emit(if tell_owner && !posted {
            emit.for_owner()
        } else {
            emit
        });
    }

    /// Posts an alert's words in the lane's room; true once Discord confirmed it.
    async fn post_alert(&self, key: &str, what: &str, words: &str) -> bool {
        let Ok((rec, _)) = self.load(key).await else {
            return false;
        };
        // Startup notices belong in the home room until a fresh workspace has a session.
        if rec.empty_kickoff_pending || rec.unbound_empty_open() {
            return false;
        }
        let Some(room) = rec.room() else {
            return false;
        };
        let text = words
            .lines()
            .map(|line| one_line(line, TEXT_MAX))
            .collect::<Vec<_>>()
            .join("\n");
        let seed = format!("alert:{key}:{what}:{}", now_ms());
        match self.env.threads.post(room, &text, &seed, &[]).await {
            Posted::Confirmed => true,
            Posted::Rejected(why) | Posted::Uncertain(why) => {
                log::warn(
                    "lane alert not posted in the lane's room; it goes to the home room",
                    &[("lane", &key), ("room", &room), ("error", &why)],
                );
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use serde_json::json;
    use tokio::sync::watch;

    use super::super::record::{self, OpenInput, State};
    use super::super::{BoxFut, Env, ThreadStatus, Threads, attach};
    use super::*;
    use crate::config::{Config, HOME_DESTINATION};
    use crate::jobs::event::hub_post;
    use crate::omp::Omp;
    use crate::store::Store;

    const THREAD: &str = "100000000000000020";
    const ROOM: &str = "100000000000000010";
    const EN: &str = "[hub]\nlanguage = \"en\"\n";
    const NOWHERE: Vec<String> = Vec::new();
    const NO_POSTS: Vec<(String, String)> = Vec::new();

    /// A thread client that records each post and answers with `answer`.
    struct Fake {
        answer: Posted,
        posts: Mutex<Vec<(String, String)>>,
    }

    impl Threads for Fake {
        fn post<'a>(
            &'a self,
            thread: &'a str,
            text: &'a str,
            _seed: &'a str,
            _files: &'a [attach::File],
        ) -> BoxFut<'a, Posted> {
            self.posts
                .lock()
                .unwrap()
                .push((thread.to_string(), text.to_string()));
            Box::pin(std::future::ready(self.answer.clone()))
        }

        fn status<'a>(&'a self, _: &'a str, _: ThreadStatus) -> BoxFut<'a, Result<(), String>> {
            Box::pin(std::future::ready(Ok(())))
        }

        fn create<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
            _: &'a str,
            _: bool,
        ) -> BoxFut<'a, Result<crate::lanes::NewThread, (bool, String)>> {
            Box::pin(std::future::ready(Err((false, "not here".into()))))
        }
    }

    struct Rig {
        lanes: Arc<Lanes<crate::host::headless::Headless>>,
        fake: Arc<Fake>,
        emitted: Arc<Mutex<Vec<Emit>>>,
        config: Config,
    }

    /// A lane `a-1` with `thread` and `origin` under the config `toml` (the owner's language and the
    /// like), posts answered with `answer`.
    async fn lane(
        tag: &str,
        toml: &str,
        thread: Option<&str>,
        origin: Option<&str>,
        answer: Posted,
    ) -> (Rig, impl Sized) {
        let (store, writer, dir): (Store, _, _) = crate::store::tests::open_temp(tag);
        let config = crate::config::parse(&format!(
            "{toml}[discord]\nowner = \"100000000000000001\"\nchannels = [\"{ROOM}\"]\n"
        ))
        .unwrap();
        let input = OpenInput {
            key: "a-1".into(),
            title: "Alerts".into(),
            brief: Some("Watch it".into()),
            model: Some("fake/primary".into()),
            cwd: Some(dir.display().to_string()),
            thread: thread.map(|t| format!("discord:{t}")),
            origin: origin.map(str::to_string),
            checks: json!([{ "kind": "command", "argv": ["true"] }]),
            ..OpenInput::default()
        };
        let valid = record::validate(&input, &config.lanes).unwrap();
        let mut rec =
            Lanes::<crate::host::headless::Headless>::build(&valid, &config, "run".into());
        rec.state = State::Running;
        let fake = Arc::new(Fake {
            answer,
            posts: Mutex::new(Vec::new()),
        });
        let emitted = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&emitted);
        let (_, watched) = watch::channel(Arc::new(config.clone()));
        let lanes = Lanes::new(Env {
            config: watched,
            omp: Omp::new(),
            event_stream: crate::jobs::Stream::new(
                store.clone(),
                Arc::new(tokio::sync::Notify::new()),
            ),
            store,
            state_dir: dir.to_path_buf(),
            events: Arc::new(move |e| sink.lock().unwrap().push(e)),
            make: Box::new(|_, _, _| panic!("alerts start no sessions")),
            bridge_link: Arc::new(|| panic!("alerts start no bridge")),
            lead_live: Arc::new(|| false),
            lead_nudge: Arc::new(|| panic!("alerts do not nudge the lead")),
            threads: Arc::clone(&fake) as Arc<dyn Threads>,
        });
        lanes.save(&rec, None, Some("opened".into())).await.unwrap();
        (
            Rig {
                lanes,
                fake,
                emitted,
                config,
            },
            (writer, dir),
        )
    }

    impl Rig {
        fn posts(&self) -> Vec<(String, String)> {
            self.fake.posts.lock().unwrap().clone()
        }

        /// The one event emitted, as the hub stores and routes it.
        fn event(&self) -> crate::store::NewEvent {
            let emitted = self.emitted.lock().unwrap();
            assert_eq!(emitted.len(), 1, "one event per alert");
            hub_post(emitted[0].clone(), &self.config, 5)
        }
    }

    #[tokio::test]
    async fn recovering_reopen_failure_posts_one_terminal_notice() {
        use super::super::replies::Reply;
        use super::super::startup::Ownership;
        use crate::host::StartError;
        use crate::host::startup::{Begin, Cleanup, Recovery, StartupOutcome, StartupStage};

        // The same terminal dispatch is used for failed startup and later failed reopen
        // completion. Begin at the acknowledged retry without waiting for OMP to time out.
        for startup in [true, false] {
            let (rig, _keep) = lane(
                "alert-reopen-failure",
                EN,
                Some(THREAD),
                None,
                Posted::Confirmed,
            )
            .await;
            let (mut rec, rev) = rig.lanes.load("a-1").await.unwrap();
            rec.startup_cleanup = Some(Cleanup::LocalReaped);
            let rev = rig.lanes.save(&rec, Some(rev), None).await.unwrap();
            let recovery = Recovery {
                store: &rig.lanes.env.store,
                target: "lane:a-1",
            };
            recovery.begin("session-id", Begin::Reset).await.unwrap();
            let delay = recovery
                .retry(&StartError::Startup {
                    stage: StartupStage::Ready,
                    outcome: StartupOutcome::Timeout,
                    cleanup: Cleanup::LocalReaped,
                    detail: "first resume timed out".into(),
                })
                .await
                .unwrap()
                .unwrap();
            let episode = recovery.read().await.unwrap().unwrap();
            let (first, answer) = tokio::sync::oneshot::channel();
            let mut reply = Reply::new(first);
            reply.begun = true;
            reply.recovering("a-1", &episode, delay).unwrap();
            assert!(answer.await.unwrap().starts_with("recovering:"));

            let reason = "resume refused";
            let why = if startup {
                let ownership =
                    Ownership::ResumeExisting(("session-id".into(), "session-file".into()));
                rig.lanes
                    .start_failed(
                        rec,
                        rev,
                        &ownership,
                        StartError::Refused(reason.into()),
                        &mut reply,
                    )
                    .await
            } else {
                reason.to_string()
            };
            reply.finish(&rig.lanes, "a-1", Err(why)).await;
            let posts = rig.posts();
            assert_eq!(posts.len(), 1, "{posts:?}");
            assert_eq!(posts[0].0, THREAD);
            assert!(posts[0].1.contains("Its start is on hold."), "{posts:?}");
            assert!(posts[0].1.contains(reason), "{posts:?}");
            assert!(
                posts[0].1.contains("the work and worktree are kept"),
                "{posts:?}"
            );
            assert_eq!(rig.event().destinations, NOWHERE);
            assert_eq!(rig.lanes.load("a-1").await.unwrap().0.state, State::Held);
        }
    }

    #[tokio::test]
    async fn an_urgent_alert_goes_to_the_lanes_thread_not_the_home_room() {
        let (rig, _keep) = lane("alert-thread", EN, Some(THREAD), None, Posted::Confirmed).await;
        rig.lanes.alert("a-1", "start held", "pinned x", true).await;
        assert_eq!(
            rig.posts(),
            [(THREAD.to_string(), "a-1: Its start is on hold.".to_string())]
        );
        let event = rig.event();
        assert_eq!(event.destinations, NOWHERE);
        assert_eq!(event.text, "a-1: Its start is on hold.");
        let detail = crate::jobs::event::field(event.fields.as_deref(), "detail");
        assert_eq!(detail.as_deref(), Some("pinned x"));
    }

    #[tokio::test]
    async fn a_lane_without_a_thread_posts_in_the_room_it_started_from() {
        let origin = format!("discord:{ROOM}/100000000000000099");
        let (rig, _keep) = lane("alert-origin", EN, None, Some(&origin), Posted::Confirmed).await;
        rig.lanes.alert("a-1", "start held", "why", true).await;
        assert_eq!(rig.posts()[0].0, ROOM);
        assert_eq!(rig.event().destinations, NOWHERE);
    }

    #[tokio::test]
    async fn the_home_room_gets_it_when_the_lane_has_no_room_or_the_post_fails() {
        let (rig, _keep) = lane("alert-none", EN, None, None, Posted::Confirmed).await;
        rig.lanes.alert("a-1", "start held", "why", true).await;
        assert_eq!(rig.posts(), NO_POSTS);
        assert_eq!(rig.event().destinations, [HOME_DESTINATION]);
        for answer in [
            Posted::Rejected("missing access".into()),
            Posted::Uncertain("timed out".into()),
        ] {
            let (rig, _keep) = lane("alert-failed", EN, Some(THREAD), None, answer).await;
            rig.lanes.alert("a-1", "start held", "why", true).await;
            assert_eq!(rig.posts().len(), 1);
            assert_eq!(rig.event().destinations, [HOME_DESTINATION]);
        }
    }

    #[tokio::test]
    async fn an_alert_about_a_failed_thread_post_skips_the_thread() {
        let (rig, _keep) = lane("alert-home", EN, Some(THREAD), None, Posted::Confirmed).await;
        rig.lanes
            .alert_home("a-1", "report not posted", "report a-1#2: 403", true)
            .await;
        assert_eq!(rig.posts(), NO_POSTS);
        assert_eq!(rig.event().destinations, [HOME_DESTINATION]);
    }

    /// A lane with no thread has nowhere to post the last words of a turn that made no report:
    /// Cataly hears them with its next wake, unmarked by any thread, and the owner's room gets no
    /// post.
    #[tokio::test]
    async fn a_lane_without_a_thread_hands_its_last_words_to_cataly() {
        let origin = format!("discord:{ROOM}/100000000000000099");
        let (rig, _keep) = lane(
            "words-threadless",
            EN,
            None,
            Some(&origin),
            Posted::Confirmed,
        )
        .await;
        let turn = super::super::life::Turn {
            after: 0,
            until: crate::sys::now_ms(),
            words: "Waiting on the deploy window.".into(),
        };
        rig.lanes.turn_words("a-1", turn).await;
        assert_eq!(rig.posts(), NO_POSTS);
        let event = rig.event();
        assert_eq!(event.kind, "work.message");
        assert!(!event.urgent, "it waits for Cataly's next wake");
        let field = |name| crate::jobs::event::field(event.fields.as_deref(), name);
        assert_eq!(field("turn").as_deref(), Some("ended"));
        assert_eq!(field("thread"), None);
        assert_eq!(event.body.as_deref(), Some("Waiting on the deploy window."));
    }

    /// `[lanes] owner_alerts = false` keeps non-urgent notices from the owner and marks them for
    /// the lead instead; urgent ones still reach the owner's room.
    #[tokio::test]
    async fn owner_alerts_off_sends_non_urgent_alerts_to_the_lead() {
        let off = "[hub]\nlanguage = \"en\"\n[lanes]\nowner_alerts = false\n";
        let (rig, _keep) = lane("alert-quiet", off, Some(THREAD), None, Posted::Confirmed).await;
        rig.lanes
            .alert("a-1", "goal not set", "refused", false)
            .await;
        assert_eq!(rig.posts(), NO_POSTS);
        let quiet = rig.event();
        assert_eq!(quiet.destinations, NOWHERE);
        let to = |e: &crate::store::NewEvent| crate::jobs::event::field(e.fields.as_deref(), "to");
        assert_eq!(to(&quiet).as_deref(), Some("lead"));
        rig.emitted.lock().unwrap().clear();
        rig.lanes.alert("a-1", "start held", "why", true).await;
        assert_eq!(rig.posts().len(), 1, "an urgent one reaches the thread");
        let urgent = rig.event();
        assert_eq!(urgent.destinations, NOWHERE);
        assert_eq!(to(&urgent).as_deref(), Some("owner"));
    }

    /// The owner reads plain words in his language; the facts stay in the event log.
    #[tokio::test]
    async fn a_korean_owner_reads_the_alert_in_plain_korean() {
        let (rig, _keep) = lane(
            "alert-ko",
            "[hub]\nlanguage = \"ko\"\n",
            Some(THREAD),
            None,
            Posted::Confirmed,
        )
        .await;
        rig.lanes
            .alert("a-1", "held by a dialog", "select 01a230cd", true)
            .await;
        let posted = &rig.posts()[0].1;
        assert_eq!(*posted, "a-1: 확인 창의 답을 기다리고 있습니다.");
        let event = rig.event();
        assert_eq!(event.text, *posted);
        let detail = crate::jobs::event::field(event.fields.as_deref(), "detail").unwrap();
        assert_eq!(detail, "select 01a230cd");
        rig.emitted.lock().unwrap().clear();
        rig.lanes
            .alert("a-1", "goal not set", "goal not set: refused", true)
            .await;
        assert_eq!(
            rig.posts()[1].1,
            "a-1: OMP가 목표를 받지 않아 목표 없이 진행합니다."
        );
    }

    /// The cost cap's words keep the ways to go on, each on its own line under the 400-character
    /// cut of a post, with the longest work session key.
    #[test]
    fn the_cost_cap_alert_keeps_its_steps_with_a_long_key() {
        let key = "k".repeat(61);
        for language in [Language::Korean, Language::English] {
            let words = said(&key, "cost cap reached").into_words(language);
            assert_eq!(words.lines().count(), 3, "{words}");
            assert!(
                words.lines().all(|l| l.chars().count() < TEXT_MAX),
                "{words}"
            );
            for step in ["session.maxCost", "--max-cost", "cataly config reload"] {
                assert!(words.contains(step), "{step}: {words}");
            }
        }
    }
}

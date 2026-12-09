//! The ops room against a Discord stand-in that records every create, edit and pin.

use super::*;
use crate::store::tests::open_temp;

#[derive(Default)]
struct Fake {
    calls: Mutex<Vec<(String, String)>>,
    next: Mutex<u64>,
    /// Pins still to refuse for lack of the permission.
    refuse: Mutex<u32>,
    /// What Discord shows as pinned.
    shown: Mutex<Option<bool>>,
    /// The message of each edit that sent the board's images again.
    uploads: Mutex<Vec<String>>,
}

impl Fake {
    fn calls(&self) -> Vec<(String, String)> {
        self.calls.lock().unwrap().clone()
    }
    fn count(&self, what: &str) -> usize {
        self.calls()
            .iter()
            .filter(|(c, _)| c.starts_with(what))
            .count()
    }
}

impl Board for Fake {
    fn board_find<'a>(
        &'a self,
        _c: &'a str,
        _before: Option<&'a str>,
    ) -> BoxFut<'a, Result<crate::lanes::board::Found, String>> {
        let found = self.calls().into_iter().rev().find_map(|(call, body)| {
            call.strip_prefix("create ")
                .filter(|_| body.contains("ops:refresh"))
                .map(|id| crate::lanes::board::Found::Message(id.to_owned()))
        });
        Box::pin(async move { Ok(found.unwrap_or(crate::lanes::board::Found::Absent)) })
    }
    fn board_create<'a>(
        &'a self,
        _c: &'a str,
        text: &'a str,
        _n: &'a str,
    ) -> BoxFut<'a, Result<String, (bool, String)>> {
        let mut next = self.next.lock().unwrap();
        *next += 1;
        let id = format!("70000000000000{:04}", *next);
        self.calls
            .lock()
            .unwrap()
            .push((format!("create {id}"), text.into()));
        Box::pin(async move { Ok(id) })
    }
    fn board_edit<'a>(
        &'a self,
        _c: &'a str,
        m: &'a str,
        text: &'a str,
        upload: bool,
    ) -> BoxFut<'a, Result<(), String>> {
        self.calls
            .lock()
            .unwrap()
            .push((format!("edit {m}"), text.into()));
        if upload {
            self.uploads.lock().unwrap().push(m.to_string());
        }
        Box::pin(async { Ok(()) })
    }
    fn board_pin<'a>(&'a self, _c: &'a str, m: &'a str) -> BoxFut<'a, Result<(), (bool, String)>> {
        self.calls
            .lock()
            .unwrap()
            .push((format!("pin {m}"), String::new()));
        let mut refuse = self.refuse.lock().unwrap();
        let result = if *refuse > 0 {
            *refuse -= 1;
            Err((true, "403 Missing Permissions (50013)".to_string()))
        } else {
            Ok(())
        };
        Box::pin(async move { result })
    }
    fn board_is_pinned<'a>(&'a self, _c: &'a str, m: &'a str) -> BoxFut<'a, Option<bool>> {
        self.calls
            .lock()
            .unwrap()
            .push((format!("check {m}"), String::new()));
        let shown = *self.shown.lock().unwrap();
        Box::pin(async move { shown })
    }
}

const MIN: i64 = 60_000;
const START: i64 = 1_800_000_000_000;

fn event(kind: &str, job: &str, at: i64, fields: Option<&str>) -> EventRecord {
    EventRecord {
        id: at,
        at_ms: at,
        job: job.into(),
        subject: job.into(),
        kind: kind.into(),
        severity: "warning".into(),
        text: format!("{job} {kind}"),
        body: None,
        body_path: None,
        urgent: false,
        dry: false,
        fields: fields.map(str::to_string),
    }
}

fn job(name: &str, failures: i64) -> JobView {
    JobView {
        name: name.into(),
        kind: "backup".into(),
        trigger: "every 30m".into(),
        enabled: true,
        dry_run: false,
        state: "waiting for trigger".into(),
        held: false,
        consumed: false,
        needs_ack: false,
        next_due_ms: None,
        skipped: 0,
        error_streak: failures,
        last_good_ms: None,
        last_error: Some("git push failed".into()),
        destinations: vec!["cataly-ops".into()],
        last_run: None,
    }
}

struct Room {
    store: Store,
    fake: Fake,
    settings: OpsSettings,
    media: Media,
    pin: Mutex<PinTrack>,
    _keep: (crate::store::WriterHandle, crate::sys::fs::tests::Scratch),
}

impl Room {
    fn new(tag: &str) -> Self {
        let (store, handle, dir) = open_temp(tag);
        Self {
            store,
            fake: Fake::default(),
            settings: OpsSettings::default(),
            media: Media::default(),
            pin: Mutex::default(),
            _keep: (handle, dir),
        }
    }

    async fn at(
        &self,
        now: i64,
        panel: Panel,
        events: Vec<EventRecord>,
        jobs: &[JobView],
        lang: Language,
    ) -> Option<i64> {
        self.pass(now, panel, events, jobs, lang, false).await
    }

    /// A pass; `force` as after the owner's 🔄.
    async fn pass(
        &self,
        now: i64,
        panel: Panel,
        events: Vec<EventRecord>,
        jobs: &[JobView],
        lang: Language,
        force: bool,
    ) -> Option<i64> {
        self.with_media(&self.media)
            .pass(now, panel, events, jobs, lang, force)
            .await
    }

    /// The room with `media` as the images the panel and alerts upload.
    fn with_media<'a>(&'a self, media: &'a Media) -> WithMedia<'a> {
        WithMedia { room: self, media }
    }

    /// The panel's board record version: one per stored change.
    async fn version(&self) -> i64 {
        docs::get::<Post>(&self.store, BOARD, "panel:100000000000000012")
            .await
            .unwrap()
            .map_or(0, |(_, v)| v)
    }
}

/// A room's pass with given images, so a test can upload the owner's own.
struct WithMedia<'a> {
    room: &'a Room,
    media: &'a Media,
}

impl WithMedia<'_> {
    async fn pass(
        &self,
        now: i64,
        panel: Panel,
        events: Vec<EventRecord>,
        jobs: &[JobView],
        lang: Language,
        force: bool,
    ) -> Option<i64> {
        let room = self.room;
        let turn = Turn {
            store: &room.store,
            board: &room.fake,
            settings: &room.settings,
            lang,
            dest: "cataly-ops",
            channel: "100000000000000012",
            now,
            version: "0.1.1",
            pin: &room.pin,
            media: self.media,
        };
        turn.run(panel, events, jobs, force).await
    }
}

/// The panel with every moving number shifted by pass `i`: load, free memory and disk, a usage
/// share and its reset time.
fn drifting(i: i64) -> Panel {
    let mut p = render::tests::sample();
    let f = f64::from(i32::try_from(i).unwrap());
    p.host.load = Some(38.0 + f64::from(i32::try_from(i % 7).unwrap()) * 5.0);
    p.host.memory_free = Some(62.0 - f / 8.0);
    p.host.disk_free_gb = Some(210.4 - f / 2.0);
    let usage = &mut p.limits.as_mut().unwrap()[0];
    usage.percent = Some(40.0 + f / 4.0);
    usage.reset_ms = Some(START + HOUR_MS + i * 1000);
    p
}

/// A panel pass every 30 s for an hour (R2): numbers that move on their own edit the panel once a
/// quarter hour, while a count that changes is shown within the minute.
#[tokio::test]
async fn moving_numbers_edit_the_panel_once_a_quarter_hour() {
    let room = Room::new("ops-quiet");
    let ko = Language::Korean;
    let mut edits_at = Vec::new();
    for i in 0..120 {
        let now = START + i * MIN / 2;
        let mut p = drifting(i);
        if i >= 40 {
            p.people.running = 3;
        }
        let before = room.fake.count("edit");
        room.at(now, p, Vec::new(), &[], ko).await;
        if room.fake.count("edit") > before {
            edits_at.push((now - START) / MIN);
        }
    }
    let versions = room.version().await;
    eprintln!("board versions in the hour: {versions}, edits at minutes {edits_at:?}");
    assert_eq!(room.fake.count("create"), 1);
    assert_eq!(edits_at, [15, 20, 35, 50], "the count change at minute 20");
    // Created (pending, then posted) and four edits.
    assert_eq!(versions, 6);
    let last = room.fake.calls().last().unwrap().1.clone();
    assert!(last.contains("진행 3"), "{last}");
    assert!(last.contains("160 GB"), "the numbers of minute 50: {last}");
}

/// 🔄 shows numbers that alone would wait for the quarter hour, still at most once a minute.
#[tokio::test]
async fn refresh_shows_moving_numbers_within_the_minute() {
    let room = Room::new("ops-refresh");
    let ko = Language::Korean;
    room.at(START, drifting(0), Vec::new(), &[], ko).await;
    let due = room.at(START + MIN, drifting(2), Vec::new(), &[], ko).await;
    assert_eq!(due, Some(START + 15 * MIN), "numbers alone wait");
    assert_eq!(room.fake.count("edit"), 0);
    room.pass(START + MIN, drifting(2), Vec::new(), &[], ko, true)
        .await;
    assert_eq!(room.fake.count("edit"), 1);
    let due = room
        .pass(START + MIN + 1000, drifting(3), Vec::new(), &[], ko, true)
        .await;
    assert_eq!(
        due,
        Some(START + 2 * MIN),
        "a refresh within the minute waits"
    );
    assert_eq!(room.fake.count("edit"), 1);
}

fn panel_with(load: f64) -> Panel {
    let mut p = render::tests::sample();
    p.limits = Some(Vec::new());
    p.host.load = Some(load);
    p
}

/// Failed refreshes keep the numbers and name their age without another edit on every pass.
#[tokio::test]
async fn stale_usage_is_dated_until_refreshed() {
    let fetched_ms = START - 1000;
    let at = format!("<t:{}:f>", fetched_ms / 1000);
    for (lang, warning, no_data, no_limits) in [
        (
            Language::Korean,
            "⚠️ 갱신 실패 · 사용량 캐시 기준:",
            "사용량 정보 없음",
            "보고된 한도 없음",
        ),
        (
            Language::English,
            "⚠️ Refresh failed · cached usage as of",
            "no usage data",
            "no limits reported",
        ),
    ] {
        let room = Room::new("ops-stale-quota");
        let panel = render::tests::sample();
        room.at(START, panel.clone(), Vec::new(), &[], lang).await;
        let calls = room.fake.calls();
        let fresh = &calls
            .iter()
            .find(|(c, _)| c.starts_with("create"))
            .unwrap()
            .1;
        assert!(!fresh.contains(warning) && !fresh.contains(&at), "{fresh}");
        let mut stale = panel.clone();
        stale.stale_usage_ms = Some(fetched_ms);
        room.at(START + 6 * MIN, stale.clone(), Vec::new(), &[], lang)
            .await;
        assert_eq!(room.fake.count("edit"), 1);
        let calls = room.fake.calls();
        let body = &calls.iter().find(|(c, _)| c.starts_with("edit")).unwrap().1;
        assert!(body.contains(&format!("{warning} {at}")), "{body}");
        assert!(
            body.contains("**anthropic**") && body.contains("64%"),
            "{body}"
        );

        for minute in [7, 8, 21] {
            room.at(START + minute * MIN, stale.clone(), Vec::new(), &[], lang)
                .await;
        }
        assert_eq!(room.fake.count("create"), 1);
        assert_eq!(room.fake.count("edit"), 1);
        room.at(START + 22 * MIN, panel.clone(), Vec::new(), &[], lang)
            .await;
        assert_eq!(room.fake.count("edit"), 2);
        let calls = room.fake.calls();
        let body = &calls
            .iter()
            .rfind(|(c, _)| c.starts_with("edit"))
            .unwrap()
            .1;
        assert!(!body.contains(warning) && !body.contains(&at), "{body}");

        // A cached empty report is different from having no report at all.
        stale.limits = Some(Vec::new());
        let body = render::panel(&stale, lang, "x").to_string();
        assert!(body.contains(no_limits) && body.contains(&at), "{body}");
        let mut absent = panel;
        absent.limits = None;
        let body = render::panel(&absent, lang, "x").to_string();
        assert!(body.contains(no_data), "{body}");
        assert!(
            !body.contains(no_limits) && !body.contains(warning),
            "{body}"
        );
    }
}

/// The panel is created once with its banner and pinned, then edited in place on change and at
/// most once a minute.
#[tokio::test]
async fn panel_created_once_then_edited_at_most_once_a_minute() {
    let room = Room::new("ops-panel");
    let ko = Language::Korean;
    let ready = || panel_with(40.0);
    room.at(START, ready(), Vec::new(), &[], ko).await;
    let calls = room.fake.calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(calls[0].0.starts_with("create"));
    assert!(calls[0].1.contains("attachment://panel-banner.jpg"));
    assert!(!calls[0].1.contains("attachment://panel-thumb.jpg"));
    assert!(calls[0].1.contains("Cataly 상황판"));
    assert!(calls[1].0.starts_with("pin"), "pinned after the create");
    let id = calls[0].0.trim_start_matches("create ").to_string();
    // Unchanged: nothing; changed within the minute: due later, nothing sent.
    room.at(START + 20_000, ready(), Vec::new(), &[], ko).await;
    let busy = || {
        let mut p = panel_with(40.0);
        p.host.sessions = 5;
        p
    };
    let due = room.at(START + 30_000, busy(), Vec::new(), &[], ko).await;
    assert_eq!(due, Some(START + MIN));
    assert_eq!(room.fake.calls().len(), 2);
    room.at(START + MIN, busy(), Vec::new(), &[], ko).await;
    let calls = room.fake.calls();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[2].0, format!("edit {id}"), "edited, not recreated");
    assert!(calls[2].1.contains("세션 5"));
    assert_eq!(room.fake.count("create"), 1);
}

/// The owner's image is uploaded with the panel's create, and an image replaced later is uploaded
/// to the same panel once the minute allows; an image of the embedded name alone leaves the body
/// as it was.
#[tokio::test]
async fn a_changed_panel_image_is_uploaded_to_the_existing_panel() {
    let room = Room::new("ops-media");
    let ko = Language::Korean;
    let ready = || panel_with(40.0);
    room.at(START, ready(), Vec::new(), &[], ko).await;
    let created = room.fake.calls()[0].1.clone();
    assert!(created.contains("attachment://panel-banner.jpg"));
    let dir = crate::sys::fs::tests::scratch("ops-media-banner");
    let file = dir.join("banner.jpg");
    std::fs::write(&file, b"\xFF\xD8\xFF\xE0a banner of the owner's").unwrap();
    let (custom, complaints) = Media::load(&OpsSettings {
        banner: Some(file.clone()),
        ..OpsSettings::default()
    });
    assert!(complaints.is_empty(), "{complaints:?}");
    // The name and so the body stay as they were: the images alone changed.
    let due = room
        .with_media(&custom)
        .pass(START + 30_000, ready(), Vec::new(), &[], ko, false)
        .await;
    assert_eq!(due, Some(START + MIN), "within the minute");
    assert_eq!(room.fake.count("edit"), 0);
    room.with_media(&custom)
        .pass(START + MIN, ready(), Vec::new(), &[], ko, false)
        .await;
    let calls = room.fake.calls();
    let (call, text) = calls.last().unwrap();
    assert!(call.starts_with("edit "), "{call}");
    assert_eq!(text, &created, "the body is unchanged");
    assert_eq!(*room.fake.uploads.lock().unwrap(), [call[5..].to_string()]);
    // The same images again: nothing to upload.
    room.with_media(&custom)
        .pass(START + 2 * MIN, ready(), Vec::new(), &[], ko, false)
        .await;
    assert_eq!(room.fake.count("edit"), 1);
    // The panel shows the banner alone: a thumbnail of the owner's changes nothing for it.
    let thumb = dir.join("thumb.png");
    std::fs::write(&thumb, b"\x89PNG\r\n\x1a\n\x00a thumbnail").unwrap();
    let (both, _) = Media::load(&OpsSettings {
        banner: Some(file.clone()),
        thumbnail: Some(thumb),
        ..OpsSettings::default()
    });
    let due = room
        .with_media(&both)
        .pass(START + 3 * MIN, ready(), Vec::new(), &[], ko, false)
        .await;
    assert_eq!(due, None, "the panel's image did not change");
    assert_eq!(room.fake.count("edit"), 1);
}

/// An image the hub cannot use falls back to the embedded one, and the reason is kept so it is
/// logged once rather than on every pass; reverting to defaults or a working file clears it.
#[tokio::test]
async fn a_bad_panel_image_is_told_once() {
    let ops = Ops::default();
    let dir = crate::sys::fs::tests::scratch("ops-bad-image");
    let file = dir.join("banner.png");
    std::fs::write(&file, b"not an image").unwrap();
    let settings = OpsSettings {
        banner: Some(file.clone()),
        ..OpsSettings::default()
    };
    assert_eq!(ops.media(&settings).await.banner.digest(), "");
    let told = ops.images.lock().unwrap().clone();
    let told = told.expect("a reason is kept");
    assert!(told.contains("not a PNG or JPEG image"), "{told}");
    assert!(told.contains("banner.png"), "{told}");
    ops.media(&settings).await;
    assert_eq!(ops.images.lock().unwrap().as_deref(), Some(told.as_str()));
    assert_eq!(*ops.media(&OpsSettings::default()).await, Media::default());
    assert_eq!(*ops.images.lock().unwrap(), None, "image unset");
    assert_eq!(*ops.media(&settings).await, Media::default());
    assert_eq!(ops.images.lock().unwrap().as_deref(), Some(told.as_str()));
    std::fs::write(&file, b"\x89PNG\r\n\x1a\n\x00").unwrap();
    assert_ne!(ops.media(&settings).await.banner.digest(), "");
    assert_eq!(*ops.images.lock().unwrap(), None, "used again");
}

/// The owner's image is read once and kept while its file stays as it was on disk; a file
/// replaced there is read again on the next pass.
#[tokio::test]
async fn an_unchanged_panel_image_is_not_read_again() {
    const FIRST: &[u8] = b"\x89PNG\r\n\x1a\n first";
    const SECOND: &[u8] = b"\x89PNG\r\n\x1a\n the second, longer";
    let ops = Ops::default();
    let dir = crate::sys::fs::tests::scratch("ops-kept-image");
    let file = dir.join("banner.png");
    std::fs::write(&file, FIRST).unwrap();
    let settings = OpsSettings {
        banner: Some(file.clone()),
        ..OpsSettings::default()
    };
    let first = ops.media(&settings).await;
    assert_eq!(first.banner.bytes.as_ref(), FIRST);
    assert!(
        Arc::ptr_eq(&first, &ops.media(&settings).await),
        "an unchanged file is not read again"
    );
    std::fs::write(&file, SECOND).unwrap();
    let replaced = ops.media(&settings).await;
    assert_eq!(replaced.banner.bytes.as_ref(), SECOND);
    assert_ne!(replaced.banner.digest(), first.banner.digest());
}

/// An alert uses the owner's thumbnail; its resolved card shows the same image, already on the
/// post, so the edit sends no files.
#[tokio::test]
async fn an_alert_uses_the_owner_s_thumbnail() {
    let room = Room::new("ops-alert-image");
    let ko = Language::Korean;
    let dir = crate::sys::fs::tests::scratch("ops-alert-thumb");
    let file = dir.join("thumb.png");
    std::fs::write(&file, b"\x89PNG\r\n\x1a\n\x00a thumbnail").unwrap();
    let (media, complaints) = Media::load(&OpsSettings {
        thumbnail: Some(file),
        ..OpsSettings::default()
    });
    assert!(complaints.is_empty(), "{complaints:?}");
    let alert = event(
        "host.low",
        "health",
        START,
        Some(r#"{"cause":"memory","detail":"free memory below 10%"}"#),
    );
    room.with_media(&media)
        .pass(START, panel_with(40.0), vec![alert], &[], ko, false)
        .await;
    let calls = room.fake.calls();
    let (created, text) = calls
        .iter()
        .find(|(c, t)| c.starts_with("create") && !t.contains("Cataly 상황판"))
        .unwrap();
    let body: Value = serde_json::from_str(text).unwrap();
    assert_eq!(
        body["embeds"][0]["thumbnail"]["url"],
        "attachment://panel-thumb.png"
    );
    let id = created.trim_start_matches("create ").to_string();
    let clear = event("host.cleared", "health", START + 9 * MIN, None);
    room.with_media(&media)
        .pass(
            START + 9 * MIN,
            panel_with(40.0),
            vec![clear],
            &[],
            ko,
            false,
        )
        .await;
    assert!(
        room.fake.uploads.lock().unwrap().is_empty(),
        "the post already shows this image"
    );
    let resolved = room
        .fake
        .calls()
        .into_iter()
        .find(|(c, _)| *c == format!("edit {id}"))
        .unwrap();
    let body: Value = serde_json::from_str(&resolved.1).unwrap();
    assert_eq!(
        body["embeds"][0]["thumbnail"]["url"],
        "attachment://panel-thumb.png"
    );
}

/// A thumbnail replaced between an alert's post and its resolve is uploaded with the edit, and the
/// resolved card names the image in use now.
#[tokio::test]
async fn a_changed_thumbnail_reaches_a_resolved_alert() {
    let room = Room::new("ops-alert-image-changed");
    let ko = Language::Korean;
    let dir = crate::sys::fs::tests::scratch("ops-alert-thumb-changed");
    let first = dir.join("first.png");
    let second = dir.join("second.jpg");
    std::fs::write(&first, b"\x89PNG\r\n\x1a\n\x00the first").unwrap();
    std::fs::write(&second, b"\xFF\xD8\xFF\xE0the second").unwrap();
    let load = |file: &std::path::Path| {
        Media::load(&OpsSettings {
            thumbnail: Some(file.to_path_buf()),
            ..OpsSettings::default()
        })
        .0
    };
    let alert = event(
        "host.low",
        "health",
        START,
        Some(r#"{"cause":"memory","detail":"free memory below 10%"}"#),
    );
    room.with_media(&load(&first))
        .pass(START, panel_with(40.0), vec![alert], &[], ko, false)
        .await;
    let created = room.fake.calls()[0].1.clone();
    assert!(created.contains("attachment://panel-thumb.png"));
    let id = room.fake.calls()[0]
        .0
        .trim_start_matches("create ")
        .to_string();
    let clear = event("host.cleared", "health", START + 9 * MIN, None);
    room.with_media(&load(&second))
        .pass(
            START + 9 * MIN,
            panel_with(40.0),
            vec![clear],
            &[],
            ko,
            false,
        )
        .await;
    assert_eq!(
        *room.fake.uploads.lock().unwrap(),
        std::slice::from_ref(&id)
    );
    let resolved = room
        .fake
        .calls()
        .into_iter()
        .find(|(c, _)| *c == format!("edit {id}"))
        .unwrap();
    let body: Value = serde_json::from_str(&resolved.1).unwrap();
    assert_eq!(
        body["embeds"][0]["thumbnail"]["url"],
        "attachment://panel-thumb.jpg"
    );
}

/// With no thumbnail configured, an alert and its resolve are the plain edits they always were:
/// the embedded image is uploaded once with the post and never again.
#[tokio::test]
async fn an_unset_thumbnail_uploads_nothing_on_resolve() {
    let room = Room::new("ops-alert-image-stock");
    let ko = Language::Korean;
    let alert = event(
        "host.low",
        "health",
        START,
        Some(r#"{"cause":"memory","detail":"free memory below 10%"}"#),
    );
    room.at(START, panel_with(40.0), vec![alert], &[], ko).await;
    let created = room.fake.calls()[0].1.clone();
    assert!(created.contains("attachment://panel-thumb.jpg"));
    let id = room.fake.calls()[0]
        .0
        .trim_start_matches("create ")
        .to_string();
    let clear = event("host.cleared", "health", START + 9 * MIN, None);
    room.at(START + 9 * MIN, panel_with(40.0), vec![clear], &[], ko)
        .await;
    assert!(
        room.fake.uploads.lock().unwrap().is_empty(),
        "no files on a plain edit"
    );
    assert!(
        room.fake
            .calls()
            .iter()
            .any(|(c, t)| *c == format!("edit {id}") && t.contains("✅ 해결됨 · "))
    );
}

/// An alert record written before the owner could set images loads as the embedded thumbnail, so
/// its resolve is the plain edit it always was.
#[test]
fn an_alert_record_from_before_the_images_loads_as_the_embedded_thumbnail() {
    let alert: Alert = serde_json::from_str(
        r#"{"title":"t","detail":"d","opened_ms":1,"message":"700000000000000001",
            "resolved_ms":null}"#,
    )
    .unwrap();
    assert_eq!(alert.thumb, "");
    assert_eq!(alert.thumb, Media::default().thumbnail.digest());
}

/// A pin refused for lack of the permission is noted once in the last line and logged once, tried
/// again at most once an hour, and pinned once when the permission arrives.
#[tokio::test]
async fn refused_pin_is_retried_hourly_until_it_works() {
    let room = Room::new("ops-pin-refused");
    let ko = Language::Korean;
    let ready = || panel_with(40.0);
    *room.fake.refuse.lock().unwrap() = u32::MAX;
    room.at(START, ready(), Vec::new(), &[], ko).await;
    assert_eq!(room.fake.count("pin"), 1, "tried right after the create");
    // The next edit carries the note; no new try within the hour.
    room.at(START + MIN, ready(), Vec::new(), &[], ko).await;
    let calls = room.fake.calls();
    let edit = calls.last().unwrap();
    assert!(edit.0.starts_with("edit"), "{calls:?}");
    assert_eq!(
        edit.1
            .matches("고정 안 됨: 봇에 메시지 고정 권한이 없어요")
            .count(),
        1
    );
    for minute in 2..60 {
        room.at(START + minute * MIN, ready(), Vec::new(), &[], ko)
            .await;
    }
    assert_eq!(room.fake.count("pin"), 1);
    // Still refused an hour on: tried once more, logged no more.
    room.at(START + HOUR_MS, ready(), Vec::new(), &[], ko).await;
    assert_eq!(room.fake.count("pin"), 2);
    assert_eq!(room.pin.lock().unwrap().refusals_logged, 1);
    // The permission arrives: the next hourly try pins, and the note goes.
    *room.fake.refuse.lock().unwrap() = 0;
    room.at(START + HOUR_MS + 30 * MIN, ready(), Vec::new(), &[], ko)
        .await;
    assert_eq!(room.fake.count("pin"), 2, "not before the hour");
    room.at(START + 2 * HOUR_MS, ready(), Vec::new(), &[], ko)
        .await;
    assert_eq!(room.fake.count("pin"), 3);
    room.at(START + 2 * HOUR_MS + MIN, ready(), Vec::new(), &[], ko)
        .await;
    let calls = room.fake.calls();
    let edit = calls.last().unwrap();
    assert!(edit.0.starts_with("edit"), "{calls:?}");
    assert!(!edit.1.contains("고정 안 됨"));
    for hour in 3..6 {
        room.at(START + hour * HOUR_MS, ready(), Vec::new(), &[], ko)
            .await;
    }
    assert_eq!(room.fake.count("pin"), 3, "pinned once, then left alone");
    assert_eq!(room.pin.lock().unwrap().refusals_logged, 1);
}

/// After a pin works, an unpin by hand ends the tries for the hub run.
#[tokio::test]
async fn hand_unpin_stops_the_tries() {
    let room = Room::new("ops-pin-unpinned");
    let ko = Language::Korean;
    let ready = || panel_with(40.0);
    *room.fake.shown.lock().unwrap() = Some(true);
    room.at(START, ready(), Vec::new(), &[], ko).await;
    assert_eq!(room.fake.count("pin"), 1);
    room.at(START + HOUR_MS, ready(), Vec::new(), &[], ko).await;
    assert_eq!(room.fake.count("check"), 1, "still pinned");
    *room.fake.shown.lock().unwrap() = Some(false);
    room.at(START + 2 * HOUR_MS, ready(), Vec::new(), &[], ko)
        .await;
    assert_eq!(room.fake.count("check"), 2);
    for hour in 3..8 {
        room.at(START + hour * HOUR_MS, ready(), Vec::new(), &[], ko)
            .await;
    }
    assert_eq!(room.fake.count("pin"), 1, "never pinned again");
    assert_eq!(room.fake.count("check"), 2, "not watched any more");
    let calls = room.fake.calls();
    assert!(calls.iter().all(|(_, body)| !body.contains("고정 안 됨")));
}

/// A low host makes one alert, edited to resolved when it clears; a second one within the hour is
/// not posted; muted alerts are not posted either.
#[tokio::test]
async fn host_low_alert_resolves_in_place() {
    let room = Room::new("ops-alert");
    let ko = Language::Korean;
    let alert = event(
        "host.low",
        "health",
        START,
        Some(r#"{"cause":"memory","detail":"free memory below 10%"}"#),
    );
    room.at(START, panel_with(40.0), vec![alert.clone()], &[], ko)
        .await;
    let calls = room.fake.calls();
    let posts: Vec<&(String, String)> = calls
        .iter()
        .filter(|(c, t)| c.starts_with("create") && !t.contains("Cataly 상황판"))
        .collect();
    assert_eq!(posts.len(), 1, "{calls:?}");
    let body: Value = serde_json::from_str(&posts[0].1).unwrap();
    let embed = &body["embeds"][0];
    assert_eq!(embed["title"], "🧠 메모리 여유가 부족해요");
    assert_eq!(embed["description"], "free memory below 10%");
    assert_eq!(embed["thumbnail"]["url"], "attachment://panel-thumb.jpg");
    assert!(embed.get("image").is_none(), "alerts are small");
    let since = format!("<t:{}:t>", START / 1000);
    assert!(
        embed["fields"][0]["value"]
            .as_str()
            .unwrap()
            .contains(&since)
    );
    let alert_id = posts[0].0.trim_start_matches("create ").to_string();
    // The same alert again changes nothing.
    room.at(START + MIN, panel_with(40.0), vec![alert], &[], ko)
        .await;
    let calm = || panel_with(40.0);
    let clear = event("host.cleared", "health", START + 9 * MIN, None);
    room.at(START + 9 * MIN, calm(), vec![clear], &[], ko).await;
    let edits: Vec<(String, String)> = room
        .fake
        .calls()
        .into_iter()
        .filter(|(c, _)| *c == format!("edit {alert_id}"))
        .collect();
    assert_eq!(edits.len(), 1);
    let body: Value = serde_json::from_str(&edits[0].1).unwrap();
    let title = body["embeds"][0]["title"].as_str().unwrap();
    assert!(title.starts_with("✅ 해결됨 · 🧠"), "{title}");
    let resolved_at = format!("<t:{}:t>", (START + 9 * MIN) / 1000);
    assert!(body.to_string().contains(&resolved_at));
    let creates = room.fake.count("create");
    // Within the hour a new host alert is not posted.
    let again = event("host.low", "health", START + 20 * MIN, None);
    room.at(START + 20 * MIN, calm(), vec![again], &[], ko)
        .await;
    assert_eq!(room.fake.count("create"), creates);
    // Muted: a usage alert opens no post, but the panel still says so.
    let mute = Mute {
        until_ms: Some(START + 2 * HOUR_MS),
    };
    docs::put(&room.store, STATE, MUTE_ID, &mute, None)
        .await
        .unwrap();
    let level = event(
        "quota.level",
        "anthropic#1/five_hour",
        START + 90 * MIN,
        Some(r#"{"provider":"anthropic","percent":"85"}"#),
    );
    room.at(START + 90 * MIN, calm(), vec![level], &[], ko)
        .await;
    assert_eq!(room.fake.count("create"), creates);
    let last = room.fake.calls().last().cloned().unwrap();
    assert!(last.0.starts_with("edit") && last.1.contains("🔕 알림 꺼짐"));
    assert!(last.1.contains("🔋 anthropic 사용량 85%"));
}

/// A limit on its way to run out opens one alert post that says in how long.
#[tokio::test]
async fn a_pace_warning_posts_one_alert() {
    let room = Room::new("ops-pace");
    let before = room.fake.count("create");
    let fields = r#"{"provider":"acme","percent":"60","runs_out_in":"1d2h"}"#;
    let pace = event("quota.pace", "acme#1/week", START, Some(fields));
    room.at(START, panel_with(40.0), vec![pace], &[], Language::English)
        .await;
    let calls = room.fake.calls();
    // The alert is an embed; the panel quotes it too, in its recent lines.
    let post = calls
        .iter()
        .find(|(c, t)| c.starts_with("create") && t.contains("\"embeds\""))
        .unwrap();
    let body: Value = serde_json::from_str(&post.1).unwrap();
    let title = body["embeds"][0]["title"].as_str().unwrap();
    assert!(
        title.contains("acme") && title.contains("60%") && title.contains("1d2h"),
        "{title}"
    );
    assert!(room.fake.count("create") > before);
}

/// A login OMP dropped opens one alert post that names the provider, as a usage level does; an
/// event the ops channel has no alert for opens none.
#[tokio::test]
async fn a_dropped_login_posts_one_alert() {
    let room = Room::new("ops-login");
    let en = Language::English;
    let calm = || panel_with(40.0);
    let other = event("quota.recovered", "acme#1/five", START, None);
    room.at(START, calm(), vec![other], &[], en).await;
    let before = room.fake.count("create");
    let fields = r#"{"provider":"acme","since":"1m"}"#;
    let lost = event(
        "quota.login_expired",
        "login:acme:7",
        START + MIN,
        Some(fields),
    );
    room.at(START + MIN, calm(), vec![lost], &[], en).await;
    assert_eq!(room.fake.count("create"), before + 1);
    let calls = room.fake.calls();
    let post = calls
        .iter()
        .rfind(|(c, _)| c.starts_with("create"))
        .unwrap();
    let body: Value = serde_json::from_str(&post.1).unwrap();
    let title = body["embeds"][0]["title"].as_str().unwrap();
    assert!(title.contains("acme"), "{title}");
}

/// The text display of a recorded panel body that starts with `head`.
fn part(panel: &str, head: &str) -> String {
    let body: Value = serde_json::from_str(panel).unwrap();
    body["components"][0]["components"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["content"].as_str())
        .find(|c| c.starts_with(head))
        .unwrap()
        .to_string()
}

/// A host short of disk under a high load: the alert and the recent line say disk; the panel shows
/// the numbers and stays green, since the alert already tells it; the clear resolves the alert.
#[tokio::test]
async fn a_disk_alert_says_disk_and_the_panel_shows_numbers() {
    let room = Room::new("ops-disk");
    let ko = Language::Korean;
    let mut low = panel_with(172.0);
    low.host.memory_free = Some(75.0);
    low.host.disk_free_gb = Some(3.0);
    let alert = event(
        "host.low",
        "health",
        START,
        Some(r#"{"cause":"disk","detail":"free disk below 16 GB"}"#),
    );
    room.at(START, low, vec![alert], &[], ko).await;
    let calls = room.fake.calls();
    let post = calls
        .iter()
        .find(|(c, t)| c.starts_with("create") && !t.contains("Cataly 상황판"))
        .unwrap();
    let body: Value = serde_json::from_str(&post.1).unwrap();
    assert_eq!(body["embeds"][0]["title"], "💾 디스크 여유가 부족해요");
    let panel = calls
        .iter()
        .rfind(|(_, t)| t.contains("Cataly 상황판"))
        .unwrap();
    let body: Value = serde_json::from_str(&panel.1).unwrap();
    assert_eq!(body["components"][0]["accent_color"], 0x002E_CC71, "green");
    assert!(part(&panel.1, "-# Cataly 상황판").ends_with("\n## 🟢 모두 정상"));
    let host = part(&panel.1, "### 🖥️");
    assert!(
        host.contains("170%") && host.contains("디스크 여유 3 GB") && !host.contains("과부하"),
        "{host}"
    );
    let recent = part(&panel.1, "### 📮");
    assert!(recent.contains("💾 디스크 여유가 부족해요"), "{recent}");
    let clear = event("host.cleared", "health", START + 2 * MIN, None);
    room.at(START + 2 * MIN, panel_with(20.0), vec![clear], &[], ko)
        .await;
    assert!(
        room.fake
            .calls()
            .iter()
            .any(|(c, t)| c.starts_with("edit") && t.contains("✅ 해결됨 · 💾"))
    );
}

/// A job routed here that fails twice opens one alert, resolved when it works again; the English
/// variant reads in English.
#[tokio::test]
async fn job_failing_twice_alerts_once_and_resolves() {
    let room = Room::new("ops-jobs");
    let en = Language::English;
    let quiet = || panel_with(40.0);
    room.at(START, quiet(), Vec::new(), &[job("home", 1)], en)
        .await;
    assert_eq!(room.fake.count("create"), 1, "one failure is no alert");
    room.at(START + MIN, quiet(), Vec::new(), &[job("home", 2)], en)
        .await;
    room.at(START + 2 * MIN, quiet(), Vec::new(), &[job("home", 3)], en)
        .await;
    let calls = room.fake.calls();
    let alert = calls
        .iter()
        .find(|(c, t)| c.starts_with("create") && t.contains("Job failing: home"))
        .cloned()
        .unwrap();
    assert!(alert.1.contains("Failed 2 times in a row."));
    assert_eq!(room.fake.count("create"), 2);
    room.at(START + 3 * MIN, quiet(), Vec::new(), &[job("home", 0)], en)
        .await;
    let id = alert.0.trim_start_matches("create ");
    assert!(
        room.fake
            .calls()
            .iter()
            .any(|(c, t)| *c == format!("edit {id}") && t.contains("✅ Resolved · "))
    );
    let panel = room
        .fake
        .calls()
        .into_iter()
        .rfind(|(_, t)| t.contains("Cataly status"));
    assert!(panel.is_some_and(|(_, t)| t.contains("🔋 Usage")));
}

/// The shapes stock OMP 19.2.1 printed on the owner's machine (account fields left out): every
/// provider shows by the name OMP reports, the extension provider `devin` included.
const OMP_19_2_1: &str = r#"{"generatedAt":1795660240551,"reports":[
  {"provider":"openai-codex","fetchedAt":1795660096970,"limits":[{"id":"openai-codex:primary","label":"7 days",
    "scope":{"provider":"openai-codex","windowId":"7d","shared":true},
    "window":{"id":"7d","label":"7 days","durationMs":604800000,"resetsAt":1795757995000},
    "amount":{"used":100,"limit":100,"remaining":0,"usedFraction":1,"remainingFraction":0,"unit":"percent"},"status":"exhausted"}]},
  {"provider":"anthropic","fetchedAt":1795660229304,"limits":[
    {"id":"anthropic:5h","label":"Claude 5 Hour","scope":{"provider":"anthropic","windowId":"5h","shared":true},
      "window":{"id":"5h","label":"5 Hour","durationMs":18000000,"resetsAt":1795677600000},
      "amount":{"used":6,"limit":100,"remaining":94,"usedFraction":0.06,"remainingFraction":0.94,"unit":"percent"},"status":"ok"},
    {"id":"anthropic:7d","label":"Claude 7 Day","scope":{"provider":"anthropic","windowId":"7d","shared":true},
      "window":{"id":"7d","label":"7 Day","durationMs":604800000,"resetsAt":1795834800000},
      "amount":{"used":83,"limit":100,"remaining":17,"usedFraction":0.83,"remainingFraction":0.17,"unit":"percent"},"status":"ok"},
    {"id":"anthropic:7d:fable","label":"Claude 7 Day (Fable)","scope":{"provider":"anthropic","windowId":"7d","tier":"fable"},
      "window":{"id":"7d","label":"7 Day","durationMs":604800000,"resetsAt":1795834800000},
      "amount":{"used":20,"limit":100,"remaining":80,"usedFraction":0.2,"remainingFraction":0.8,"unit":"percent"},"status":"ok"}]},
  {"provider":"devin","limits":[{"id":"devin:quota:weekly","label":"Weekly Quota",
    "scope":{"provider":"devin","tier":"Max","windowId":"7d"},
    "window":{"id":"7d","label":"Weekly Quota","durationMs":604800000,"resetsAt":1795939200000},
    "amount":{"used":100,"limit":100,"remaining":0,"usedFraction":1,"remainingFraction":0,"unit":"percent"},"status":"exhausted"}]}],
  "accountsWithoutUsage":[],"disabledCredentials":[],"capacity":{}}"#;

/// The 0.1.3 panel on the owner's machine: the lead live on anthropic, `openai-codex` and `devin`
/// spent.
#[test]
fn the_live_omp_usage_renders_named_providers_and_green() {
    let usage = crate::omp::usage::parse_usage(OMP_19_2_1.as_bytes()).unwrap();
    let limits = worst_per_provider(&usage.limits);
    let shown: Vec<(&str, Option<f64>)> = limits
        .iter()
        .map(|l| (l.provider.as_str(), l.percent))
        .collect();
    assert_eq!(
        shown,
        [
            ("openai-codex", Some(100.0)),
            ("anthropic", Some(83.0)),
            ("devin", Some(100.0)),
        ]
    );
    let mut p = render::tests::sample();
    p.limits = Some(limits);
    p.people = People {
        lead: render::LeadState::Idle,
        model: Some("anthropic/claude-opus-5-5".into()),
        fallback: None,
        running: 0,
        waiting: 0,
        models: vec!["anthropic/claude-opus-5-5".into()],
        workers: Vec::new(),
        work: Vec::new(),
        work_error: None,
    };
    p.host.sessions = p.people.models.len();
    for (lang, words) in [
        (
            Language::Korean,
            [
                "🟢 모두 정상",
                "세션 1",
                "**devin** `▰▰▰▰▰▰▰▰` 100% · 리셋 <t:1795939200:R>",
            ],
        ),
        (
            Language::English,
            [
                "🟢 All fine",
                "Sessions 1",
                "**devin** `▰▰▰▰▰▰▰▰` 100% · resets <t:1795939200:R>",
            ],
        ),
    ] {
        let body = render::panel(&p, lang, "0.1.4");
        assert_eq!(body["components"][0]["accent_color"], 0x002E_CC71, "green");
        let text = body.to_string();
        for want in words {
            assert!(text.contains(want), "{want} in {text}");
        }
        assert!(!text.contains("unknown"), "{text}");
    }
}

#[test]
fn picked_keeps_hidden_channels_and_a_watched_home() {
    let id = |n: u64| Snowflake::parse(&(600 + n).to_string()).unwrap();
    let settings = |channels: &[u64], home: Option<u64>| DiscordSettings {
        channels: channels.iter().map(|n| id(*n)).collect(),
        home: home.map(id),
        ..DiscordSettings::default()
    };
    let pick = |channels: &[u64], home: Option<u64>, kept: usize| Picked {
        channels: channels.iter().map(|n| id(*n)).collect(),
        home: home.map(id),
        kept,
    };
    // One channel, home unset: two chosen make the current home explicit.
    assert_eq!(
        picked(&settings(&[1], None), &[id(1), id(2)]),
        pick(&[1, 2], Some(1), 0)
    );
    // The current home dropped: the first chosen channel; duplicates are dropped.
    assert_eq!(
        picked(&settings(&[1, 2], Some(1)), &[id(3), id(2), id(3)]),
        pick(&[3, 2], Some(3), 0)
    );
    // A home still watched stays; one channel left needs no home.
    assert_eq!(
        picked(&settings(&[1, 2], Some(2)), &[id(2)]),
        pick(&[2], None, 0)
    );
    assert_eq!(picked(&settings(&[1], None), &[id(2)]), pick(&[2], None, 0));
    // Channels past the picker's 25 are kept after the chosen ones.
    let many: Vec<u64> = (0..27).collect();
    assert_eq!(
        picked(&settings(&many, Some(0)), &[id(5)]),
        pick(&[5, 25, 26], Some(5), 2)
    );
}

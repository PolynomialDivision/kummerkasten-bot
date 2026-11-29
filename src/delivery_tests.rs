//! What reaches the homeserver from the outbox: a plenum summary into a central room, what it
//! says, its buttons, its transaction ID, after a failure and after a restart. Against the
//! mock homeserver; a restart is the database closed and opened again.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use chrono::Utc;
use mxbot_common::{
    matrix_sdk::{
        config::RequestConfig,
        ruma::{user_id, RoomId},
        Client,
    },
    rooms::DynamicRooms,
    settings::Settings,
    testing::{
        wiremock::{matchers, Mock, Request, Respond, ResponseTemplate},
        MatrixMockServer,
    },
};
use serde_json::{json, Value};

use crate::{
    checkins,
    config::Tunables,
    db::{self, Db},
    dm::{self, Kk},
    engine::Engine,
    outbox, plenums,
    secrets::Secrets,
    store, summary,
};

const HOUSE: &str = "!house:example.org";

/// What the homeserver got: (event type, transaction ID, content). It answers `$ev-<txn>`
/// (the same event for the same ID, as a homeserver does), 503 to messages while `down`.
#[derive(Clone, Default)]
struct Sends {
    seen: Arc<Mutex<Vec<(String, String, Value)>>>,
    down: Arc<Mutex<bool>>,
    hang: Arc<Mutex<Option<Duration>>>,
}

impl Respond for Sends {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let parts: Vec<&str> = request.url.path().split('/').collect();
        let at = parts.iter().position(|p| *p == "send").unwrap();
        let (kind, txn) = (parts[at + 1].to_owned(), parts[at + 2].to_owned());
        let body: Value = serde_json::from_slice(&request.body).unwrap_or_default();
        let message = kind == "m.room.message";
        self.seen.lock().unwrap().push((kind, txn.clone(), body));
        if message && *self.down.lock().unwrap() {
            return ResponseTemplate::new(503)
                .set_body_json(json!({"errcode": "M_UNKNOWN", "error": "restarting"}));
        }
        let answer =
            ResponseTemplate::new(200).set_body_json(json!({ "event_id": format!("$ev-{txn}") }));
        match *self.hang.lock().unwrap() {
            Some(delay) if message => answer.set_delay(delay),
            _ => answer,
        }
    }
}

impl Sends {
    fn seen(&self) -> Vec<(String, String, Value)> {
        self.seen.lock().unwrap().clone()
    }
    fn messages(&self) -> Vec<(String, String, Value)> {
        self.seen()
            .into_iter()
            .filter(|(kind, _, _)| kind == "m.room.message")
            .collect()
    }
}

struct Setup {
    _server: MatrixMockServer,
    client: Client,
    sends: Sends,
    dir: tempfile::TempDir,
}

impl Setup {
    async fn new() -> Self {
        let server = MatrixMockServer::new().await;
        let client = server
            .client_builder()
            .on_builder(|b| b.request_config(RequestConfig::new().disable_retry()))
            .build()
            .await;
        server.mock_room_state_encryption().plain().mount().await;
        server
            .sync_joined_room(&client, &RoomId::parse(HOUSE).unwrap())
            .await;
        let sends = Sends::default();
        Mock::given(matchers::method("PUT"))
            .and(matchers::path_regex(r"/send/"))
            .respond_with(sends.clone())
            .mount(server.server())
            .await;
        let s = Self {
            _server: server,
            client,
            sends,
            dir: tempfile::tempdir().unwrap(),
        };
        // the plenums of the house's calendar, the house room central
        s.db()
            .await
            .run(|c| {
                let now = Utc::now();
                plenums::tests::read(c, &plenums::tests::house_calendar(now), now);
                store::add_room(c, HOUSE, "House", "@admin:example.org")?;
                checkins::set_central(c, HOUSE, true)?;
                Ok(())
            })
            .await
            .unwrap();
        s
    }

    async fn db(&self) -> Db {
        db::open(&self.dir.path().join("kummerkasten.sqlite"))
            .await
            .unwrap()
    }

    /// The bot as it runs, on `db`.
    async fn kk(&self, db: Db) -> Kk {
        let settings = Settings::load(self.dir.path().join("settings.json"), Tunables::default())
            .await
            .unwrap();
        Kk {
            client: self.client.clone(),
            bot: user_id!("@kk:example.org").to_owned(),
            engine: Engine::new(db, Secrets::from_master(&[7; 32]), plenums::tests::zone()),
            settings,
            rooms: DynamicRooms::new([RoomId::parse(HOUSE).unwrap()]),
            ops: Arc::default(),
            wake: Arc::default(),
            pending_starts: Arc::default(),
            test_users: None,
            managed_rooms: None,
            calendar: Arc::default(),
        }
    }
}

/// The next plenum.
async fn next_plenum(db: &Db) -> i64 {
    db.run(|c| Ok(plenums::next(c)?.unwrap().id)).await.unwrap()
}

// ── How the bot queues and sends: the one place that knows the code ─────────

async fn queue_summary(db: &Db, plenum: i64) {
    db.run(move |c| outbox::queue(c, outbox::Kind::Summary, plenum, Utc::now()))
        .await
        .unwrap();
}

/// The outbox's part of a tick of the clock.
async fn round(kk: &Kk) {
    crate::scheduler::outbox_clock(kk).await;
}

/// After a start: what the bot does before its first tick.
async fn restart(_kk: &Kk) {}

/// Everything waiting is due now (its pause over).
async fn due_now(db: &Db) {
    db.run(|c| {
        c.execute("UPDATE outbox SET retry_at = NULL", [])?;
        Ok(())
    })
    .await
    .unwrap();
}

/// Messages still to go out, as `!kk round` counts them: (waiting, failing for hours).
async fn waiting(db: &Db) -> (i64, i64) {
    db.run(|c| outbox::waiting(c)).await.unwrap()
}

// ── The behaviour ───────────────────────────────────────────────────────────

#[tokio::test]
async fn a_summary_goes_into_the_central_room_with_its_buttons_and_is_recorded() {
    let s = Setup::new().await;
    let db = s.db().await;
    let plenum = next_plenum(&db).await;
    queue_summary(&db, plenum).await;
    let kk = s.kk(db.clone()).await;
    round(&kk).await;
    let seen = s.sends.seen();
    let kinds: Vec<&str> = seen.iter().map(|(k, _, _)| k.as_str()).collect();
    assert_eq!(
        kinds,
        ["m.room.message", "m.reaction", "m.reaction", "m.reaction"],
        "{seen:#?}"
    );
    let (_, txn, content) = &seen[0];
    assert_eq!(content["msgtype"], "m.notice");
    assert!(
        content["body"].as_str().unwrap().contains("📮"),
        "{content}"
    );
    let event = format!("$ev-{txn}");
    let keys: Vec<&str> = seen[1..]
        .iter()
        .map(|(_, _, c)| c["m.relates_to"]["key"].as_str().unwrap())
        .collect();
    assert_eq!(keys, [dm::ENTRY, dm::RESULTS, dm::IDEAS]);
    let recorded = db
        .run(move |c| summary::summaries(c, plenum))
        .await
        .unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        (recorded[0].0.as_str(), recorded[0].1.as_str()),
        (HOUSE, event.as_str())
    );
    // the text as the bot wrote it (its markup), for the update that amends it
    assert_eq!(
        recorded[0].2.replace("**", ""),
        content["body"].as_str().unwrap()
    );
    // done: nothing waits, nothing goes again
    assert_eq!(waiting(&db).await, (0, 0));
    round(&kk).await;
    assert_eq!(s.sends.seen().len(), 4);
}

#[tokio::test]
async fn a_summary_while_the_homeserver_is_down_goes_out_once_when_it_is_back_also_after_a_restart()
{
    let s = Setup::new().await;
    let db = s.db().await;
    let plenum = next_plenum(&db).await;
    queue_summary(&db, plenum).await;
    *s.sends.down.lock().unwrap() = true;
    round(&s.kk(db.clone()).await).await;
    let failed = s.sends.messages();
    assert!(!failed.is_empty(), "it was tried");
    assert_eq!(waiting(&db).await, (1, 0), "!kk round: one waiting");
    drop(db);

    *s.sends.down.lock().unwrap() = false;
    let db = s.db().await;
    let kk = s.kk(db.clone()).await;
    restart(&kk).await;
    due_now(&db).await;
    round(&kk).await;
    let messages = s.sends.messages();
    let ok = &messages[failed.len()..];
    assert_eq!(ok.len(), 1, "{messages:#?}");
    assert_eq!(
        ok[0].1, failed[0].1,
        "with the transaction ID of the first try"
    );
    assert_eq!(ok[0].2, failed[0].2);
    assert_eq!(waiting(&db).await, (0, 0));
}

#[tokio::test]
async fn a_summary_a_stop_interrupted_is_one_event_after_the_restart() {
    let s = Setup::new().await;
    let db = s.db().await;
    let plenum = next_plenum(&db).await;
    queue_summary(&db, plenum).await;
    *s.sends.hang.lock().unwrap() = Some(Duration::from_secs(20));
    let kk = s.kk(db.clone()).await;
    let cut = tokio::time::timeout(Duration::from_millis(800), round(&kk)).await;
    assert!(cut.is_err(), "the round was cut off");
    drop(kk);
    drop(db);

    *s.sends.hang.lock().unwrap() = None;
    let db = s.db().await;
    let kk = s.kk(db.clone()).await;
    restart(&kk).await;
    due_now(&db).await;
    round(&kk).await;
    let messages = s.sends.messages();
    assert_eq!(messages.len(), 2, "{messages:#?}");
    assert_eq!(
        messages[0].1, messages[1].1,
        "one transaction ID: one event"
    );
    let recorded = db
        .run(move |c| summary::summaries(c, plenum))
        .await
        .unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].1, format!("$ev-{}", messages[0].1));
}

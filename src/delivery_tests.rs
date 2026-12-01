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
    /// Messages saying this answer 503.
    down_for: Arc<Mutex<Option<String>>>,
}

impl Respond for Sends {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let parts: Vec<&str> = request.url.path().split('/').collect();
        let at = parts.iter().position(|p| *p == "send").unwrap();
        let (kind, txn) = (parts[at + 1].to_owned(), parts[at + 2].to_owned());
        let body: Value = serde_json::from_slice(&request.body).unwrap_or_default();
        let message = kind == "m.room.message";
        let refused = matches!(&*self.down_for.lock().unwrap(),
                               Some(text) if body.to_string().contains(text.as_str()));
        self.seen.lock().unwrap().push((kind, txn.clone(), body));
        if message && (*self.down.lock().unwrap() || refused) {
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
    server: MatrixMockServer,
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
            server,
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
        let engine = Engine::new(db, Secrets::from_master(&[7; 32]), plenums::tests::zone());
        let wake = Arc::default();
        Kk {
            client: self.client.clone(),
            bot: user_id!("@kk:example.org").to_owned(),
            screens: dm::screens(&self.client, &engine, &wake),
            edits: dm::edits(&self.client),
            chats: dm::chats(
                &self.client,
                mxbot_common::private::Verdicts::new(),
                &engine.db,
            ),
            engine,
            settings,
            rooms: DynamicRooms::new([RoomId::parse(HOUSE).unwrap()]),
            ops: Arc::default(),
            wake,
            pending_starts: Arc::default(),
            test_users: None,
            managed_rooms: None,
            calendar: Arc::default(),
            round_failure: Arc::default(),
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

async fn queue_moved(db: &Db, plenum: i64) {
    db.run(move |c| outbox::queue(c, outbox::Kind::Moved, plenum, Utc::now()))
        .await
        .unwrap();
}

/// The failed tries of the message into `room`.
async fn attempts_of(db: &Db, room: &str) -> i64 {
    let room = room.to_owned();
    db.run(move |c| {
        Ok(c.query_row(
            "SELECT attempts FROM mxbot_outbox WHERE room_id = ?1",
            [room],
            |r| r.get(0),
        )?)
    })
    .await
    .unwrap()
}

/// The outbox's part of a tick of the clock.
async fn round(kk: &Kk) {
    crate::scheduler::outbox_clock(kk).await;
}

/// After a start: what the bot does before its first tick.
async fn restart(kk: &Kk) {
    outbox::outbox(&kk.engine.db).reconcile().await.unwrap();
}

/// Everything waiting is due now (its pause over).
async fn due_now(db: &Db) {
    db.run(|c| {
        c.execute("UPDATE mxbot_outbox SET next_try_at = 0", [])?;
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
    // the summary fails every try of the first round: two tries, not nine with 92 s between
    mxbot_common::testing::quick_retries();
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

/// Only `room` is a central room.
async fn central_only(db: &Db, room: &'static str) {
    db.run(move |c| {
        store::add_room(c, room, "Other", "@admin:example.org")?;
        checkins::set_central(c, room, true)?;
        checkins::set_central(c, HOUSE, false)?;
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_message_for_a_room_the_bot_is_not_in_yet_waits_without_counting_a_try() {
    let s = Setup::new().await;
    let db = s.db().await;
    let later = "!later:example.org";
    central_only(&db, later).await;
    queue_summary(&db, next_plenum(&db).await).await;
    round(&s.kk(db.clone()).await).await;
    assert!(s.sends.messages().is_empty());
    assert_eq!(attempts_of(&db, later).await, 0, "waiting is not a try");
    assert_eq!(waiting(&db).await, (1, 0));
}

#[tokio::test]
async fn a_message_for_a_room_the_bot_was_removed_from_is_given_up() {
    let s = Setup::new().await;
    let gone = "!gone:example.org";
    s.server
        .sync_room(
            &s.client,
            mxbot_common::testing::sdk_test::LeftRoomBuilder::new(RoomId::parse(gone).unwrap()),
        )
        .await;
    let db = s.db().await;
    central_only(&db, gone).await;
    queue_summary(&db, next_plenum(&db).await).await;
    round(&s.kk(db.clone()).await).await;
    assert!(s.sends.messages().is_empty());
    assert_eq!(
        waiting(&db).await,
        (0, 0),
        "given up, and the batch forgotten"
    );
}

#[tokio::test]
async fn a_message_that_waits_holds_the_ones_after_it_in_its_room() {
    // the summary fails every try of the first round: two tries, not nine with 92 s between
    mxbot_common::testing::quick_retries();
    let s = Setup::new().await;
    let db = s.db().await;
    let plenum = next_plenum(&db).await;
    *s.sends.down_for.lock().unwrap() = Some("feedback submissions".into());
    queue_summary(&db, plenum).await;
    queue_moved(&db, plenum).await;
    let kk = s.kk(db.clone()).await;
    round(&kk).await;
    let bodies = |s: &Setup| -> Vec<String> {
        s.sends
            .messages()
            .iter()
            .map(|(_, _, c)| c["body"].as_str().unwrap().to_owned())
            .collect()
    };
    let first = bodies(&s);
    assert!(
        first.iter().all(|b| b.contains("feedback submissions")),
        "the update waits behind the summary: {first:#?}"
    );
    *s.sends.down_for.lock().unwrap() = None;
    due_now(&db).await;
    round(&kk).await;
    let after = bodies(&s)[first.len()..].to_vec();
    // the summary, the update, then the update's edit of the summary
    assert_eq!(after.len(), 3, "{after:#?}");
    assert!(
        after[0].contains("feedback submissions"),
        "in the order they were queued"
    );
    assert!(after[1].contains("Plenum update"));
}

/// An update amends the summary posted before it in the same room: edited in place, a quiet
/// notice, the new text in it.
#[tokio::test]
async fn an_update_amends_the_summary_in_place() {
    let s = Setup::new().await;
    let db = s.db().await;
    let plenum = next_plenum(&db).await;
    queue_summary(&db, plenum).await;
    let kk = s.kk(db.clone()).await;
    round(&kk).await;
    let summary = s.sends.messages();
    assert_eq!(summary.len(), 1, "{summary:#?}");
    let summary_event = format!("$ev-{}", summary[0].1);
    queue_moved(&db, plenum).await;
    round(&kk).await;
    let after = s.sends.messages()[1..].to_vec();
    assert_eq!(
        after.len(),
        2,
        "the update and the summary's edit: {after:#?}"
    );
    assert!(after[0].2["body"]
        .as_str()
        .unwrap()
        .contains("Plenum update"));
    let edit = &after[1].2;
    assert_eq!(edit["m.relates_to"]["rel_type"], "m.replace");
    assert_eq!(edit["m.relates_to"]["event_id"], summary_event.as_str());
    assert_eq!(edit["m.new_content"]["msgtype"], "m.notice");
    assert_eq!(edit["m.mentions"], json!({}));
    assert_eq!(edit["m.new_content"]["m.mentions"], json!({}));
    let amended = edit["m.new_content"]["body"].as_str().unwrap();
    assert_ne!(amended, summary[0].2["body"].as_str().unwrap());
    // nothing more on the next round
    round(&kk).await;
    assert_eq!(s.sends.messages().len(), 3);
}

/// The same amendment twice (the same update handed over again): one edit (before: two).
#[tokio::test]
async fn the_same_amendment_twice_is_one_edit() {
    let s = Setup::new().await;
    let kk = s.kk(s.db().await).await;
    let house = s.client.get_room(&RoomId::parse(HOUSE).unwrap()).unwrap();
    for _ in 0..2 {
        dm::edit_notice(&kk, &house, "$summary:example.org", "📅 Moved")
            .await
            .unwrap();
    }
    let edits = s.sends.messages();
    assert_eq!(edits.len(), 1, "{edits:#?}");
    assert_eq!(
        edits[0].2["m.relates_to"]["event_id"],
        "$summary:example.org"
    );
}

// ── The old outbox's rows, taken over ──────────────────────────────────────

/// A database as the image before the shared outbox left it (its migrations 1 to 9, as they
/// shipped), the house's plenums and room, and the old outbox with a batch still to decide,
/// a summary due, and a batch of notices going out: one waiting after two tries, one sent,
/// one for a resident without a chat.
async fn old_database(path: &std::path::Path) -> (i64, String) {
    let mut conn = rusqlite::Connection::open(path).unwrap();
    conn.execute_batch(
        "PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON;
         CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL);",
    )
    .unwrap();
    for (version, sql) in &db::MIGRATIONS[..9] {
        let tx = conn.transaction().unwrap();
        tx.execute_batch(sql).unwrap();
        tx.execute(
            "INSERT INTO schema_migrations VALUES (?1, '2026-11-01T00:00:00Z')",
            [version],
        )
        .unwrap();
        tx.commit().unwrap();
    }
    let now = Utc::now();
    plenums::tests::read(&mut conn, &plenums::tests::house_calendar(now), now);
    store::add_room(&conn, HOUSE, "House", "@admin:example.org").unwrap();
    checkins::set_central(&conn, HOUSE, true).unwrap();
    let plenum = plenums::next(&conn).unwrap().unwrap().id;
    let created = "2026-11-28T10:00:00Z";
    let later = crate::time::to_text(now + chrono::Duration::minutes(30));
    conn.execute_batch(&format!(
        "INSERT INTO residents (mxid, dm_room_id, dm_joined, created_at) VALUES
             ('@a:example.org', '!chat-a:example.org', 1, '{created}'),
             ('@b:example.org', NULL, 0, '{created}'),
             ('@c:example.org', '!chat-c:example.org', 1, '{created}');
         INSERT INTO outbox (id, kind, ref_id, target, sent, attempts, retry_at, created_at) VALUES
             (1, 'moved', {plenum}, '', 0, 0, NULL, '{created}'),
             (2, 'notice', 7, '@a:example.org', 0, 2, '{later}', '{created}'),
             (3, 'notice', 7, '@b:example.org', 0, 0, NULL, '{created}'),
             (4, 'notice', 7, '@c:example.org', 1, 0, NULL, '{created}'),
             (5, 'summary', {plenum}, '{HOUSE}', 0, 0, NULL, '{created}');"
    ))
    .unwrap();
    (plenum, created.to_owned())
}

#[tokio::test]
async fn the_old_outbox_is_taken_over_each_open_message_sent_once_with_its_transaction_id() {
    let s = Setup::new().await;
    let path = s.dir.path().join("kummerkasten.sqlite");
    std::fs::remove_file(&path).unwrap();
    let _ = std::fs::remove_file(path.with_extension("sqlite-wal"));
    let _ = std::fs::remove_file(path.with_extension("sqlite-shm"));
    let (plenum, created) = old_database(&path).await;
    let old_txn = |id: i64| format!("kk-out-{id}-{}", created.replace([':', '-'], ""));
    let db = s.db().await;
    let rows = |db: &Db| {
        let db = db.clone();
        async move {
            db.run(|c| {
                Ok(c.prepare(
                    "SELECT dedup_key, room_id, txn_id, state, attempts, grp FROM mxbot_outbox
                     ORDER BY id",
                )?
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, String>(5)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await
            .unwrap()
        }
    };
    let taken = rows(&db).await;
    let summary = format!("kk:summary:{plenum}:{HOUSE}");
    assert_eq!(
        taken,
        [
            (
                "kk:notice:7:@a:example.org".into(),
                "!chat-a:example.org".into(),
                old_txn(2),
                "pending".into(),
                2,
                "notice:7".into()
            ),
            (
                "kk:notice:7:@c:example.org".into(),
                "!chat-c:example.org".into(),
                old_txn(4),
                "sent".into(),
                0,
                "notice:7".into()
            ),
            (
                summary.clone(),
                HOUSE.into(),
                old_txn(5),
                "pending".into(),
                0,
                format!("summary:{plenum}")
            ),
        ],
        "the one without a chat is not taken"
    );
    assert_eq!(
        waiting(&db).await,
        (3, 0),
        "the batch and the two open ones"
    );
    drop(db);
    // a second start: nothing again; the old table stays
    let db = s.db().await;
    assert_eq!(rows(&db).await, taken);
    let old: i64 = db
        .run(|c| Ok(c.query_row("SELECT count(*) FROM outbox", [], |r| r.get(0))?))
        .await
        .unwrap();
    assert_eq!(old, 5);

    let kk = s.kk(db.clone()).await;
    restart(&kk).await;
    round(&kk).await;
    let messages = s.sends.messages();
    assert_eq!(
        messages[0].1,
        old_txn(5),
        "the summary, with its transaction ID"
    );
    assert!(messages[0].2["body"]
        .as_str()
        .unwrap()
        .contains("feedback submissions"));
    assert!(
        messages[1].2["body"]
            .as_str()
            .unwrap()
            .contains("Plenum update"),
        "then the batch decided now"
    );
    assert!(
        messages
            .iter()
            .all(|(_, txn, _)| *txn != old_txn(2) && *txn != old_txn(4)),
        "nothing into the chats: one waits for its room, one was sent"
    );
    // the summary's batch is done and forgotten; nothing goes twice, also after a start
    assert!(rows(&db).await.iter().all(|r| r.0 != summary));
    let count = s.sends.messages().len();
    drop(kk);
    drop(db);
    let db = s.db().await;
    let kk = s.kk(db.clone()).await;
    restart(&kk).await;
    due_now(&db).await;
    round(&kk).await;
    assert_eq!(s.sends.messages().len(), count);
}

// ── The clock ───────────────────────────────────────────────────────────────

/// Until `done` holds, at most five seconds (the clock's own pause is a minute).
async fn within_seconds(done: impl Fn() -> bool) -> bool {
    for _ in 0..50 {
        if done() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    done()
}

/// A failure one bot's clock noted is that bot's: a second bot (another `Kk`) running its clock
/// at the same time reports its own rounds, not the first one's failure.
#[tokio::test]
async fn a_failure_is_the_round_of_the_bot_that_noted_it() {
    let (broken, fine) = (Setup::new().await, Setup::new().await);
    let db = broken.db().await;
    db.run(|c| {
        c.execute_batch("DROP TABLE outbox_batches")?;
        Ok(())
    })
    .await
    .unwrap();
    let broken = broken.kk(db).await;
    crate::scheduler::outbox_clock(&broken).await;

    let kk = fine.kk(fine.db().await).await;
    let alive = mxbot_common::supervise::report("kummerkasten clock under test: its own round");
    let clock = tokio::spawn(crate::scheduler::run(kk, alive.clone()));
    let task = || {
        mxbot_common::supervise::snapshot()
            .into_iter()
            .find(|t| t.name == alive.name())
            .unwrap()
    };
    assert!(within_seconds(|| task().ok_total + task().failed_total >= 1).await);
    clock.abort();
    let task = task();
    assert_eq!(
        (task.ok_total, task.failed_total, task.last_err_reason),
        (1, 0, None)
    );
}

/// The clock as `main` runs it: a round at its start (what waited while the bot was down goes
/// out then), a round as soon as a handler wakes it (not only every minute), and after a
/// restart nothing that went out goes again. The plenums count as announced, so only what the
/// test queues is sent.
#[tokio::test]
async fn the_clock_runs_at_its_start_and_when_woken_and_sends_nothing_twice() {
    let s = Setup::new().await;
    let db = s.db().await;
    db.run(|c| {
        c.execute(
            "UPDATE plenums SET announced_at = ?1",
            [crate::time::now_text()],
        )?;
        Ok(())
    })
    .await
    .unwrap();
    let plenum = next_plenum(&db).await;
    queue_summary(&db, plenum).await;
    let kk = s.kk(db.clone()).await;
    let alive = mxbot_common::supervise::report("kummerkasten clock under test");
    let clock = tokio::spawn(crate::scheduler::run(kk.clone(), alive.clone()));
    assert!(
        within_seconds(|| s.sends.messages().len() == 1).await,
        "{:#?}",
        s.sends.messages()
    );
    // An update a handler queued, and woke the clock for.
    queue_moved(&db, plenum).await;
    kk.wake.notify_one();
    assert!(
        within_seconds(|| s.sends.messages().len() > 1).await,
        "woken, not after a minute"
    );
    // the round that sent it is over (it ends with its result in the status file: a good one)
    let task = || {
        mxbot_common::supervise::snapshot()
            .into_iter()
            .find(|t| t.name == alive.name())
            .unwrap()
    };
    let rounds = || task().ok_total;
    assert!(within_seconds(|| rounds() >= 2).await);
    let sent = s.sends.messages().len();
    assert_eq!(waiting(&db).await, (0, 0));
    clock.abort();
    assert_eq!(task().expected, Some(Duration::from_secs(60)));
    assert_eq!(task().next_due, None);

    // A restart: a round at once, nothing again.
    drop(kk);
    let kk = s.kk(db.clone()).await;
    restart(&kk).await;
    let before = rounds();
    let clock = tokio::spawn(crate::scheduler::run(kk.clone(), alive.clone()));
    assert!(within_seconds(|| rounds() > before).await);
    clock.abort();
    assert_eq!(s.sends.messages().len(), sent);
    assert_eq!(task().failed_total, 0);
}

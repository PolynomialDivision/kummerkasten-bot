//! What reaches the Kummerkasten from Matrix and what the bot does, against the mock
//! homeserver: the house room, a resident's encrypted chat, an admin's direct chat.
//!
//! The bot's sends into an encrypted chat are encrypted, so there they are counted, not read.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use chrono::Utc;
use mxbot_common::{
    matrix_sdk::ruma::{
        event_id, events::room::message::RoomMessageEventContentWithoutRelation,
        events::AnySyncTimelineEvent, serde::Raw, EventId, OwnedEventId, RoomId, UserId,
    },
    rooms::DynamicRooms,
    settings::Settings,
    testing::{
        deliver, events, sdk_test::event_factory::EventFactory, security, sync_timeline, wiremock,
        Homeserver, Sent, BOT_USER,
    },
    Bot,
};
use serde_json::json;

mod corpus;

use crate::{
    config::Tunables,
    db,
    dm::{self, Kk},
    engine::Engine,
    plenums,
    secrets::Secrets,
    store,
};

const HOUSE: &str = "!house:example.org";
const OTHER: &str = "!other:example.org";
const CHAT: &str = "!alice-chat:example.org";
const FAR_CHAT: &str = "!far-chat:example.org";
const ADMIN_DM: &str = "!admin-dm:example.org";
const ADMIN: &str = "@admin:example.org";
const ALICE: &str = "@alice:example.org";
const BOB: &str = "@bob:example.org";
/// A resident from another homeserver.
const FAR: &str = "@far:elsewhere.example";

struct Bench {
    server: Homeserver,
    bot: Bot,
    kk: Kk,
    inbound: mxbot_common::dispatch::Inbound,
    /// The pipeline's clock: this time at this instant of tokio's clock.
    clock: (std::time::SystemTime, tokio::time::Instant),
    /// How many of the server's sends the test has looked at.
    looked: Mutex<usize>,
    _dir: tempfile::TempDir,
}

fn room(id: &str) -> &RoomId {
    <&RoomId>::try_from(id).unwrap()
}

fn user(id: &str) -> &UserId {
    <&UserId>::try_from(id).unwrap()
}

fn id(text: &str) -> &EventId {
    <&EventId>::try_from(text).unwrap()
}

fn from(room_id: &str, sender: &str) -> EventFactory {
    events(room(room_id), user(sender))
}

/// `room` is the bot's and encrypted, as its store knows from the sync.
async fn encrypted_room(server: &Homeserver, bot: &Bot, room_id: &str) {
    sync_timeline(
        server.server(),
        &bot.client,
        room(room_id),
        vec![from(room_id, BOT_USER)
            .room_encryption()
            .event_id(OwnedEventId::try_from(format!("$encryption-{room_id}")).unwrap())
            .into_raw_sync()],
    )
    .await;
}

/// The server's `/state` of `chat`: exactly the bot and `resident`, joined, encrypted.
async fn private_chat(server: &Homeserver, chat: &str, resident: &str) {
    let member = |who: &str| {
        json!({"type": "m.room.member", "state_key": who, "sender": who,
               "content": {"membership": "join"}, "event_id": format!("$m-{who}"),
               "origin_server_ts": 0})
    };
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(format!(
            "/_matrix/client/v3/rooms/{chat}/state"
        )))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!([
            member(BOT_USER),
            member(resident),
            {"type": "m.room.encryption", "state_key": "", "sender": BOT_USER,
             "content": {"algorithm": "m.megolm.v1.aes-sha2"}, "event_id": "$enc",
             "origin_server_ts": 0},
        ])))
        .mount(server.server().server())
        .await;
}

/// The server says `who` is joined to the house room.
async fn in_the_house(server: &Homeserver, who: &str) {
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(format!(
            "/_matrix/client/v3/rooms/{HOUSE}/state/m.room.member/{who}"
        )))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(json!({"membership": "join"})),
        )
        .mount(server.server().server())
        .await;
}

/// The bot in the house room (authorized), another room, Alice's chat (open, joined), the
/// chat of a resident from another server (invited, not joined yet) and an admin's direct
/// chat, receiving as `main` does. Alice and the far resident are in the house; Bob is not.
async fn kummerkasten_bot() -> Bench {
    bench(true).await
}

/// [`kummerkasten_bot`], Alice's chat in the clear as the bot's store knows it (the server's
/// `/state` still says encrypted), so what the bot sends there can be read.
async fn kummerkasten_bot_reading_her_chat() -> Bench {
    bench(false).await
}

async fn bench(her_chat_encrypted: bool) -> Bench {
    let server = Homeserver::new().await;
    let dir = tempfile::tempdir().unwrap();
    let bot = server
        .start_bot(
            dir.path(),
            &security(
                "admin_users = [\"@admin:example.org\"]\nallowed_rooms = \"all\"\n[admin_dm]\nrequire_encryption = false",
            ),
        )
        .await
        .unwrap();
    server.join(&bot, room(HOUSE)).await;
    server.join(&bot, room(OTHER)).await;
    server.join(&bot, room(CHAT)).await;
    server.join(&bot, room(FAR_CHAT)).await;
    if her_chat_encrypted {
        encrypted_room(&server, &bot, CHAT).await;
    } else {
        // her chat as the bot makes it: the bot may redact what she sends
        let state = |json: serde_json::Value| {
            Raw::<AnySyncTimelineEvent>::from_json(serde_json::value::to_raw_value(&json).unwrap())
        };
        sync_timeline(
            server.server(),
            &bot.client,
            room(CHAT),
            vec![
                state(
                    json!({"type": "m.room.create", "state_key": "", "sender": BOT_USER,
                             "event_id": "$create", "origin_server_ts": 0,
                             "content": {"creator": BOT_USER, "room_version": "10"}}),
                ),
                state(
                    json!({"type": "m.room.power_levels", "state_key": "", "sender": BOT_USER,
                             "event_id": "$power", "origin_server_ts": 0,
                             "content": {"users": {BOT_USER: 100}, "redact": 50}}),
                ),
            ],
        )
        .await;
    }
    encrypted_room(&server, &bot, FAR_CHAT).await;
    server.admin_dm(&bot, room(ADMIN_DM), user(ADMIN)).await;
    server.accept_sends().await;
    private_chat(&server, CHAT, ALICE).await;
    private_chat(&server, FAR_CHAT, FAR).await;
    in_the_house(&server, ALICE).await;
    in_the_house(&server, FAR).await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path_regex(r"/state/m\.room\.member/"))
        .respond_with(
            wiremock::ResponseTemplate::new(404)
                .set_body_json(json!({"errcode": "M_NOT_FOUND", "error": "no member"})),
        )
        .with_priority(6)
        .mount(server.server().server())
        .await;

    let db = db::open(&dir.path().join("kummerkasten.sqlite"))
        .await
        .unwrap();
    db.run(|c| {
        let now = Utc::now();
        plenums::tests::read(c, &plenums::tests::house_calendar(now), now);
        plenums::ensure_round(c, now)?;
        store::add_room(c, HOUSE, "House", ADMIN)?;
        store::add_entry(c, HOUSE, "$entry")?;
        store::set_dm(c, ALICE, CHAT)?;
        store::set_joined(c, ALICE)?;
        store::set_dm(c, FAR, FAR_CHAT)?;
        // an event the bot handled before (its register)
        store::first_time(c, "$handled-before")?;
        Ok(())
    })
    .await
    .unwrap();
    let settings = Settings::load(dir.path().join("settings.json"), Tunables::default())
        .await
        .unwrap();
    let engine = Engine::new(db, Secrets::from_master(&[7; 32]), plenums::tests::zone());
    let wake = Arc::default();
    let kk = Kk {
        client: bot.client.clone(),
        bot: bot.user_id.clone(),
        screens: dm::screens(&bot.client, &engine, &wake),
        chats: dm::chats(&bot.client, bot.privacy(), &engine.db),
        edits: dm::edits(&bot.client),
        engine,
        settings,
        rooms: DynamicRooms::new([room(HOUSE).to_owned()]),
        ops: Arc::default(),
        wake,
        pending_starts: Arc::default(),
        test_users: None,
        managed_rooms: None,
        calendar: Arc::default(),
        round_failure: Arc::default(),
    };
    let clock = (std::time::SystemTime::now(), tokio::time::Instant::now());
    let inbound = receiving(&bot, &kk, clock).await;
    let bench = Bench {
        server,
        bot,
        kk,
        inbound,
        clock,
        looked: Mutex::new(0),
        _dir: dir,
    };
    // Alice's chat shows its menu (the screen her taps count on)
    assert_eq!(
        dm::open_chat(&bench.kk, user(ALICE)).await.unwrap(),
        dm::Opened::Existing
    );
    // its echo through the sync: the screen is in sight
    let (screen, _) = bench.screen().await;
    bench
        .deliver(
            CHAT,
            vec![from(CHAT, BOT_USER)
                .text_msg("menu")
                .event_id(OwnedEventId::try_from(screen).unwrap())
                .into_raw_sync()],
        )
        .await;
    bench.sends().await;
    bench
}

impl Bench {
    /// `events` in `room`, one sync, handled.
    async fn deliver(&self, room_id: &str, events: Vec<Raw<AnySyncTimelineEvent>>) {
        deliver(
            self.server.server(),
            &self.bot.client,
            &self.inbound,
            room(room_id),
            events,
        )
        .await;
    }

    /// What the bot sent since the last look, one line each: `<room> <what>`.
    async fn sends(&self) -> Vec<String> {
        let all = self.server.sent().await;
        let mut looked = self.looked.lock().unwrap();
        let new = all[*looked..].iter().map(describe).collect();
        *looked = all.len();
        new
    }

    /// Where Alice is in the Kummerkasten (her session's flow).
    async fn flow(&self) -> String {
        self.kk
            .engine
            .db
            .run(|c| {
                Ok(
                    c.query_row("SELECT flow FROM sessions WHERE mxid = ?1", [ALICE], |r| {
                        r.get(0)
                    })?,
                )
            })
            .await
            .unwrap()
    }

    /// Alice's live screen and its buttons.
    async fn screen(&self) -> (String, Vec<String>) {
        let (_, screen) = self.kk.engine.screen_event(ALICE).await.unwrap().unwrap();
        let event = screen.clone();
        let buttons = self
            .kk
            .engine
            .db
            .run(move |c| store::screen_buttons(c, CHAT, &event))
            .await
            .unwrap()
            .unwrap_or_default();
        (screen, buttons.into_iter().map(|(key, _)| key).collect())
    }
}

/// The bot's pipeline as `main` starts it, its clock going with tokio's (which [`pass`]
/// moves on).
async fn receiving(
    bot: &Bot,
    kk: &Kk,
    (base, start): (std::time::SystemTime, tokio::time::Instant),
) -> mxbot_common::dispatch::Inbound {
    crate::inbound(bot, kk)
        .await
        .unwrap()
        .clock(move || base + start.elapsed())
        .start()
        .await
        .unwrap()
}

fn label(room_id: &RoomId) -> &'static str {
    match room_id.as_str() {
        HOUSE => "house",
        OTHER => "other",
        CHAT => "chat",
        FAR_CHAT => "far-chat",
        ADMIN_DM => "admin-dm",
        _ => "elsewhere",
    }
}

fn describe(sent: &Sent) -> String {
    let room = label(&sent.room);
    match sent.event_type.as_str() {
        "m.reaction" => format!(
            "{room} react {} on {}",
            sent.key().unwrap_or_default(),
            sent.relates_to().unwrap_or_default()
        ),
        "m.room.redaction" => format!("{room} redact {}", sent.redacts().unwrap_or_default()),
        "m.room.message" => format!("{room} say {}", sent.first_line()),
        other => format!("{room} {other}"),
    }
}

/// How many lines say `what`.
fn count(lines: &[String], what: &str) -> usize {
    lines.iter().filter(|line| line.starts_with(what)).count()
}

#[tokio::test]
async fn what_the_kummerkasten_takes_from_the_house_room_and_what_not() {
    let bench = kummerkasten_bot().await;
    let alice = from(HOUSE, ALICE);

    // `!kummerkasten` in the house room: her chat comes up with a menu, a 📬 says so
    bench
        .deliver(
            HOUSE,
            vec![alice
                .text_msg("!kummerkasten")
                .event_id(event_id!("$open"))
                .into_raw_sync()],
        )
        .await;
    let sent = bench.sends().await;
    assert!(
        sent.contains(&"house react 📬 on $open".to_owned()),
        "{sent:?}"
    );
    assert!(count(&sent, "chat m.room.encrypted") > 0, "{sent:?}");

    // 📮 on the entry message: the same
    bench
        .deliver(
            HOUSE,
            vec![alice
                .reaction(id("$entry"), "📮")
                .event_id(event_id!("$post"))
                .into_raw_sync()],
        )
        .await;
    let sent = bench.sends().await;
    assert!(count(&sent, "chat m.room.encrypted") > 0, "{sent:?}");
    assert_eq!(count(&sent, "house"), 0, "{sent:?}");

    // a two days old `!kummerkasten` is answered as well
    let two_days_ago =
        u64::from(mxbot_common::matrix_sdk::ruma::MilliSecondsSinceUnixEpoch::now().0)
            - 2 * 24 * 3600 * 1000;
    bench
        .deliver(
            HOUSE,
            vec![from(HOUSE, ALICE)
                .server_ts(two_days_ago)
                .text_msg("!kummerkasten")
                .event_id(event_id!("$old"))
                .into_raw_sync()],
        )
        .await;
    assert!(bench
        .sends()
        .await
        .contains(&"house react 📬 on $old".to_owned()));

    // nothing for: the bot's own message, another room, an edit, a notice, other text, a
    // 📮 elsewhere or on another message, a redaction, an event of the bot's register
    let own = bench.bot.user_id.to_string();
    bench
        .deliver(
            HOUSE,
            vec![
                from(HOUSE, &own)
                    .text_msg("!kummerkasten")
                    .event_id(event_id!("$own"))
                    .into_raw_sync(),
                alice
                    .text_msg("* !kummerkasten")
                    .edit(
                        event_id!("$open"),
                        RoomMessageEventContentWithoutRelation::text_plain("!kummerkasten"),
                    )
                    .event_id(event_id!("$edit"))
                    .into_raw_sync(),
                alice
                    .notice("!kummerkasten")
                    .event_id(event_id!("$notice"))
                    .into_raw_sync(),
                alice
                    .text_msg("!kummerkasten please")
                    .event_id(event_id!("$chatter"))
                    .into_raw_sync(),
                alice
                    .reaction(id("$open"), "📮")
                    .event_id(event_id!("$not-the-entry"))
                    .into_raw_sync(),
                alice
                    .redaction(id("$open"))
                    .event_id(event_id!("$redaction"))
                    .into_raw_sync(),
                alice
                    .text_msg("!kummerkasten")
                    .event_id(event_id!("$handled-before"))
                    .into_raw_sync(),
            ],
        )
        .await;
    bench
        .deliver(
            OTHER,
            vec![
                from(OTHER, ALICE)
                    .text_msg("!kummerkasten")
                    .event_id(event_id!("$other"))
                    .into_raw_sync(),
                from(OTHER, ALICE)
                    .reaction(id("$entry"), "📮")
                    .event_id(event_id!("$other-post"))
                    .into_raw_sync(),
            ],
        )
        .await;
    assert_eq!(bench.sends().await, Vec::<String>::new());
}

#[tokio::test]
async fn what_the_kummerkasten_takes_from_a_residents_chat_and_what_not() {
    let bench = kummerkasten_bot().await;
    let alice = from(CHAT, ALICE);
    let (screen, buttons) = bench.screen().await;
    let key = buttons.first().expect("the menu has buttons").clone();
    let before = bench.flow().await;

    // a tap on her live screen, in the clear (as clients send them): the screen changes
    let tap = alice
        .reaction(id(&screen), &key)
        .event_id(event_id!("$tap"))
        .into_raw_sync();
    bench.deliver(CHAT, vec![tap.clone()]).await;
    let sent = bench.sends().await;
    assert!(count(&sent, "chat m.room.encrypted") > 0, "{sent:?}");
    let flow = bench.flow().await;
    assert_ne!(flow, before, "the tap moved her on");
    let now = bench.screen().await;
    let after = now.0.clone();

    // nothing for: the same tap again, a tap of someone else, a tap on another message, a
    // message sent in the clear into the encrypted chat, an edit, a redaction, the bot's own
    // message
    let own = bench.bot.user_id.to_string();
    bench
        .deliver(
            CHAT,
            vec![
                tap,
                from(CHAT, BOB)
                    .reaction(id(&after), &key)
                    .event_id(event_id!("$bob-tap"))
                    .into_raw_sync(),
                alice
                    .reaction(id("$somewhere"), &key)
                    .event_id(event_id!("$stray-tap"))
                    .into_raw_sync(),
                alice
                    .text_msg("!menu")
                    .event_id(event_id!("$clear"))
                    .into_raw_sync(),
                alice
                    .text_msg("* !menu")
                    .edit(
                        event_id!("$clear"),
                        RoomMessageEventContentWithoutRelation::text_plain("!menu"),
                    )
                    .event_id(event_id!("$edit"))
                    .into_raw_sync(),
                alice
                    .redaction(id(&after))
                    .event_id(event_id!("$redaction"))
                    .into_raw_sync(),
                from(CHAT, &own)
                    .text_msg("hello")
                    .event_id(event_id!("$own"))
                    .into_raw_sync(),
            ],
        )
        .await;
    assert_eq!(bench.sends().await, Vec::<String>::new());
    assert_eq!(bench.screen().await, now, "the screen stays");
    assert_eq!(bench.flow().await, flow, "and where she is");
}

#[tokio::test]
async fn admin_commands_come_from_the_admins_direct_chat_only() {
    let bench = kummerkasten_bot().await;
    bench
        .deliver(
            ADMIN_DM,
            vec![from(ADMIN_DM, ADMIN)
                .text_msg("!kk round")
                .event_id(event_id!("$round"))
                .into_raw_sync()],
        )
        .await;
    let sent = bench.sends().await;
    assert_eq!(count(&sent, "admin-dm say "), 1, "{sent:?}");
    // the console's own commands
    bench
        .deliver(
            ADMIN_DM,
            vec![from(ADMIN_DM, ADMIN)
                .text_msg("!admin status")
                .event_id(event_id!("$status"))
                .into_raw_sync()],
        )
        .await;
    assert_eq!(count(&bench.sends().await, "admin-dm say "), 1);

    // nothing for: someone else in the admin's chat, the admin in the house room,
    // `!kummerkasten` in the admin's chat (it is no authorized room)
    bench
        .deliver(
            ADMIN_DM,
            vec![
                from(ADMIN_DM, BOB)
                    .text_msg("!kk round")
                    .event_id(event_id!("$bob-round"))
                    .into_raw_sync(),
                from(ADMIN_DM, ADMIN)
                    .text_msg("!kummerkasten")
                    .event_id(event_id!("$admin-open"))
                    .into_raw_sync(),
            ],
        )
        .await;
    bench
        .deliver(
            HOUSE,
            vec![from(HOUSE, ADMIN)
                .text_msg("!kk round")
                .event_id(event_id!("$house-round"))
                .into_raw_sync()],
        )
        .await;
    assert_eq!(bench.sends().await, Vec::<String>::new());
}

/// The far resident joins their chat; the server gives the join out again when asked.
async fn far_join(bench: &Bench) -> Raw<AnySyncTimelineEvent> {
    let join = from(FAR_CHAT, FAR)
        .member(user(FAR))
        .event_id(event_id!("$far-join"))
        .into_raw_sync();
    let body: serde_json::Value = serde_json::from_str(join.json().get()).unwrap();
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path_regex(r"/rooms/[^/]+/event/[^/]+$"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body))
        .mount(bench.server.server().server())
        .await;
    join
}

/// What the bot sent until the far chat has its introduction and menu (at most 30 s: a chat
/// with someone from elsewhere, the bot asks for their keys first).
async fn greeted(bench: &Bench) -> Vec<String> {
    let mut sent = Vec::new();
    for _ in 0..300 {
        sent.extend(bench.sends().await);
        if count(&sent, "far-chat m.room.encrypted") >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    sent
}

#[tokio::test]
async fn a_resident_from_another_server_is_greeted_twenty_seconds_after_joining() {
    let bench = kummerkasten_bot().await;
    let join = far_join(&bench).await;
    bench.deliver(FAR_CHAT, vec![join]).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    pass(19).await;
    assert_eq!(bench.sends().await, Vec::<String>::new(), "not yet");
    pass(3).await;
    let sent = greeted(&bench).await;
    assert!(
        count(&sent, "far-chat m.room.encrypted") >= 2,
        "the introduction and the menu: {sent:?}"
    );
}

/// Let `secs` seconds pass on tokio's clock at once (paused meanwhile), and the tasks they
/// wake run.
async fn pass(secs: u64) {
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(secs)).await;
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    tokio::time::resume();
}

// ── What changes with the pipeline ──────────────────────────────────────────

#[tokio::test]
async fn a_command_sent_in_the_clear_into_an_encrypted_chat_is_not_answered() {
    let bench = kummerkasten_bot().await;
    bench
        .deliver(
            CHAT,
            vec![from(CHAT, ALICE)
                .text_msg("!kk round")
                .event_id(event_id!("$clear-kk"))
                .into_raw_sync()],
        )
        .await;
    // before: "🔒 `!kk` is for admins, …" into the chat
    assert_eq!(bench.sends().await, Vec::<String>::new());
}

#[tokio::test]
async fn a_resident_from_another_server_is_greeted_also_after_a_restart_meanwhile() {
    let mut bench = kummerkasten_bot().await;
    let join = far_join(&bench).await;
    bench.deliver(FAR_CHAT, vec![join]).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    // the process ends 5 s after the join and starts again
    bench.inbound.abort();
    pass(5).await;
    bench.inbound = receiving(&bench.bot, &bench.kk, bench.clock).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    pass(13).await;
    assert_eq!(bench.sends().await, Vec::<String>::new(), "not yet");
    pass(4).await;
    let sent = greeted(&bench).await;
    assert!(
        count(&sent, "far-chat m.room.encrypted") >= 2,
        "20 s after the join, across the restart: {sent:?}"
    );
}

#[tokio::test]
async fn a_message_in_the_clear_is_dropped_in_a_chat_the_store_knows_as_unencrypted() {
    const CAROL: &str = "@carol:example.org";
    const CAROL_CHAT: &str = "!carol-chat:example.org";
    let bench = kummerkasten_bot().await;
    // Carol's chat: private as the server says, but the store has not seen it encrypted
    bench.server.join(&bench.bot, room(CAROL_CHAT)).await;
    private_chat(&bench.server, CAROL_CHAT, CAROL).await;
    in_the_house(&bench.server, CAROL).await;
    bench
        .kk
        .engine
        .db
        .run(|c| {
            store::set_dm(c, CAROL, CAROL_CHAT)?;
            store::set_joined(c, CAROL)
        })
        .await
        .unwrap();
    bench.sends().await;
    bench
        .deliver(
            CAROL_CHAT,
            vec![from(CAROL_CHAT, CAROL)
                .text_msg("!kk round")
                .event_id(event_id!("$clear-in-carols-chat"))
                .into_raw_sync()],
        )
        .await;
    assert_eq!(bench.sends().await, Vec::<String>::new());
}

/// Where `who` is in the Kummerkasten (her session's flow).
async fn flow_of(bench: &Bench, who: &'static str) -> String {
    bench
        .kk
        .engine
        .db
        .run(move |c| {
            Ok(
                c.query_row("SELECT flow FROM sessions WHERE mxid = ?1", [who], |r| {
                    r.get(0)
                })?,
            )
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn a_tap_in_one_residents_chat_does_not_wait_for_the_server_round_of_another() {
    use mxbot_common::testing::wiremock::{matchers, Mock, ResponseTemplate};
    const CAROL: &str = "@carol:example.org";
    const CAROL_CHAT: &str = "!carol-chat:example.org";
    let bench = kummerkasten_bot().await;
    // Carol's chat next to Alice's: open, private, her menu in sight
    bench.server.join(&bench.bot, room(CAROL_CHAT)).await;
    encrypted_room(&bench.server, &bench.bot, CAROL_CHAT).await;
    private_chat(&bench.server, CAROL_CHAT, CAROL).await;
    in_the_house(&bench.server, CAROL).await;
    bench
        .kk
        .engine
        .db
        .run(|c| {
            store::set_dm(c, CAROL, CAROL_CHAT)?;
            store::set_joined(c, CAROL)
        })
        .await
        .unwrap();
    assert_eq!(
        dm::open_chat(&bench.kk, user(CAROL)).await.unwrap(),
        dm::Opened::Existing
    );
    let (_, carols_screen) = bench.kk.engine.screen_event(CAROL).await.unwrap().unwrap();
    bench
        .deliver(
            CAROL_CHAT,
            vec![from(CAROL_CHAT, BOT_USER)
                .text_msg("menu")
                .event_id(OwnedEventId::try_from(carols_screen.as_str()).unwrap())
                .into_raw_sync()],
        )
        .await;
    let carols_key = {
        let event = carols_screen.clone();
        let buttons = bench
            .kk
            .engine
            .db
            .run(move |c| store::screen_buttons(c, CAROL_CHAT, &event))
            .await
            .unwrap()
            .unwrap_or_default();
        buttons.into_iter().next().expect("her menu has buttons").0
    };
    let (alices_screen, buttons) = bench.screen().await;
    let alices_key = buttons.first().expect("the menu has buttons").clone();
    let (alice_before, carol_before) = (bench.flow().await, flow_of(&bench, CAROL).await);
    bench.sends().await;

    // from now on the server takes 1.5 s to say whether Carol is in the house
    Mock::given(matchers::method("GET"))
        .and(matchers::path(format!(
            "/_matrix/client/v3/rooms/{HOUSE}/state/m.room.member/{CAROL}"
        )))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"membership": "join"}))
                .set_delay(Duration::from_millis(1500)),
        )
        .with_priority(1)
        .mount(bench.server.server().server())
        .await;
    // Carol taps, Alice taps a moment later in her own chat
    let carol_taps = bench.deliver(
        CAROL_CHAT,
        vec![from(CAROL_CHAT, CAROL)
            .reaction(id(&carols_screen), &carols_key)
            .event_id(event_id!("$carol-tap"))
            .into_raw_sync()],
    );
    let alice_taps = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        bench
            .deliver(
                CHAT,
                vec![from(CHAT, ALICE)
                    .reaction(id(&alices_screen), &alices_key)
                    .event_id(event_id!("$alice-tap"))
                    .into_raw_sync()],
            )
            .await;
    };
    let alice_moved_on = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let tapped = tokio::time::Instant::now();
        while bench.flow().await == alice_before && tapped.elapsed() < Duration::from_secs(5) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tapped.elapsed()
    };
    let ((), (), took) = tokio::join!(carol_taps, alice_taps, alice_moved_on);
    assert!(
        took < Duration::from_millis(1000),
        "Alice's tap waited for Carol's: {took:?}"
    );
    assert_ne!(bench.flow().await, alice_before, "Alice moved on");
    assert_ne!(
        flow_of(&bench, CAROL).await,
        carol_before,
        "Carol moved on once the server answered"
    );
}

#[tokio::test]
async fn a_tap_on_her_screen_in_a_sync_gap_moves_her_on_once_and_is_kept_as_an_id_only() {
    use mxbot_common::matrix_sdk::test_utils::mocks::RoomRelationsResponseTemplate;
    let bench = kummerkasten_bot().await;
    let (screen, buttons) = bench.screen().await;
    let key = buttons.first().expect("the menu has buttons").clone();
    let before = bench.flow().await;
    let now = u64::from(mxbot_common::matrix_sdk::ruma::MilliSecondsSinceUnixEpoch::now().0);
    let tap = |sender: &str, tap: &str, ms_ago: u64| {
        from(CHAT, sender)
            .server_ts(now - ms_ago)
            .reaction(id(&screen), &key)
            .event_id(OwnedEventId::try_from(tap).unwrap())
            .into_raw_timeline()
    };
    let gap = |name: &'static str| {
        mxbot_common::testing::deliver_after_gap(
            bench.server.server(),
            &bench.bot.client,
            &bench.inbound,
            room(CHAT),
            name,
            vec![],
        )
    };
    let relations = |taps| {
        bench
            .server
            .server()
            .mock_room_relations()
            .expect_any_access_token()
            .match_target_event(OwnedEventId::try_from(screen.as_str()).unwrap())
            .ok(RoomRelationsResponseTemplate::default().events(taps))
            .mock_once()
    };
    // a gap with only her tap from before the bot's ledger first started, and Bob's: nothing
    relations(vec![
        tap(BOB, "$bob-tap", 0),
        tap(ALICE, "$before", 10 * 60_000),
    ])
    .mount()
    .await;
    gap("first").await;
    assert_eq!(bench.sends().await, Vec::<String>::new());
    assert_eq!(bench.flow().await, before);
    // a gap with her tap in it: she moves on, once
    relations(vec![
        tap(ALICE, "$gap-tap", 0),
        tap(BOB, "$bob-tap", 0),
        tap(ALICE, "$before", 10 * 60_000),
    ])
    .mount()
    .await;
    gap("second").await;
    let sent = bench.sends().await;
    assert!(count(&sent, "chat m.room.encrypted") > 0, "{sent:?}");
    let moved = bench.flow().await;
    assert_ne!(moved, before, "the tap moved her on");
    // the same tap live: nothing more
    bench
        .deliver(
            CHAT,
            vec![from(CHAT, ALICE)
                .reaction(id(&screen), &key)
                .event_id(event_id!("$gap-tap"))
                .into_raw_sync()],
        )
        .await;
    assert_eq!(bench.sends().await, Vec::<String>::new());
    assert_eq!(bench.flow().await, moved);
    // the ledger keeps of the tap it read back what it keeps of any: its ID, no room, no time
    let ledger = rusqlite::Connection::open(bench._dir.path().join("inbound.sqlite3")).unwrap();
    let row: (String, Option<i64>) = ledger
        .query_row(
            "SELECT room_id, sent_at FROM inbound_events WHERE event_id = '$gap-tap'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(row, (String::new(), None));
    // what the bot asks the server for: her (new) screen in her chat, the entry message in the
    // house room, nothing elsewhere
    let tracked = |room_id: &'static str| dm::tracked(&bench.kk, room(room_id));
    assert_eq!(tracked(CHAT).await, [bench.screen().await.0]);
    assert_eq!(tracked(HOUSE).await.len(), 1);
    assert!(tracked(OTHER).await.is_empty());
}

// ── Her screen: edited in place, posted anew, its buttons, the tap, a restart ──────────────

impl Bench {
    /// Alice's live screen's buttons with their reaction events, as the bot keeps them.
    async fn buttons_with_ids(&self) -> Vec<(String, String)> {
        let (_, screen) = self.kk.engine.screen_event(ALICE).await.unwrap().unwrap();
        self.kk
            .engine
            .db
            .run(move |c| store::screen_buttons(c, CHAT, &screen))
            .await
            .unwrap()
            .unwrap_or_default()
    }

    fn her_chat(&self) -> mxbot_common::matrix_sdk::Room {
        self.bot.client.get_room(room(CHAT)).unwrap()
    }

    /// What the bot sent into Alice's chat since the last look, as it is sent: `post <first
    /// line>`, `edit <target> <first line of the new text>`, `react <key> on <target>`,
    /// `redact <target>`.
    async fn in_her_chat(&self) -> Vec<Sent> {
        let all = self.server.sent().await;
        let mut looked = self.looked.lock().unwrap();
        let new = all[*looked..]
            .iter()
            .filter(|sent| sent.room == CHAT)
            .cloned()
            .collect();
        *looked = all.len();
        new
    }

    async fn lines_in_her_chat(&self) -> Vec<String> {
        self.in_her_chat().await.iter().map(line).collect()
    }

    /// Alice taps `key` on `event` (as clients send it: in the clear).
    async fn tap(&self, event: &str, key: &str, tap: &str) {
        self.deliver(
            CHAT,
            vec![from(CHAT, ALICE)
                .reaction(id(event), key)
                .event_id(OwnedEventId::try_from(tap).unwrap())
                .into_raw_sync()],
        )
        .await;
    }
}

fn line(sent: &Sent) -> String {
    match sent.event_type.as_str() {
        "m.room.message" if sent.rel_type() == Some("m.replace") => format!(
            "edit {} {}",
            sent.relates_to().unwrap_or_default(),
            sent.content["m.new_content"]["body"]
                .as_str()
                .unwrap_or_default()
                .lines()
                .next()
                .unwrap_or_default()
        ),
        "m.room.message" => format!("post {}", sent.first_line()),
        "m.reaction" => format!(
            "react {} on {}",
            sent.key().unwrap_or_default(),
            sent.relates_to().unwrap_or_default()
        ),
        "m.room.redaction" => format!("redact {}", sent.redacts().unwrap_or_default()),
        other => other.to_owned(),
    }
}

/// The clock's round that redacts what was marked for it.
async fn redaction_round(kk: &Kk) {
    crate::scheduler::redact_marked(kk).await;
    crate::scheduler::outbox_clock(kk).await;
}

/// Every redaction that waits after a failure may be tried again now.
async fn redactions_due(kk: &Kk) {
    kk.engine
        .db
        .run(|c| {
            c.execute("UPDATE dm_events SET retry_at = NULL", [])?;
            c.execute("UPDATE mxbot_outbox SET next_try_at = 0", [])?;
            Ok(())
        })
        .await
        .unwrap();
}

/// The bot as it is after a restart: the same database and store, nothing in memory.
async fn restarted(bench: &Bench) -> Kk {
    let engine = Engine::new(
        bench.kk.engine.db.clone(),
        Secrets::from_master(&[7; 32]),
        plenums::tests::zone(),
    );
    Kk {
        screens: dm::screens(&bench.bot.client, &engine, &bench.kk.wake),
        engine,
        ..bench.kk.clone()
    }
}

/// A tap on her screen: the screen is edited in place, quietly; the buttons that still fit
/// (a common start) stay, the others are taken away and the new ones added after them; then
/// her tap is taken away, so the same button works again.
#[tokio::test]
async fn a_tap_edits_her_screen_in_place_brings_its_buttons_in_line_and_takes_the_tap_away() {
    let bench = kummerkasten_bot_reading_her_chat().await;
    let (screen, _) = bench.screen().await;
    let before = bench.buttons_with_ids().await;
    // 🔐 Privacy: a short screen, edited in place
    assert!(before.iter().any(|(k, _)| k == "🔐"), "{before:?}");
    bench.tap(&screen, "🔐", "$tap").await;

    let (now, keys) = bench.screen().await;
    assert_eq!(now, screen, "the same message");
    let after = bench.buttons_with_ids().await;
    let kept = before
        .iter()
        .zip(&keys)
        .take_while(|((had, _), want)| had == *want)
        .count();
    assert_eq!(after[..kept], before[..kept], "the buttons that fit stay");
    let sent = bench.in_her_chat().await;
    let lines: Vec<String> = sent.iter().map(line).collect();
    assert!(
        lines[0].starts_with(&format!("edit {screen} ")),
        "{lines:?}"
    );
    let mut want = vec![lines[0].clone()];
    want.extend(before[kept..].iter().map(|(_, r)| format!("redact {r}")));
    want.extend(
        keys[kept..]
            .iter()
            .map(|k| format!("react {k} on {screen}")),
    );
    want.push("redact $tap".to_owned());
    assert_eq!(lines, want);
    assert!(
        keys.len() > kept,
        "the step has buttons of its own: {keys:?}"
    );
    // quiet: a notice that mentions nobody
    assert_eq!(sent[0].content["m.mentions"], json!({}));
    assert_eq!(sent[0].content["m.new_content"]["msgtype"], "m.notice");
    assert_eq!(sent[0].content["m.new_content"]["m.mentions"], json!({}));
}

/// Something said below her screen (a note, a receipt, her text): the next step comes as a
/// fresh screen with its buttons, and the old screen goes with its buttons at the clock's
/// next round; the note stays.
#[tokio::test]
async fn after_something_below_her_screen_a_tap_brings_a_fresh_one_and_the_old_one_goes() {
    let bench = kummerkasten_bot_reading_her_chat().await;
    let (screen, _) = bench.screen().await;
    let old = bench.buttons_with_ids().await;
    dm::deliver(
        &bench.kk,
        &bench.her_chat(),
        ALICE,
        vec![crate::engine::Msg::note("📝 Something in between")],
    )
    .await;
    assert_eq!(
        bench.lines_in_her_chat().await,
        ["post 📝 Something in between"]
    );
    bench.tap(&screen, &old[0].0, "$tap").await;

    let (fresh, keys) = bench.screen().await;
    assert_ne!(fresh, screen, "a fresh screen");
    let lines = bench.lines_in_her_chat().await;
    assert!(lines[0].starts_with("post "), "{lines:?}");
    let mut want = vec![lines[0].clone()];
    want.extend(keys.iter().map(|k| format!("react {k} on {fresh}")));
    want.push("redact $tap".to_owned());
    assert_eq!(lines, want);

    redaction_round(&bench.kk).await;
    let sent = bench.in_her_chat().await;
    let mut gone: Vec<String> = sent.iter().map(line).collect();
    gone.sort();
    let mut want = vec![format!("redact {screen}")];
    want.extend(old.iter().map(|(_, r)| format!("redact {r}")));
    want.sort();
    assert_eq!(gone, want, "the old screen with its buttons, not the note");
    assert!(sent
        .iter()
        .all(|s| s.content["reason"] == "🧹 Kummerkasten: cleared"));
    redaction_round(&bench.kk).await;
    assert_eq!(bench.lines_in_her_chat().await, Vec::<String>::new());
    assert_eq!(outbox_rows(&bench.kk).await, 0, "nothing of it is kept");
}

/// Rows in the bot's outbox table, of any kind and state.
async fn outbox_rows(kk: &Kk) -> i64 {
    kk.engine
        .db
        .run(|c| Ok(c.query_row("SELECT count(*) FROM mxbot_outbox", [], |r| r.get(0))?))
        .await
        .unwrap()
}

/// A screen sent as the first message of an outbox row's send (a check-in in survey-only
/// mode) goes with that row's transaction ID, so a retry after a crash is the same event;
/// nothing of it stays in the outbox table.
#[tokio::test]
async fn a_fresh_screen_sent_for_an_outbox_row_goes_with_its_transaction_id() {
    let bench = kummerkasten_bot_reading_her_chat().await;
    dm::deliver(
        &bench.kk,
        &bench.her_chat(),
        ALICE,
        vec![crate::engine::Msg::note("📝 Something in between")],
    )
    .await;
    bench.in_her_chat().await;
    let who = crate::engine::Who {
        mxid: ALICE.to_owned(),
        rooms: vec![HOUSE.to_owned()],
    };
    let screen = bench
        .kk
        .engine
        .current_screen(&who, CHAT, Utc::now(), chrono::Duration::hours(1))
        .await
        .unwrap();
    let txn = mxbot_common::matrix_sdk::ruma::TransactionId::new();
    let before = bench
        .server
        .requests_to("/send/m.room.message/")
        .await
        .len();
    assert!(dm::deliver_txn(&bench.kk, &bench.her_chat(), ALICE, screen, Some(&txn)).await);
    let posts = bench.server.requests_to("/send/m.room.message/").await;
    assert_eq!(posts.len(), before + 1);
    assert!(
        posts[before].url.path().ends_with(&format!("/{txn}")),
        "{}",
        posts[before].url
    );
    assert!(bench.lines_in_her_chat().await[0].starts_with("post "));
    assert_eq!(outbox_rows(&bench.kk).await, 0);
}

/// The bot restarts while her screen is up: her next tap edits the same message.
#[tokio::test]
async fn after_a_restart_her_next_tap_edits_the_same_screen() {
    let bench = kummerkasten_bot_reading_her_chat().await;
    let (screen, _) = bench.screen().await;
    bench.tap(&screen, "🔐", "$tap").await;
    let lines = bench.lines_in_her_chat().await;
    assert!(
        lines[0].starts_with(&format!("edit {screen} ")),
        "{lines:?}"
    );
    // the edit comes back through the sync: the step is in sight
    bench
        .deliver(
            CHAT,
            vec![from(CHAT, BOT_USER)
                .text_msg("* step")
                .edit(
                    id(&screen),
                    RoomMessageEventContentWithoutRelation::text_plain("step"),
                )
                .event_id(event_id!("$echo"))
                .into_raw_sync()],
        )
        .await;

    let kk = restarted(&bench).await;
    let (_, keys) = bench.screen().await;
    dm::on_reaction(
        &kk,
        &bench.her_chat(),
        user(ALICE),
        &OwnedEventId::try_from("$tap-after").unwrap(),
        &mxbot_common::dispatch::Reaction {
            target: OwnedEventId::try_from(screen.as_str()).unwrap(),
            key: keys[0].clone(),
        },
    )
    .await;
    let lines = bench.lines_in_her_chat().await;
    assert!(
        lines[0].starts_with(&format!("edit {screen} ")),
        "{lines:?}"
    );
    assert!(!lines.iter().any(|l| l.starts_with("post")), "{lines:?}");
    assert_eq!(lines.last().unwrap(), "redact $tap-after");
    assert_eq!(bench.screen().await.0, screen);
}

/// A redaction the server refuses is tried again later; the others in her chat go
/// meanwhile, and once it went nothing is tried any more.
#[tokio::test]
async fn a_redaction_that_fails_is_tried_again_later_and_the_others_go_meanwhile() {
    let bench = kummerkasten_bot_reading_her_chat().await;
    let (screen, _) = bench.screen().await;
    let old = bench.buttons_with_ids().await;
    dm::deliver(
        &bench.kk,
        &bench.her_chat(),
        ALICE,
        vec![crate::engine::Msg::note("📝 Something in between")],
    )
    .await;
    bench.tap(&screen, &old[0].0, "$tap").await;
    bench.in_her_chat().await;
    // the server refuses the first redaction once
    wiremock::Mock::given(wiremock::matchers::method("PUT"))
        .and(wiremock::matchers::path_regex(r"/redact/"))
        .respond_with(mxbot_common::testing::matrix_error(403, "M_FORBIDDEN"))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(bench.server.server().server())
        .await;

    redaction_round(&bench.kk).await;
    let first = bench.lines_in_her_chat().await;
    let mut tried = first.clone();
    tried.sort();
    let mut want = vec![format!("redact {screen}")];
    want.extend(old.iter().map(|(_, r)| format!("redact {r}")));
    want.sort();
    assert_eq!(tried, want, "each tried once");
    redaction_round(&bench.kk).await;
    assert_eq!(
        bench.lines_in_her_chat().await,
        Vec::<String>::new(),
        "the refused one waits"
    );
    redactions_due(&bench.kk).await;
    redaction_round(&bench.kk).await;
    assert_eq!(bench.lines_in_her_chat().await, [first[0].clone()]);
    redactions_due(&bench.kk).await;
    redaction_round(&bench.kk).await;
    assert_eq!(bench.lines_in_her_chat().await, Vec::<String>::new());
}

/// Her screen shown again as it is (a tap on a button the step no longer has, a step shown
/// again): no edit with the same text (before: one, each time).
#[tokio::test]
async fn her_screen_shown_again_unchanged_is_no_edit() {
    let bench = kummerkasten_bot_reading_her_chat().await;
    let who = crate::engine::Who {
        mxid: ALICE.to_owned(),
        rooms: vec![HOUSE.to_owned()],
    };
    let (screen, _) = bench.screen().await;
    for _ in 0..2 {
        let again = bench
            .kk
            .engine
            .current_screen(&who, CHAT, Utc::now(), chrono::Duration::hours(1))
            .await
            .unwrap();
        dm::deliver(&bench.kk, &bench.her_chat(), ALICE, again).await;
    }
    assert_eq!(bench.lines_in_her_chat().await, Vec::<String>::new());
    assert_eq!(bench.screen().await.0, screen);
}

// ── Private chats through the register ──────────────────────────────────────

/// The requests the server got to `part` with `verb`.
async fn asked(bench: &Bench, verb: &str, part: &str) -> usize {
    bench
        .server
        .requests_to(part)
        .await
        .iter()
        .filter(|r| r.method.as_str() == verb)
        .count()
}

/// The chats as the image before the update left them (`residents`: her chat, joined; the
/// far resident's, invited): written into, none opened, nobody greeted again, none left.
#[tokio::test]
async fn the_chats_from_before_the_update_are_written_into_none_is_opened_or_left() {
    let bench = kummerkasten_bot().await;
    let rows = bench
        .kk
        .engine
        .db
        .run(|c| {
            let mut stmt =
                c.prepare("SELECT mxid, dm_room_id, dm_joined FROM residents ORDER BY mxid")?;
            let rows = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<rusqlite::Result<Vec<(String, String, bool)>>>()?;
            Ok(rows)
        })
        .await
        .unwrap();
    assert_eq!(
        rows,
        [
            (ALICE.to_owned(), CHAT.to_owned(), true),
            (FAR.to_owned(), FAR_CHAT.to_owned(), false)
        ]
    );
    // `!kummerkasten`: her menu in her chat, as before
    bench
        .deliver(
            HOUSE,
            vec![from(HOUSE, ALICE)
                .text_msg("!kummerkasten")
                .event_id(event_id!("$open-again"))
                .into_raw_sync()],
        )
        .await;
    let sent = bench.sends().await;
    assert!(
        sent.contains(&"house react 📬 on $open-again".to_owned()),
        "{sent:?}"
    );
    assert!(count(&sent, "chat m.room.encrypted") > 0, "{sent:?}");
    // a change of her name in her chat greets nobody
    bench
        .deliver(
            CHAT,
            vec![from(CHAT, ALICE)
                .member(user(ALICE))
                .previous(
                    mxbot_common::matrix_sdk::ruma::events::room::member::MembershipState::Join,
                )
                .display_name("Alice B.")
                .event_id(event_id!("$renamed"))
                .into_raw_sync()],
        )
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(bench.sends().await, Vec::<String>::new());
    assert_eq!(asked(&bench, "POST", "/createRoom").await, 0);
    assert_eq!(asked(&bench, "POST", "/invite").await, 0);
    assert_eq!(asked(&bench, "POST", "/leave").await, 0);
}
/// The server's `/state` of her chat, failing (502, as many times as asked) while `down` says
/// so, else as [`private_chat`] says.
#[derive(Clone, Default)]
struct Down(Arc<std::sync::atomic::AtomicBool>);

impl Down {
    fn set(&self, down: bool) {
        self.0.store(down, std::sync::atomic::Ordering::SeqCst);
    }
}

impl wiremock::Respond for Down {
    fn respond(&self, _: &wiremock::Request) -> wiremock::ResponseTemplate {
        if self.0.load(std::sync::atomic::Ordering::SeqCst) {
            return wiremock::ResponseTemplate::new(502);
        }
        let member = |who: &str| {
            json!({"type": "m.room.member", "state_key": who, "sender": who,
                   "content": {"membership": "join"}, "event_id": format!("$m-{who}"),
                   "origin_server_ts": 0})
        };
        wiremock::ResponseTemplate::new(200).set_body_json(json!([
            member(BOT_USER),
            member(ALICE),
            {"type": "m.room.encryption", "state_key": "", "sender": BOT_USER,
             "content": {"algorithm": "m.megolm.v1.aes-sha2"}, "event_id": "$enc",
             "origin_server_ts": 0},
        ]))
    }
}

/// From now on the server cannot say what her chat's state is, until [`Down::set`] says
/// otherwise; what the bot held about it is forgotten (it asks).
async fn her_chat_state_down(bench: &Bench) -> Down {
    let down = Down::default();
    down.set(true);
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(format!(
            "/_matrix/client/v3/rooms/{CHAT}/state"
        )))
        .respond_with(down.clone())
        .with_priority(1)
        .mount(bench.server.server().server())
        .await;
    bench.bot.privacy().forget(room(CHAT));
    down
}

/// The server gives `event` out again when asked (a retry fetches it).
async fn serves(bench: &Bench, event: &Raw<AnySyncTimelineEvent>) {
    let body: serde_json::Value = serde_json::from_str(event.json().get()).unwrap();
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path_regex(r"/rooms/[^/]+/event/[^/]+$"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body))
        .mount(bench.server.server().server())
        .await;
}

/// What the bot sent within a few seconds, waiting for `n` lines that say `what`.
async fn sent_until(bench: &Bench, what: &str, n: usize) -> Vec<String> {
    let mut sent = Vec::new();
    for _ in 0..100 {
        sent.extend(bench.sends().await);
        if count(&sent, what) >= n {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    sent
}

/// Her tap while the server cannot say whether her chat is private: not dropped (before: gone,
/// her screen stayed as it was), it counts once the server can.
#[tokio::test]
async fn her_tap_while_the_server_cannot_say_whether_her_chat_is_private_counts_later() {
    let bench = kummerkasten_bot_reading_her_chat().await;
    let (screen, _) = bench.screen().await;
    let down = her_chat_state_down(&bench).await;
    let tap = from(CHAT, ALICE)
        .reaction(id(&screen), "🔐")
        .event_id(event_id!("$tap-unsure"))
        .into_raw_sync();
    serves(&bench, &tap).await;
    bench.deliver(CHAT, vec![tap]).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        bench.lines_in_her_chat().await,
        Vec::<String>::new(),
        "not yet"
    );
    down.set(false);
    pass(31).await;
    let mut lines = Vec::new();
    for _ in 0..100 {
        lines.extend(bench.lines_in_her_chat().await);
        if lines.iter().any(|l| l == "redact $tap-unsure") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        lines[0].starts_with(&format!("edit {screen} ")),
        "her screen moved on: {lines:?}"
    );
    assert_eq!(asked(&bench, "POST", "/leave").await, 0);
}

/// `!kummerkasten` while the server cannot say whether her chat is private: no second chat
/// (before: a new one), her chat comes up once the server can.
#[tokio::test]
async fn opening_her_chat_while_the_server_cannot_say_whether_it_is_private_opens_no_second() {
    let bench = kummerkasten_bot().await;
    let down = her_chat_state_down(&bench).await;
    let open = from(HOUSE, ALICE)
        .text_msg("!kummerkasten")
        .event_id(event_id!("$open-unsure"))
        .into_raw_sync();
    serves(&bench, &open).await;
    bench.deliver(HOUSE, vec![open]).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        asked(&bench, "POST", "/createRoom").await,
        0,
        "no second chat"
    );
    assert_eq!(bench.sends().await, Vec::<String>::new(), "not yet");
    down.set(false);
    pass(31).await;
    let sent = sent_until(&bench, "house react 📬", 1).await;
    assert!(
        sent.contains(&"house react 📬 on $open-unsure".to_owned()),
        "{sent:?}"
    );
    assert!(count(&sent, "chat m.room.encrypted") > 0, "{sent:?}");
    assert_eq!(asked(&bench, "POST", "/createRoom").await, 0);
}

/// A check-in notice while the server cannot say whether her chat is private: tried again
/// later (before: counted as not needed, and never sent).
#[tokio::test]
async fn a_checkin_notice_while_the_server_cannot_say_whether_her_chat_is_private_waits() {
    let bench = kummerkasten_bot().await;
    let run = bench
        .kk
        .engine
        .db
        .run(|c| {
            let plan = crate::checkins::plan(
                c,
                "cleaning",
                &crate::checkins::StartOptions::default(),
                Utc::now(),
                chrono::Duration::hours(24),
            )?;
            crate::checkins::start(c, &plan, ADMIN, Utc::now())
        })
        .await
        .unwrap();
    let down = her_chat_state_down(&bench).await;
    let who = crate::engine::Who {
        mxid: ALICE.to_owned(),
        rooms: vec![HOUSE.to_owned()],
    };
    let her_chat = bench.bot.client.get_room(room(CHAT)).unwrap();
    let txn = mxbot_common::matrix_sdk::ruma::OwnedTransactionId::from("notice-txn");
    let tell = || {
        dm::tell_txn(
            &bench.kk,
            &her_chat,
            &who,
            run,
            crate::engine::CheckinText::Notice,
            &txn,
        )
    };
    assert_eq!(tell().await, dm::Told::Failed);
    down.set(false);
    assert_eq!(tell().await, dm::Told::Sent);
}

/// The far resident joins a chat the server shows someone else in: no introduction, no menu
/// there (before: both), and the chat is not taken as joined.
#[tokio::test]
async fn a_resident_joining_a_chat_that_is_not_private_is_not_greeted_there() {
    let bench = kummerkasten_bot().await;
    let member = |who: &str| {
        json!({"type": "m.room.member", "state_key": who, "sender": who,
               "content": {"membership": "join"}, "event_id": format!("$m-{who}"),
               "origin_server_ts": 0})
    };
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(format!(
            "/_matrix/client/v3/rooms/{FAR_CHAT}/state"
        )))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!([
            member(BOT_USER),
            member(FAR),
            member("@mallory:example.org"),
            {"type": "m.room.encryption", "state_key": "", "sender": BOT_USER,
             "content": {"algorithm": "m.megolm.v1.aes-sha2"}, "event_id": "$enc",
             "origin_server_ts": 0},
        ])))
        .with_priority(1)
        .mount(bench.server.server().server())
        .await;
    let join = far_join(&bench).await;
    bench.deliver(FAR_CHAT, vec![join]).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    pass(22).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(count(&bench.sends().await, "far-chat"), 0);
    let joined = bench
        .kk
        .engine
        .db
        .run(|c| store::resident_by_mxid(c, FAR))
        .await
        .unwrap()
        .unwrap()
        .dm_joined;
    assert!(!joined);
    assert_eq!(asked(&bench, "POST", "/leave").await, 0);
}

/// A check-in running for the house, as an admin starts it.
async fn a_checkin(bench: &Bench) -> i64 {
    bench
        .kk
        .engine
        .db
        .run(|c| {
            let plan = crate::checkins::plan(
                c,
                "cleaning",
                &crate::checkins::StartOptions::default(),
                Utc::now(),
                chrono::Duration::hours(24),
            )?;
            crate::checkins::start(c, &plan, ADMIN, Utc::now())
        })
        .await
        .unwrap()
}

/// The new messages the bot sent into her chat (no edits, no reactions), as (first line,
/// msgtype, `m.mentions`).
async fn said_in_her_chat(bench: &Bench) -> Vec<(String, String, serde_json::Value)> {
    bench
        .server
        .sent()
        .await
        .into_iter()
        .filter(|s| {
            s.room.as_str() == CHAT && s.event_type == "m.room.message" && s.rel_type().is_none()
        })
        .map(|s| {
            (
                s.first_line().to_owned(),
                s.content["msgtype"].as_str().unwrap_or_default().to_owned(),
                s.content["m.mentions"].clone(),
            )
        })
        .collect()
}

/// A check-in's notice and its reminder in her chat, in the full Kummerkasten and in survey-only
/// mode, ring her phone: a text that mentions her (a notice with a mention would not). In
/// survey-only mode the reminder's note does, her screen posted below it again does not. With
/// `checkin_notifies` off: quiet notices, as before.
#[tokio::test]
async fn a_checkin_notice_and_its_reminder_mention_her_unless_switched_off() {
    for (survey, notifies) in [(false, true), (true, true), (false, false), (true, false)] {
        let mut bench = kummerkasten_bot_reading_her_chat().await;
        if survey {
            bench.kk.engine = bench.kk.engine.clone().survey_only(true);
        }
        if !notifies {
            bench
                .kk
                .settings
                .store()
                .set("checkin_notifies", "false")
                .await
                .unwrap();
        }
        let run = a_checkin(&bench).await;
        let who = crate::engine::Who {
            mxid: ALICE.to_owned(),
            rooms: vec![HOUSE.to_owned()],
        };
        let her_chat = bench.bot.client.get_room(room(CHAT)).unwrap();
        let before = said_in_her_chat(&bench).await.len();
        for (which, txn) in [
            (crate::engine::CheckinText::Notice, "notice-txn"),
            (crate::engine::CheckinText::Reminder, "reminder-txn"),
        ] {
            let txn = mxbot_common::matrix_sdk::ruma::OwnedTransactionId::from(txn);
            assert_eq!(
                dm::tell_txn(&bench.kk, &her_chat, &who, run, which, &txn).await,
                dm::Told::Sent,
                "survey {survey}: {which:?}"
            );
        }
        let said = said_in_her_chat(&bench).await.split_off(before);
        let her = r#"{"user_ids":["@alice:example.org"]}"#;
        let (text, notice) = match notifies {
            true => ("m.text", her),
            false => ("m.notice", "{}"),
        };
        let want: Vec<String> = match survey {
            false => vec![
                format!("📊 New check-in! ✨ | {text} | {notice}"),
                format!("🔔 Quick reminder | {text} | {notice}"),
            ],
            true => vec![
                format!("📊 🧹 Cleaning check-in | {text} | {notice}"),
                format!("🔔 Quick reminder | {text} | {notice}"),
                "📊 🧹 Cleaning check-in | m.notice | {}".to_owned(),
            ],
        };
        assert_eq!(
            said.iter()
                .map(|(line, msgtype, mentions)| format!("{line} | {msgtype} | {mentions}"))
                .collect::<Vec<_>>(),
            want,
            "survey {survey}, notifies {notifies}"
        );
    }
}

/// The one exception to reading taps back: 📊 on a check-in's notice or reminder is not read
/// back after a gap or a restart (no row says whose chat a check-in message is in, on purpose);
/// her screen in that chat is.
#[tokio::test]
async fn a_checkin_notice_is_not_among_the_messages_whose_taps_are_read_back() {
    let bench = kummerkasten_bot().await;
    let run = a_checkin(&bench).await;
    let who = crate::engine::Who {
        mxid: ALICE.to_owned(),
        rooms: vec![HOUSE.to_owned()],
    };
    let her_chat = bench.bot.client.get_room(room(CHAT)).unwrap();
    let txn = mxbot_common::matrix_sdk::ruma::OwnedTransactionId::from("notice-txn");
    assert_eq!(
        dm::tell_txn(
            &bench.kk,
            &her_chat,
            &who,
            run,
            crate::engine::CheckinText::Notice,
            &txn
        )
        .await,
        dm::Told::Sent
    );
    let notices: Vec<String> = bench
        .kk
        .engine
        .db
        .run(|c| {
            let mut statement = c.prepare("SELECT event_id FROM checkin_messages")?;
            let ids = statement
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(ids)
        })
        .await
        .unwrap();
    assert_eq!(notices.len(), 1);
    let tracked: Vec<String> = dm::tracked(&bench.kk, room(CHAT))
        .await
        .into_iter()
        .map(|id| id.to_string())
        .collect();
    let (screen, _) = bench.screen().await;
    assert_eq!(tracked, [screen]);
    assert!(!tracked.contains(&notices[0]));
}

/// The homeserver away when a check-in's notice goes: tried again with its transaction ID (the
/// outbox does that), it still rings her phone once it is back.
#[tokio::test]
async fn a_checkin_notice_while_the_homeserver_is_away_still_mentions_her_once_it_is_back() {
    mxbot_common::testing::quick_retries();
    let bench = kummerkasten_bot_reading_her_chat().await;
    let run = a_checkin(&bench).await;
    let who = crate::engine::Who {
        mxid: ALICE.to_owned(),
        rooms: vec![HOUSE.to_owned()],
    };
    let her_chat = bench.bot.client.get_room(room(CHAT)).unwrap();
    let txn = mxbot_common::matrix_sdk::ruma::OwnedTransactionId::from("notice-txn");
    let tell = || {
        dm::tell_txn(
            &bench.kk,
            &her_chat,
            &who,
            run,
            crate::engine::CheckinText::Notice,
            &txn,
        )
    };
    struct While(Arc<std::sync::atomic::AtomicBool>);
    impl wiremock::Match for While {
        fn matches(&self, _: &wiremock::Request) -> bool {
            self.0.load(std::sync::atomic::Ordering::SeqCst)
        }
    }
    let away = Arc::new(std::sync::atomic::AtomicBool::new(true));
    wiremock::Mock::given(wiremock::matchers::method("PUT"))
        .and(wiremock::matchers::path_regex(r"/send/m\.room\.message/"))
        .and(While(Arc::clone(&away)))
        .respond_with(wiremock::ResponseTemplate::new(502))
        .with_priority(1)
        .mount(bench.server.server().server())
        .await;
    let before = said_in_her_chat(&bench).await.len();
    assert_eq!(tell().await, dm::Told::Failed);
    away.store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(tell().await, dm::Told::Sent);
    // every try (the server records the refused ones too) and the one that went through
    let said = said_in_her_chat(&bench).await.split_off(before);
    assert!(said.len() >= 2, "{said:?}");
    let want = (
        "📊 New check-in! ✨".to_owned(),
        "m.text".to_owned(),
        json!({"user_ids": [ALICE]}),
    );
    assert!(said.iter().all(|s| *s == want), "{said:?}");
}

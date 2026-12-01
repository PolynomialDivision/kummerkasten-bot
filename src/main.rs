//! 📮 kummerkasten-bot: feedback, check-ins and ideas for the house, in
//! private Matrix chats. See README.md.

use std::{sync::Arc, time::Duration};

use anyhow::{Context, Result};
use chrono::Utc;
use mxbot_common::{
    dispatch::{Event, InboundBuilder, Kind, Origin, Outcome, OwnEvent, Rooms, Said},
    matrix_sdk::{
        ruma::{events::room::message::MessageType, OwnedEventId, OwnedRoomId},
        Room,
    },
    rooms::DynamicRooms,
    send::{self, SendKey},
    settings::Settings,
    supervise::{supervise, supervise_ticking},
    Bot,
};
use tokio::sync::{Notify, RwLock};

mod access;
mod admin;
mod admin_checkins;
mod admin_results;
mod calendar;
mod catalog;
mod checkins;
mod config;
mod db;
#[cfg(test)]
mod delivery_tests;
mod dm;
mod engine;
mod flow;
mod ideas;
#[cfg(test)]
mod inbound_tests;
mod lifecycle;
mod markup;
mod measures;
mod outbox;
mod plenums;
mod reconcile;
mod results;
mod run_results;
mod scheduler;
mod screens;
mod secrets;
mod stats;
mod store;
mod submissions;
mod summary;
mod survey_file;
mod surveys;
mod time;

/// Where a message goes.
#[derive(Debug, PartialEq)]
enum Route {
    /// `!kk …` from an admin in their verified direct chat.
    Admin,
    /// Anything else: a resident's chat or an authorized room.
    Normal,
}

/// `console`: an admin sent it in their verified direct chat ([`Event::console`]; the console's
/// own commands it answered itself).
fn route(console: bool, body: &str) -> Route {
    if console && is_admin_command(body) {
        Route::Admin
    } else {
        Route::Normal
    }
}

fn is_admin_command(body: &str) -> bool {
    let first = body.split_whitespace().next().unwrap_or("");
    first.eq_ignore_ascii_case("!kk")
}

/// How long the inbound pipeline's ledger keeps a handled event: as long as the bot's own
/// register (`processed_events`) did, and like it with nothing but the event's ID and when it
/// was seen (no room: a chat is a person).
const KEEP_HANDLED: Duration = Duration::from_secs(30 * 24 * 3600);

#[tokio::main]
async fn main() -> Result<()> {
    mxbot_common::health::check_if_asked();
    let config: config::Config =
        mxbot_common::config::load_toml(&mxbot_common::config::config_path_from_args())?;
    mxbot_common::logging::init("kummerkasten_bot");
    config::check_security(&config.security)?;
    config::check_kummerkasten(&config.kummerkasten, &config.security)?;
    let zone = time::Zone::or_env(config.kummerkasten.timezone)?;
    let mode = config.kummerkasten.mode;
    let test = mode == config::Mode::Test;
    let survey = config.kummerkasten.ui == config::Ui::Survey;
    if survey {
        tracing::info!(
            "Survey-only mode: residents see only the check-ins admins start (ui = \"full\" for everything)"
        );
    }
    if test {
        tracing::warn!(
            admins = ?config.security.admin_users,
            "Test mode: own database, only admins have access, check-ins go only to who starts them"
        );
    }
    markup::set_test_mode(test);

    // The Matrix session (crypto store) is the same in both modes; the
    // Kummerkasten's own files are not: test mode never touches live data.
    let store_path = mxbot_common::config::store_path_from_env();
    std::fs::create_dir_all(&store_path)
        .with_context(|| format!("Creating {}", store_path.display()))?;
    let [db_file, key_file, settings_file] = mode.files();
    let db = db::open(&store_path.join(db_file)).await?;
    let keyed = db.run(|c| store::holds_keyed_data(c)).await?;
    let secrets = secrets::Secrets::load_or_create(&store_path.join(key_file), !keyed)?;
    let settings = Settings::load(
        store_path.join(settings_file),
        config.kummerkasten.settings.clone(),
    )
    .await?;
    if let Some(rooms) = config.kummerkasten.rooms.clone() {
        let count = rooms.len();
        let changed = db.run(move |c| store::sync_rooms(c, &rooms)).await?;
        tracing::info!(rooms = count, changed, "Authorized rooms from the config");
    }

    // The plenum's dates come only from the calendar. Without it (or its
    // password) the bot has no dates: the plenums it knows stay as they are,
    // and the round keeps collecting for the next of them.
    if config.kummerkasten.plenum_time.is_some() {
        tracing::warn!(
            "[kummerkasten] plenum_time is ignored: the plenum's dates come from [kummerkasten.calendar]"
        );
    }
    let mut calendar_status = calendar::Status::default();
    let reader = match &config.kummerkasten.calendar {
        None => {
            tracing::warn!(
                "No [kummerkasten.calendar]: no plenum dates; the plenums already known stay as they are"
            );
            None
        }
        Some(cal) => match calendar::Reader::from_config(cal) {
            Ok(reader) => {
                calendar_status.calendar = Some(cal.calendar.clone());
                Some(reader)
            }
            Err(error) => {
                tracing::error!(
                    "{error:#}: no plenum dates; the plenums already known stay as they are"
                );
                None
            }
        },
    };
    db.run(move |conn| {
        plenums::ensure_round(conn, Utc::now())?;
        Ok(())
    })
    .await?;

    let authorized = db.run(|c| store::authorized_rooms(c)).await?;
    let rooms = DynamicRooms::new(
        authorized
            .iter()
            .filter_map(|(id, _)| OwnedRoomId::try_from(id.as_str()).ok()),
    );
    // Residents' chats are created by the bot, never joined on invitation:
    // `[security]` lets only admins invite it, into authorized rooms.
    let bot = Bot::builder("kummerkasten-bot", env!("CARGO_PKG_VERSION"))
        .store_path(&store_path)
        .settings(settings.store().clone())
        .dynamic_rooms(rooms.clone())
        .admin_help(admin::SHORT_HELP)
        .start(&config.matrix, &config.security)
        .await?;

    let engine = engine::Engine::new(db, secrets, zone)
        .with_threshold({
            let settings = settings.clone();
            Arc::new(move || settings.get().privacy_threshold() as i64)
        })
        .survey_only(survey);
    let wake = Arc::new(Notify::new());
    let screens = dm::screens(&bot.client, &engine, &wake);
    let chats = dm::chats(&bot.client, bot.privacy(), &engine.db);
    let kk = dm::Kk {
        client: bot.client.clone(),
        bot: bot.user_id.clone(),
        engine,
        settings,
        rooms,
        ops: Arc::new(RwLock::new(())),
        wake,
        pending_starts: Arc::default(),
        test_users: test.then(|| Arc::new(config.security.admin_users.clone())),
        managed_rooms: config.kummerkasten.rooms.clone().map(Arc::new),
        calendar: Arc::new(std::sync::Mutex::new(calendar_status)),
        screens,
        chats,
        edits: dm::edits(&bot.client),
        round_failure: Arc::default(),
    };

    inbound(&bot, &kk).await?.start().await?;

    bot.initial_sync().await;
    tracing::info!("Initial sync complete");
    // Survey-only mode: menus and drafts of the full Kummerkasten go.
    if survey {
        dm::survey_cleanup(&kk).await;
    }
    // What a screen had to wait for (the server away), as long as the bot runs.
    supervise("screen updates", kk.screens.clone().run());
    // Screens a crash left behind, before anyone taps on them.
    dm::resume_screens(&kk).await;
    // A message a stop interrupted while it was being sent goes again with its transaction
    // ID (one event).
    outbox::outbox(&kk.engine.db).reconcile().await?;
    // The calendar first, so the clock never announces a date it would
    // change a moment later. Both run as long as the bot: one that ends ends
    // the bot (Docker starts it again), one without a round in time makes
    // the container unhealthy.
    if let Some(mut reader) = reader {
        calendar::sync(&kk, &mut reader).await;
        supervise_ticking(
            "plenum calendar",
            3 * (reader.every() + calendar::SLOW_READ),
            |alive| calendar::run(kk.clone(), reader, alive),
        );
    }
    supervise_ticking("scheduler", scheduler::STALLED_AFTER, |alive| {
        scheduler::run(kk.clone(), alive)
    });
    bot.run().await
}

/// What the bot receives, through the inbound pipeline: messages, taps and memberships in
/// residents' chats and authorized rooms (taps anywhere: an entry message decides), the
/// echoes of its own screens, admin commands from an admin's verified chat. Each room's
/// events in order, rooms side by side. The register of events handled before the pipeline
/// is taken over with its times.
async fn inbound(bot: &Bot, kk: &dm::Kk) -> Result<InboundBuilder> {
    let handled = kk.engine.db.run(|c| store::processed(c)).await?;
    let handled = handled.into_iter().filter_map(|(id, seen)| {
        Some((
            OwnedEventId::try_from(id).ok()?,
            std::time::SystemTime::from(seen),
        ))
    });
    Ok(bot
        .inbound()
        .require_encryption()
        // In a resident's chat only what is encrypted counts, whatever the store knows of
        // the chat: a message in the clear could have been made up by the server.
        .require_encryption_in(Rooms::check({
            let kk = kk.clone();
            move |event: Event| {
                let kk = kk.clone();
                async move { kk.is_chat(&event.room).await }
            }
        }))
        .keep_handled(KEEP_HANDLED)
        .keep_ids_only()
        .handled_before_at(handled)
        // Taps the sync left out (a restart, a gap), read back from the server on the live
        // screens and the entry messages; kept like any other (their IDs only).
        .recover_reactions({
            let kk = kk.clone();
            move |room: OwnedRoomId| {
                let kk = kk.clone();
                async move { dm::tracked(&kk, &room).await }
            }
        })
        .rooms(Rooms::check_kind({
            let kk = kk.clone();
            move |event: Event, kind: Kind| {
                let kk = kk.clone();
                async move { kind == Kind::Reaction || kk.takes(&event.room).await }
            }
        }))
        .on_own({
            let kk = kk.clone();
            move |event: Event, own: OwnEvent| {
                let kk = kk.clone();
                async move {
                    let screen = match own {
                        OwnEvent::Said(_) => event.event_id.clone(),
                        OwnEvent::Edit(edit) => edit.target,
                        _ => return,
                    };
                    dm::on_own_message(&kk, &event.room, &screen).await;
                }
            }
        })
        .on_message({
            let kk = kk.clone();
            move |event: Event, said: Said| {
                let kk = kk.clone();
                async move { on_message(&kk, &event, &said).await }
            }
        })
        .on_reaction({
            let kk = kk.clone();
            move |event: Event, reaction: mxbot_common::dispatch::Reaction| {
                let kk = kk.clone();
                async move {
                    let (room, sender, tap) = (&event.room, &event.sender, &event.event_id);
                    if kk.is_chat(room).await {
                        dm::on_reaction(&kk, room, sender, tap, &reaction).await
                    } else {
                        dm::on_entry_reaction(&kk, room, sender, tap, &reaction).await
                    }
                }
            }
        })
        .on_member({
            let kk = kk.clone();
            move |event: Event, member: mxbot_common::dispatch::Member| {
                let kk = kk.clone();
                async move {
                    if !kk.is_chat(&event.room).await {
                        dm::on_authorized_join(&kk, &member).await;
                    } else if event.origin != Origin::Retry
                        && dm::waits_after_join(&kk.bot, &member)
                    {
                        // Again after the grace, from the ledger (a restart meanwhile too);
                        // the chat's other events go on meanwhile.
                        return Outcome::RetryIn(dm::FEDERATED_JOIN_GRACE);
                    } else {
                        return dm::on_member(&kk, &event.room, &member).await;
                    }
                    Outcome::Done
                }
            }
        }))
}

/// A message: an admin's command or upload from their verified chat, a resident's message in
/// their chat, `!kummerkasten` in an authorized room.
async fn on_message(kk: &dm::Kk, event: &Event, said: &Said) -> Outcome {
    let room = &event.room;
    // A survey file an admin uploads in their chat with the bot.
    if let (true, MessageType::File(file)) = (event.console, said.msgtype()) {
        let reply = admin_checkins::upload(kk, &event.sender, file).await;
        answer_admin(kk, room, &event.event_id, &reply).await;
        return Outcome::Done;
    }
    let body = match said.msgtype() {
        MessageType::Text(text) => text.body.trim().to_owned(),
        _ => String::new(),
    };
    match route(event.console, &body) {
        Route::Admin => {
            let reply = match admin_checkins::export_request(&body) {
                Some(key) => send_survey_file(kk, room, &key).await,
                None => admin::run(kk, &event.sender, &body).await,
            };
            answer_admin(kk, room, &event.event_id, &reply).await;
            Outcome::Done
        }
        // What the console let through from an admin's chat that is no admin command counts
        // only where anyone's would.
        Route::Normal if event.console && !kk.takes(room).await => Outcome::Done,
        Route::Normal => {
            if kk.is_chat(room).await {
                if is_admin_command(&body) {
                    // Not an admin (or not their verified chat).
                    dm::track(kk, room, &event.event_id, true).await;
                    if let Ok(answer) = send::post(
                        room,
                        &markup::notice(
                            "🔒 `!kk` is for admins, in their verified direct chat with me.",
                        ),
                        &SendKey::fresh(),
                    )
                    .await
                    {
                        dm::track(kk, room, &answer, true).await;
                    }
                    return Outcome::Done;
                }
                dm::on_message(kk, room, &event.sender, &event.event_id, said).await
            } else {
                dm::on_room_message(kk, room, &event.sender, &event.event_id, said).await
            }
        }
    }
}

/// Answer an admin's command (or upload) where it came from. In their
/// Kummerkasten chat the command and the answer are messages after the
/// screen (it isn't edited above them), cleared with the round.
async fn answer_admin(kk: &dm::Kk, room: &Room, asked: &OwnedEventId, reply: &str) {
    match send::post(room, &markup::notice(reply), &SendKey::fresh()).await {
        Ok(answer) if kk.is_chat(room).await => {
            dm::track(kk, room, asked, false).await;
            dm::track(kk, room, &answer, false).await;
        }
        Ok(_) => {}
        Err(error) => tracing::warn!(%error, "Could not answer an admin"),
    }
}

/// `!kk survey <key> export`: the template as a .toml attachment. Returns
/// the answer to go with it.
async fn send_survey_file(kk: &dm::Kk, room: &Room, key: &str) -> String {
    let (name, toml) = match admin_checkins::export_file(kk, key).await {
        Ok(file) => file,
        Err(error) => return format!("😕 {error:#}"),
    };
    let file = mxbot_common::media::Attachment::new(
        name.as_str(),
        mime::TEXT_PLAIN_UTF_8,
        toml.into_bytes(),
    );
    let file = mxbot_common::format::Message::file(std::sync::Arc::new(file));
    let sent = send::post(room, &file, &SendKey::fresh()).await;
    match sent {
        Ok(event_id) => {
            if kk.is_chat(room).await {
                dm::track(kk, room, &event_id, false).await;
            }
            format!(
                "📎 Here is **{name}**.\n✏️ Change it and upload it again: it replaces the survey while it was never started."
            )
        }
        Err(error) => {
            tracing::warn!(%error, "Could not send a survey file");
            "😕 I couldn't send the file. Please try again.".to_owned()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_admins_in_their_verified_chat_reach_admin_commands() {
        // The console said: an admin, in their verified, encrypted chat.
        assert_eq!(route(true, "!kk rooms add !r:x"), Route::Admin);
        // Anyone else: a resident in their chat, anyone in a room, is
        // routed as a normal message (and told `!kk` is for admins).
        assert_eq!(route(false, "!kk rooms add !r:x"), Route::Normal);
        assert_eq!(route(true, "!menu"), Route::Normal);
        assert!(!is_admin_command("!kkk"));
    }
}

//! Residents' private chats on the Matrix side: opening them, sending what
//! the engine says (and tracking every event for redaction), and turning
//! messages and taps into engine input: each only after checking that the
//! chat is still just the bot and that resident, encrypted (mxbot-common's
//! register and its one verdict: asked of the server, held while the synced
//! state agrees), and, fresh from the server, that they are still in an
//! authorized room. When the server cannot say whether a chat is private, a
//! message or tap is handed over again later, nothing is opened instead and
//! no chat is left for it.

use std::sync::Arc;

use anyhow::{Context, Result};
use chrono::Utc;
use mxbot_common::{
    command::{Commands, Parsed, Spec},
    dispatch::{Member, Outcome, Reaction, Said},
    live::{self, Live, Purpose, Show, View},
    matrix_sdk::{
        ruma::{
            events::{room::member::MembershipState, room::message::MessageType},
            EventId, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, TransactionId, UserId,
        },
        Client, Room, RoomState,
    },
    outbox::{memory::MemoryStore, Outbox, Policy},
    private::{self, Chats, Joined, Privacy},
    reaction::{self, Buttons},
    rooms::DynamicRooms,
    send::{self, Occurrence, SendKey},
    settings::Settings,
};
use tokio::sync::{Notify, RwLock};

use crate::{
    access,
    checkins::{self, Batch},
    config::Tunables,
    engine::{CheckinText, Engine, Input, Kind, Msg, Who},
    flow::MenuItem,
    markup,
    reconcile::{self, Failure, Homeserver},
    screens, store,
};

/// The 📮 on entry messages (and 📈 / 💡 under a plenum summary).
pub const ENTRY: &str = "📮";
pub const RESULTS: &str = "📈";
pub const IDEAS: &str = "💡";

/// Everything the handlers share. Cheap to clone.
#[derive(Clone)]
pub struct Kk {
    pub client: Client,
    pub bot: OwnedUserId,
    pub engine: Engine,
    pub settings: Settings<Tunables>,
    pub rooms: DynamicRooms,
    /// Keeps what changes conversations from running into each other: the handlers of a
    /// message, tap or join take it to read (chats side by side, each chat's events in
    /// order in its queue), everything else that changes a conversation (the scheduler, the
    /// calendar, opening a chat, a check-in into a chat in survey mode, screens shown again
    /// at the start, completing a plenum) to write.
    pub ops: Arc<RwLock<()>>,
    /// Wakes the job runner (redactions, notices).
    pub wake: Arc<Notify>,
    /// Check-in starts admins planned and haven't confirmed yet.
    pub pending_starts: Arc<std::sync::Mutex<PendingStarts>>,
    /// Test mode: only these (the admins) have access at all, and check-ins
    /// go only to the admin who starts them. `None`: live.
    pub test_users: Option<Arc<Vec<String>>>,
    /// The rooms from the config (`[[kummerkasten.rooms]]`); `None`: admins
    /// manage them with `!kk rooms …`.
    pub managed_rooms: Option<Arc<Vec<crate::config::RoomConfig>>>,
    /// Where the plenum's dates come from, and how the last read went.
    pub calendar: Arc<std::sync::Mutex<crate::calendar::Status>>,
    /// The residents' screens ([`screens`]).
    pub screens: Screens,
    /// The residents' chats: mxbot-common's register over `residents` ([`chats`]).
    pub chats: Chats<Residents>,
    /// Edits of what the bot posted in house rooms (summaries amended by an update):
    /// through live, in memory ([`edit_notice`]).
    pub edits: Live<live::Given, MemoryStore>,
    /// The first failure of the clock's running round, for the status file
    /// ([`crate::scheduler`]).
    pub round_failure: Arc<std::sync::Mutex<Option<String>>>,
}

/// The residents' chats as the bot keeps them, in `residents` (`dm_room_id`, `dm_joined`):
/// the register's book. Nothing else is kept for it.
#[derive(Clone)]
pub struct Residents(pub crate::db::Db);

impl private::Book for Residents {
    async fn chat_of(&self, user: &UserId) -> Result<Option<private::Kept>> {
        let mxid = user.to_string();
        let resident = self
            .0
            .run(move |c| store::resident_by_mxid(c, &mxid))
            .await?;
        Ok(resident.and_then(|r| {
            Some(private::Kept {
                room: OwnedRoomId::try_from(r.dm_room_id?).ok()?,
                joined: Some(r.dm_joined),
            })
        }))
    }

    async fn owner_of(&self, room: &RoomId) -> Result<Option<OwnedUserId>> {
        let room_id = room.to_string();
        let resident = self
            .0
            .run(move |c| store::resident_by_room(c, &room_id))
            .await?;
        Ok(resident.and_then(|r| OwnedUserId::try_from(r.mxid).ok()))
    }

    async fn keep(&self, user: &UserId, room: &RoomId) -> Result<()> {
        let (mxid, room_id) = (user.to_string(), room.to_string());
        self.0.run(move |c| store::set_dm(c, &mxid, &room_id)).await
    }

    /// Greeted once: when `dm_joined` turns on.
    async fn joined(&self, user: &UserId, room: &RoomId) -> Result<bool> {
        let (mxid, room_id) = (user.to_string(), room.to_string());
        self.0
            .run(move |c| {
                let Some(resident) = store::resident_by_mxid(c, &mxid)? else {
                    return Ok(false);
                };
                if resident.dm_joined || resident.dm_room_id.as_deref() != Some(room_id.as_str()) {
                    return Ok(false);
                }
                store::set_joined(c, &mxid)?;
                Ok(true)
            })
            .await
    }
}

/// The register of the residents' chats, judged by the bot's one verdict (`privacy`:
/// [`mxbot_common::Bot::privacy`]).
pub fn chats(client: &Client, privacy: private::Verdicts, db: &crate::db::Db) -> Chats<Residents> {
    Chats::new(client.clone(), privacy, Residents(db.clone()))
}

pub type PendingStarts =
    std::collections::HashMap<String, (crate::checkins::Plan, std::time::Instant)>;

impl Kk {
    pub fn is_test(&self) -> bool {
        self.test_users.is_some()
    }

    /// Whether `user` may use the Kummerkasten in this mode at all.
    pub fn may_use(&self, user: &str) -> bool {
        self.test_users
            .as_ref()
            .is_none_or(|users| users.iter().any(|u| u == user))
    }

    pub async fn authorized_rooms(&self) -> Vec<OwnedRoomId> {
        let rooms = self
            .engine
            .db
            .run(|c| store::authorized_rooms(c))
            .await
            .unwrap_or_default();
        rooms
            .into_iter()
            .filter_map(|(id, _)| OwnedRoomId::try_from(id).ok())
            .collect()
    }

    /// `user` with the authorized rooms they are in right now (asked of
    /// the server); `None` without access.
    pub async fn who(&self, user: &UserId) -> Option<Who> {
        self.who_checked(user).await.ok().flatten()
    }

    /// [`Kk::who`], with "the server couldn't say" (`Err`) apart from "not
    /// a member" (`None`): only the second locks a chat and drops what
    /// they were answering.
    pub async fn who_checked(&self, user: &UserId) -> Result<Option<Who>> {
        // Test mode: nobody but the admins, whichever room they are in.
        if !self.may_use(user.as_str()) {
            return Ok(None);
        }
        let rooms = self.authorized_rooms().await;
        let joined = access::joined_rooms(&self.client, &rooms, user).await?;
        Ok((!joined.is_empty()).then(|| Who {
            mxid: user.to_string(),
            rooms: joined,
        }))
    }

    /// Whether the chat is still exactly the bot and `user`, joined and encrypted (the bot's
    /// one verdict), or the server could not say.
    pub async fn chat_privacy(&self, room: &Room, user: &UserId) -> Privacy {
        self.chats.check(room, user).await
    }

    async fn resident_of(&self, room: &Room) -> Option<store::Resident> {
        let room_id = room.room_id().to_string();
        self.engine
            .db
            .run(move |c| store::resident_by_room(c, &room_id))
            .await
            .ok()
            .flatten()
    }

    pub async fn is_chat(&self, room: &Room) -> bool {
        self.resident_of(room).await.is_some()
    }

    /// Whether the Kummerkasten takes messages and memberships from `room`: a resident's
    /// chat or an authorized room. (Taps it takes from anywhere: an entry message decides.)
    pub async fn takes(&self, room: &Room) -> bool {
        self.is_chat(room).await
            || self
                .authorized_rooms()
                .await
                .iter()
                .any(|r| r == room.room_id())
    }
}

/// Send `msgs` to `mxid`'s chat `room`, tracking every event (edits too:
/// they carry content).
///
/// A chat has one screen, the message whose buttons work: a live message
/// ([`Screens`]). A new screen edits it in place while it is still the last
/// message in the chat and part of the current flow
/// ([`store::screen_is_editable`]); its buttons are brought in line with the
/// new view. Otherwise (something was said after it, the flow ended, an older
/// screen) a fresh screen is sent and the old one is redacted right away. Notes
/// and receipts are messages of their own; a receipt with buttons (the
/// deletion code) becomes the screen but is never edited.
pub async fn deliver(kk: &Kk, room: &Room, mxid: &str, msgs: Vec<Msg>) {
    deliver_txn(kk, room, mxid, msgs, None).await;
}

/// [`deliver`], the first new message sent with `txn` (the outbox's, so a
/// retry after a crash isn't posted twice). Returns whether that first
/// message went out (nothing to send counts as out).
pub async fn deliver_txn(
    kk: &Kk,
    room: &Room,
    mxid: &str,
    msgs: Vec<Msg>,
    mut txn: Option<&TransactionId>,
) -> bool {
    let mut first = None;
    for msg in msgs {
        if msg.live {
            let shown = show_screen(kk, room, mxid, msg, txn.take()).await;
            first.get_or_insert(shown);
            continue;
        }
        let content = markup::notice_or_alert(&msg.text, msg.notify.as_deref());
        let sent = send::post(room, &content, &key_of(txn.take())).await;
        let event_id = match sent {
            Ok(id) => id,
            Err(error) => {
                // Carry on: a screen after a lost note is what keeps the
                // chat usable; the flow has moved on already.
                tracing::warn!(%error, "Could not send to a Kummerkasten chat");
                first.get_or_insert(false);
                continue;
            }
        };
        first.get_or_insert(true);
        record(kk, room, &event_id, msg.in_session()).await;
    }
    first.unwrap_or(true)
}

/// Said when handling a tap or message failed on the bot's side. Nothing
/// about what went wrong: the chat holds private text, logs hold the error.
const SORRY: &str = "😕 Something went wrong on my side. Please try that again, or send `!menu`.";

/// The server couldn't confirm they're still in the house: nothing done,
/// nothing lost.
const UNSURE: &str =
    "📡 I couldn't check that with the server just now.\n⏳ Nothing is lost: please try again in a moment.";

/// Show `msg` as the chat's screen: edit the current one, or send a fresh
/// one (with `txn` if given). Returns whether it is shown (or out, waiting
/// for its buttons).
async fn show_screen(
    kk: &Kk,
    room: &Room,
    mxid: &str,
    msg: Msg,
    txn: Option<&TransactionId>,
) -> bool {
    let room_id = room.room_id().to_owned();
    let current = kk
        .engine
        .screen_event(mxid)
        .await
        .ok()
        .flatten()
        .filter(|(r, _)| r == room_id.as_str())
        .and_then(|(_, e)| OwnedEventId::try_from(e).ok());
    let mut editable = false;
    // A receipt (the deletion code) is never edited.
    if let (Some(event), false) = (&current, msg.kind == Kind::Receipt) {
        let (r, e) = (room_id.to_string(), event.to_string());
        let (can, had) = kk
            .engine
            .db
            .run(move |c| {
                Ok((
                    store::screen_is_editable(c, &r, &e)?,
                    store::screen_buttons(c, &r, &e)?.unwrap_or_default(),
                ))
            })
            .await
            .unwrap_or_default();
        // Element orders a message's reactions by when each key first came
        // under it, even if it was taken away since: an edit to other
        // buttons puts the ones used before (⬅️) at their old place. Harmless
        // while all are shown; with more than Element shows, a fresh screen,
        // so the step buttons it puts first are the ones in sight.
        editable = can && screens::can_edit_reaction_order(&had, &msg.buttons);
        // what the bot's ledger says is under it, if the server can't say
        kk.screens.know_buttons(&room_id, event, buttons_of(&had));
    }
    kk.screens.source().will_show(&room_id, msg);
    let how = match editable {
        true => Show::default(),
        false => Show::anew(false),
    };
    let how = match txn {
        Some(txn) => how.keyed(SendKey::stored(txn.to_owned())),
        None => how,
    };
    match kk.screens.show_as(SCREEN, &room_id, how).await {
        Ok(out) => out,
        Err(error) => {
            tracing::error!(%error, "Could not show a screen");
            false
        }
    }
}

/// The live message of a chat: its screen (the room is the chat).
pub const SCREEN: &str = "screen";

/// The residents' screens, one per chat ([`mxbot_common::live`]). Kept in
/// memory only: what waits for the server is shown again after a restart from
/// the saved step ([`resume_screens`]).
pub type Screens = Live<Screen, MemoryStore>;

/// The screens of `engine`'s chats, sent through `client`; `wake` wakes the
/// clock when a replaced screen is to be redacted.
pub fn screens(client: &Client, engine: &Engine, wake: &Arc<Notify>) -> Screens {
    let outbox = Outbox::new("screens", MemoryStore::default()).with_policy(Policy {
        forget_done: true,
        ..Policy::default()
    });
    Live::new(
        client.clone(),
        Screen {
            engine: engine.clone(),
            wake: Arc::clone(wake),
            views: Arc::default(),
        },
        outbox,
    )
    .reading_buttons_back()
    .reposting_refused_edits()
}

/// The bot's side of the screens: where they are (the sessions), what each
/// shows (the view the engine gave last, in memory until it is shown) and the
/// bookkeeping of every event it sends, so all of it is redacted with the flow
/// or round.
#[derive(Clone)]
pub struct Screen {
    engine: Engine,
    wake: Arc<Notify>,
    views: Arc<std::sync::Mutex<Views>>,
}

/// Per chat the view to show (numbered) and the number of the one rendered last.
#[derive(Default)]
struct Views {
    next: u64,
    to_show: std::collections::HashMap<OwnedRoomId, (u64, Msg)>,
    rendered: std::collections::HashMap<OwnedRoomId, u64>,
}

impl Screen {
    /// `room`'s screen is to show `msg` (rendered when it goes out).
    fn will_show(&self, room: &RoomId, msg: Msg) {
        let mut views = self.views.lock().unwrap_or_else(|e| e.into_inner());
        views.next += 1;
        let n = views.next;
        views.to_show.insert(room.to_owned(), (n, msg));
    }

    fn view(&self, room: &RoomId) -> Option<Msg> {
        let views = self.views.lock().unwrap_or_else(|e| e.into_inner());
        views.to_show.get(room).map(|(_, msg)| msg.clone())
    }

    /// The view `room` shows now is the one rendered last: it is not kept (its
    /// text may hold a deletion code), unless a newer one waits.
    fn shown(&self, room: &RoomId) {
        let mut views = self.views.lock().unwrap_or_else(|e| e.into_inner());
        let rendered = views.rendered.remove(room);
        if rendered.is_some() && views.to_show.get(room).map(|(n, _)| *n) == rendered {
            views.to_show.remove(room);
        }
    }

    async fn resident(&self, room: &RoomId) -> Option<String> {
        let room = room.to_string();
        self.engine
            .db
            .run(move |c| store::resident_by_room(c, &room))
            .await
            .ok()
            .flatten()
            .map(|r| r.mxid)
    }
}

impl live::Source for Screen {
    async fn shown(&self) -> Vec<live::Shown> {
        self.engine
            .db
            .run(|c| store::screens(c))
            .await
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(room, event)| {
                let room = OwnedRoomId::try_from(room).ok()?;
                let event = OwnedEventId::try_from(event).ok()?;
                Some(live::Shown::new(SCREEN, &room, &event).taps())
            })
            .collect()
    }

    async fn render(&self, _id: &str, room: &RoomId, purpose: Purpose) -> Option<View> {
        let mut views = self.views.lock().unwrap_or_else(|e| e.into_inner());
        let (n, msg) = views.to_show.get(room).cloned()?;
        views.rendered.insert(room.to_owned(), n);
        // only a new message rings a phone; an edit of the screen notifies nobody anyway
        let notify = match purpose {
            Purpose::Post => msg.notify.as_deref(),
            Purpose::Edit => None,
        };
        Some(View::new(markup::notice_or_alert(&msg.text, notify)).buttons(&msg.buttons))
    }

    async fn posted(&self, _id: &str, room: &RoomId, event: &EventId) {
        let receipt = self.view(room).is_some_and(|m| m.kind == Kind::Receipt);
        let Some(mxid) = self.resident(room).await else {
            return;
        };
        let old = self
            .engine
            .screen_event(&mxid)
            .await
            .ok()
            .flatten()
            .filter(|(r, _)| r == room.as_str())
            .map(|(_, e)| e);
        let (r, e) = (room.to_string(), event.to_string());
        if let Err(error) = self
            .engine
            .db
            .run(move |c| store::record_event(c, &r, &e, !receipt))
            .await
        {
            tracing::error!(%error, "Could not record a chat event");
        }
        // Known as the screen before its buttons arrive: a tap meanwhile is
        // handled, and the screen stays pending until they are all there.
        if let Err(error) = self.engine.screen_shown(&mxid, event.as_str(), false).await {
            tracing::error!(%error, "Could not remember the live screen");
        }
        // The screen it replaces goes now, not at the end of the flow (a
        // receipt replaces none: it is no step of the flow).
        let replaced = match old {
            Some(old) if !receipt && old != event.as_str() => {
                let r = room.to_string();
                self.engine
                    .db
                    .run(move |c| store::replace_screen(c, &r, &old))
                    .await
            }
            _ => Ok(0),
        };
        match replaced {
            Ok(n) if n > 0 => self.wake.notify_one(),
            Ok(_) => {}
            Err(error) => tracing::error!(%error, "Could not mark a replaced screen"),
        }
    }

    async fn buttons_placed(&self, _id: &str, room: &RoomId, event: &EventId, buttons: &Buttons) {
        let in_session = self.view(room).is_none_or(|m| m.kind != Kind::Receipt);
        let now: Vec<(String, String)> = buttons
            .0
            .iter()
            .map(|(key, reaction)| (key.clone(), reaction.to_string()))
            .collect();
        let (r, e) = (room.to_string(), event.to_string());
        let saved = self
            .engine
            .db
            .run(move |c| {
                let before = store::screen_buttons(c, &r, &e)?.unwrap_or_default();
                // each tracked with the message: it goes (redacted) when it does
                for (_, reaction) in &now {
                    store::record_button(c, &r, reaction, &e, in_session)?;
                }
                // taken away: nothing left to redact
                for (_, reaction) in before
                    .iter()
                    .filter(|(_, x)| !now.iter().any(|(_, y)| x == y))
                {
                    store::forget_event(c, &r, reaction)?;
                }
                store::set_screen_buttons(c, &r, &e, &now)
            })
            .await;
        if let Err(error) = saved {
            tracing::error!(%error, "Could not remember the screen's buttons");
        }
    }

    async fn edited(&self, _id: &str, room: &RoomId, event: &EventId, edit: &EventId) {
        let (r, e, x) = (room.to_string(), event.to_string(), edit.to_string());
        if let Err(error) = self
            .engine
            .db
            .run(move |c| store::record_edit(c, &r, &x, &e))
            .await
        {
            tracing::error!(%error, "Could not record a screen edit");
        }
    }

    async fn showing(&self, _id: &str, room: &RoomId, event: &EventId, complete: bool) {
        self.shown(room);
        let Some(mxid) = self.resident(room).await else {
            return;
        };
        if let Err(error) = self
            .engine
            .screen_shown(&mxid, event.as_str(), complete)
            .await
        {
            tracing::error!(%error, "Could not confirm the screen");
        }
    }
}

/// The bot's buttons as its ledger has them (`(key, reaction)`).
fn buttons_of(had: &[(String, String)]) -> Buttons {
    Buttons(
        had.iter()
            .filter_map(|(key, reaction)| {
                Some((key.clone(), OwnedEventId::try_from(reaction.as_str()).ok()?))
            })
            .collect(),
    )
}

/// Buttons `keys` under `event_id` (a check-in notice's 📊), each tracked with
/// the message.
async fn place_buttons(
    kk: &Kk,
    room: &Room,
    event_id: &OwnedEventId,
    keys: &[String],
    key: &SendKey,
    in_session: bool,
) {
    let placed = reaction::seed(room, event_id, keys, key).await;
    for (_, reaction) in placed.0 {
        let (r, x, e) = (
            room.room_id().to_string(),
            reaction.to_string(),
            event_id.to_string(),
        );
        if let Err(error) = kk
            .engine
            .db
            .run(move |c| store::record_button(c, &r, &x, &e, in_session))
            .await
        {
            tracing::error!(%error, "Could not record a button");
        }
    }
}

/// The key of a send: the outbox's transaction ID as it is, or a fresh one.
fn key_of(txn: Option<&TransactionId>) -> SendKey {
    match txn {
        Some(txn) => SendKey::stored(txn.to_owned()),
        None => SendKey::fresh(),
    }
}

/// The bot's messages in `room` whose taps are read back after a gap: the
/// resident's live screen there ([`Screens::tracked`]), and in an authorized
/// room the entry messages ([`store::tracked_entries`]).
pub async fn tracked(kk: &Kk, room: &RoomId) -> Vec<OwnedEventId> {
    let mut tracked = kk.screens.tracked(room).await;
    let room = room.to_string();
    let entries = kk
        .engine
        .db
        .run(move |c| store::tracked_entries(c, &room))
        .await
        .unwrap_or_default();
    tracked.extend(
        entries
            .into_iter()
            .filter_map(|id| OwnedEventId::try_from(id).ok()),
    );
    tracked
}

/// One of the bot's own messages in a chat came back through sync: the
/// screen it shows (`screen`: the message, or the one it edits) is in sight now.
pub async fn on_own_message(kk: &Kk, room: &Room, screen: &OwnedEventId) {
    if !kk.is_chat(room).await {
        return;
    }
    if let Err(error) = kk
        .engine
        .screen_echoed(room.room_id().as_str(), screen.as_str())
        .await
    {
        tracing::error!(%error, "Could not note an echoed screen");
    }
}

/// Screens whose last view wasn't confirmed as shown (a crash between
/// saving a step and showing it, a button that could not be added): show
/// them again. At startup; between starts the next tap does the same.
pub async fn resume_screens(kk: &Kk) {
    let pending = match kk
        .engine
        .db
        .run(|c| crate::engine::pending_screens(c))
        .await
    {
        Ok(pending) => pending,
        Err(error) => {
            tracing::error!(%error, "Reading pending screens failed");
            return;
        }
    };
    let ttl = kk.settings.get().session_ttl();
    for (mxid, room_id) in pending {
        let Some(room) = OwnedRoomId::try_from(room_id.as_str())
            .ok()
            .and_then(|id| kk.client.get_room(&id))
            .filter(|r| r.state() == RoomState::Joined)
        else {
            continue;
        };
        let Ok(user) = OwnedUserId::try_from(mxid.as_str()) else {
            continue;
        };
        let _op = kk.ops.write().await;
        let Some(who) = kk.who(&user).await else {
            continue;
        };
        // not private, or the server could not say: their next tap or the next start
        if !kk.chat_privacy(&room, &user).await.is_private() {
            continue;
        }
        match kk
            .engine
            .current_screen(&who, &room_id, Utc::now(), ttl)
            .await
        {
            Ok(msgs) => deliver(kk, &room, &mxid, msgs).await,
            Err(error) => tracing::error!(%error, "Could not show a pending screen"),
        }
    }
    kk.wake.notify_one();
}

/// Track an event in a resident's chat (see [`store::record_event`]).
pub async fn track(kk: &Kk, room: &Room, event_id: &OwnedEventId, in_session: bool) {
    record(kk, room, event_id, in_session).await;
}

async fn record(kk: &Kk, room: &Room, event_id: &OwnedEventId, in_session: bool) {
    let (room_id, id) = (room.room_id().to_string(), event_id.to_string());
    if let Err(error) = kk
        .engine
        .db
        .run(move |c| store::record_event(c, &room_id, &id, in_session))
        .await
    {
        tracing::error!(%error, "Could not record a chat event");
    }
}

/// Take a tap away again, so the same button can be pressed next time (if
/// the bot may; handed over twice, it is taken away once).
async fn consume(room: &Room, tap: &OwnedEventId) {
    let key = SendKey::new("kummerkasten:consume", Occurrence::id(tap));
    reaction::consume(room, tap, &key).await;
}

/// Lost access: drop the conversation, say so, no house data.
async fn lock(kk: &Kk, room: &Room, mxid: &str) {
    let (m, room_id) = (mxid.to_owned(), room.room_id().to_string());
    let _ = kk
        .engine
        .db
        .run(move |c| {
            c.execute("DELETE FROM sessions WHERE mxid = ?1", [&m])?;
            crate::engine::tidy(c, &room_id)?;
            Ok(())
        })
        .await;
    deliver(kk, room, mxid, vec![Msg::note(&screens::locked())]).await;
    kk.wake.notify_one();
}

/// A message `event_id` from `sender` in a resident's chat (an encrypted one: the pipeline
/// leaves out what came in the clear into an encrypted room).
pub async fn on_message(
    kk: &Kk,
    room: &Room,
    sender: &UserId,
    event_id: &OwnedEventId,
    said: &Said,
) -> Outcome {
    let MessageType::Text(text) = said.msgtype() else {
        return Outcome::Done;
    };
    let Some(resident) = kk.resident_of(room).await else {
        return Outcome::Done;
    };
    if resident.mxid != sender.as_str() {
        return Outcome::Done;
    }
    let _op = kk.ops.read().await;
    let event_id = event_id.to_string();
    match kk.chat_privacy(room, sender).await {
        Privacy::Private => {}
        Privacy::NotPrivate(_) => return Outcome::Done,
        // asked again in a while: not lost
        Privacy::Unknown => return Outcome::RetryIn(private::ASK_AGAIN),
    }
    let who = match kk.who_checked(sender).await {
        Ok(Some(who)) => who,
        Ok(None) => {
            lock(kk, room, &resident.mxid).await;
            return Outcome::Done;
        }
        Err(_) => {
            // Their message is kept as a chat event (cleared with the rest).
            let (room_id, id) = (room.room_id().to_string(), event_id.clone());
            let _ = kk
                .engine
                .db
                .run(move |c| store::record_event(c, &room_id, &id, true))
                .await;
            deliver(kk, room, &resident.mxid, vec![Msg::note(UNSURE)]).await;
            return Outcome::Done;
        }
    };
    {
        let (room_id, id) = (room.room_id().to_string(), event_id.clone());
        let _ = kk
            .engine
            .db
            .run(move |c| store::record_event(c, &room_id, &id, true))
            .await;
    }
    let body = text.body.trim().to_owned();
    let now = Utc::now();
    let msgs = if screens::asks_for_menu(&body) {
        if kk.engine.is_survey() {
            // No menu: where they are in the check-in, again at the bottom.
            let ttl = kk.settings.get().session_ttl();
            kk.engine
                .current_screen(&who, room.room_id().as_str(), now, ttl)
                .await
                .map(|msgs| {
                    if msgs.is_empty() {
                        vec![Msg::note(screens::nothing_open())]
                    } else {
                        msgs
                    }
                })
        } else {
            kk.engine
                .fresh_menu(&who, room.room_id().as_str(), now)
                .await
        }
    } else if screens::asks_for_help(&body) {
        // Before the flow sees it: on a writing step it would become text.
        let ttl = kk.settings.get().session_ttl();
        kk.engine
            .help(&who, room.room_id().as_str(), now, ttl)
            .await
    } else {
        let ttl = kk.settings.get().session_ttl();
        kk.engine
            .handle(
                &who,
                room.room_id().as_str(),
                Input::Text { body, event_id },
                now,
                ttl,
            )
            .await
    };
    match msgs {
        Ok(msgs) => deliver(kk, room, &resident.mxid, msgs).await,
        Err(error) => {
            tracing::error!(%error, "A Kummerkasten message failed");
            deliver(kk, room, &resident.mxid, vec![Msg::note(SORRY)]).await;
        }
    }
    kk.wake.notify_one();
    Outcome::Done
}

/// A tap in a resident's chat: counted only on their live screen (or 📊 on
/// a check-in notice).
///
/// Unlike messages, reactions needn't arrive encrypted: Element Web and
/// FluffyChat send them in the clear even in encrypted rooms (an emoji and
/// the event it points at: public anyway). They carry no text; the chat
/// itself is still checked to be private and encrypted before anything
/// happens.
///
/// The tap is taken away again (so the button can be pressed once more)
/// only *after* the screen has changed. While their reaction is still
/// there, a second tap on the same button is, to the client, taking it
/// back: a redaction the bot ignores. Taking it away first would open a
/// moment in which the old screen still shows but a tap lands on the new
/// one (1️⃣ on the topic list choosing location 1️⃣).
pub async fn on_reaction(
    kk: &Kk,
    room: &Room,
    sender: &UserId,
    tap: &OwnedEventId,
    reaction: &Reaction,
) -> Outcome {
    let Some(resident) = kk.resident_of(room).await else {
        return Outcome::Done;
    };
    if resident.mxid != sender.as_str() {
        return Outcome::Done;
    }
    let _op = kk.ops.read().await;
    let target = reaction.target.to_string();
    let live = kk.engine.screen_event(&resident.mxid).await.ok().flatten();
    let on_screen = live.is_some_and(|(room_id, event_id)| {
        room_id == room.room_id().as_str() && event_id == target
    });
    // 📊 on a check-in notice or reminder.
    let checkin = if on_screen || !screens::same_key(&reaction.key, screens::START_CHECKIN) {
        None
    } else {
        let room_id = room.room_id().to_string();
        kk.engine
            .db
            .run(move |c| {
                let _ = &room_id;
                checkins::message_run(c, &target)
            })
            .await
            .ok()
            .flatten()
    };
    if !on_screen && checkin.is_none() {
        return Outcome::Done;
    }
    match kk.chat_privacy(room, sender).await {
        Privacy::Private => {}
        Privacy::NotPrivate(_) => return Outcome::Done,
        Privacy::Unknown => return Outcome::RetryIn(private::ASK_AGAIN),
    }
    let who = match kk.who_checked(sender).await {
        Ok(Some(who)) => who,
        Ok(None) => {
            lock(kk, room, &resident.mxid).await;
            return Outcome::Done;
        }
        Err(_) => {
            deliver(kk, room, &resident.mxid, vec![Msg::note(UNSURE)]).await;
            consume(room, tap).await;
            return Outcome::Done;
        }
    };
    let ttl = kk.settings.get().session_ttl();
    let key = reaction.key.clone();
    let room_id = room.room_id().as_str();
    let result = match checkin {
        Some(run) => {
            kk.engine
                .start_run(&who, room_id, run, Utc::now(), ttl)
                .await
        }
        None => {
            kk.engine
                .handle(&who, room_id, Input::Tap(key), Utc::now(), ttl)
                .await
        }
    };
    // A reaction that isn't a button of this screen (a 🦄 for the bot) is
    // left alone: it did nothing and is theirs.
    let pressed = match result {
        Ok(msgs) if msgs.is_empty() => false,
        Ok(msgs) => {
            deliver(kk, room, &resident.mxid, msgs).await;
            true
        }
        Err(error) => {
            tracing::error!(%error, "A Kummerkasten tap failed");
            deliver(kk, room, &resident.mxid, vec![Msg::note(SORRY)]).await;
            true
        }
    };
    if pressed {
        consume(room, tap).await;
    }
    kk.wake.notify_one();
    Outcome::Done
}

/// How long the bot waits after someone from another homeserver accepted
/// their chat before it writes there. Sent in the same second as the join,
/// the check-in reached the bot's own server but never matrix.org: 11 of 11
/// residents from there had an empty chat (2026-10-20, `get-remote-pdu`:
/// "event not found"), while a later message in the same chat brought it
/// along. Their server is apparently still busy with the join and drops
/// what arrives meanwhile.
pub const FEDERATED_JOIN_GRACE: std::time::Duration = std::time::Duration::from_secs(20);

/// Whether a membership event is someone from another homeserver joining:
/// that one waits [`FEDERATED_JOIN_GRACE`] before it is handled.
pub fn waits_after_join(bot: &UserId, member: &Member) -> bool {
    member.membership == MembershipState::Join && member.user.server_name() != bot.server_name()
}

/// `!kk checkin remind <n>`: check-in `run_id`'s reminder now, into every
/// accepted chat whose resident hasn't answered (checked per person, as for
/// the planned reminder, which still comes). A new message in a chat also
/// makes a federated server fetch what it missed there (a check-in sent
/// before [`FEDERATED_JOIN_GRACE`] existed). Returns
/// `(sent, not needed, failed)`; counts only, never who.
pub async fn remind_now(kk: &Kk, run_id: i64) -> Result<(usize, usize, usize)> {
    let chats = kk.engine.db.run(|c| store::open_chats(c)).await?;
    let (mut sent, mut not_needed, mut failed) = (0, 0, 0);
    for (mxid, room_id) in chats {
        let (Ok(user), Ok(room_id)) = (
            OwnedUserId::try_from(mxid.as_str()),
            OwnedRoomId::try_from(room_id.as_str()),
        ) else {
            not_needed += 1;
            continue;
        };
        let Some(room) = kk.client.get_room(&room_id) else {
            not_needed += 1;
            continue;
        };
        let who = match kk.who_checked(&user).await {
            Ok(Some(who)) => who,
            Ok(None) => {
                not_needed += 1;
                continue;
            }
            Err(_) => {
                failed += 1;
                continue;
            }
        };
        match tell_txn(
            kk,
            &room,
            &who,
            run_id,
            CheckinText::Reminder,
            &TransactionId::new(),
        )
        .await
        {
            Told::Sent => sent += 1,
            Told::NotNeeded => not_needed += 1,
            Told::Failed => failed += 1,
        }
    }
    if sent > 0 {
        kk.engine
            .db
            .run(move |c| checkins::count_batch(c, run_id, Batch::Reminder, 0, sent))
            .await?;
    }
    tracing::info!(
        run = run_id,
        sent,
        not_needed,
        failed,
        "Check-in reminder sent by an admin"
    );
    Ok((sent, not_needed, failed))
}

/// Someone joined or left a resident's chat. Greeted once, when they first joined their chat
/// and it is private (the register: `dm_joined`); asked again later when the server could not
/// say whether it is.
pub async fn on_member(kk: &Kk, room: &Room, member: &Member) -> Outcome {
    let Some(resident) = kk.resident_of(room).await else {
        return Outcome::Done;
    };
    if member.user.as_str() != resident.mxid {
        return Outcome::Done;
    }
    let _op = kk.ops.read().await;
    let mxid = resident.mxid.clone();
    match member.membership {
        MembershipState::Join if !resident.dm_joined => {
            match kk.chats.joined(room, member).await {
                Ok(Joined::Greet) => {}
                Ok(Joined::Unsure) => return Outcome::RetryIn(private::ASK_AGAIN),
                Ok(Joined::Nothing) => return Outcome::Done,
                Err(error) => {
                    tracing::error!(%error, "Could not note a joined chat");
                    return Outcome::Done;
                }
            }
            let who = match kk.who_checked(&member.user).await {
                Ok(Some(who)) => who,
                Ok(None) => {
                    lock(kk, room, &mxid).await;
                    return Outcome::Done;
                }
                // The server couldn't say: nothing now, their next tap or
                // message (or the next notice) tries again.
                Err(_) => return Outcome::Done,
            };
            if kk.engine.is_survey() {
                // No introduction, no menu: the check-in waiting for them.
                join_survey(kk, room, &who).await;
                tracing::info!("A resident opened their Kummerkasten chat");
                return Outcome::Done;
            }
            deliver(kk, room, &mxid, vec![Msg::receipt(screens::intro())]).await;
            if let Ok(menu) = kk
                .engine
                .fresh_menu(&who, room.room_id().as_str(), Utc::now())
                .await
            {
                deliver(kk, room, &mxid, menu).await;
            }
            // Only now are they told about open check-ins meant for them
            // (an invitation alone isn't being told).
            let open = kk
                .engine
                .db
                .run(|c| checkins::announced_open_runs(c, Utc::now()))
                .await
                .unwrap_or_default();
            for run_id in open {
                if tell(kk, room, &who, run_id, CheckinText::Notice).await {
                    let _ = kk
                        .engine
                        .db
                        .run(move |c| checkins::count_batch(c, run_id, Batch::Notice, 0, 1))
                        .await;
                }
            }
            tracing::info!("A resident opened their Kummerkasten chat");
        }
        MembershipState::Leave | MembershipState::Ban => {
            let room_id = room.room_id().to_string();
            let _ = kk
                .engine
                .db
                .run(move |c| store::drop_dm(c, &mxid, &room_id))
                .await;
            // The bot leaves once what it sent there is redacted (scheduler).
            kk.wake.notify_one();
        }
        _ => {}
    }
    Outcome::Done
}

/// Where to open a chat: the menu, or 📈 / 💡.
fn destination(key: &str) -> Option<Option<MenuItem>> {
    if screens::same_key(key, ENTRY) {
        Some(None)
    } else if screens::same_key(key, RESULTS) {
        Some(Some(MenuItem::Results))
    } else if screens::same_key(key, IDEAS) {
        Some(Some(MenuItem::Ideas))
    } else {
        None
    }
}

#[derive(Debug, PartialEq)]
pub enum Opened {
    /// Their chat was there: a fresh menu is in it.
    Existing,
    /// Invited (again) to their chat.
    Invited,
    /// Not in an authorized room.
    Locked,
    /// Survey-only mode: no check-in waiting for them, so no chat to open.
    Nothing,
    /// The server could not say whether their chat is private: nothing done (no second chat),
    /// ask again later.
    Unsure,
}

/// Open (or bring up) `user`'s Kummerkasten chat.
pub async fn open_chat(kk: &Kk, user: &UserId) -> Result<Opened> {
    open_chat_at(kk, user, None).await
}

/// Open (or bring up) `user`'s chat, at `at` if they have one already.
pub async fn open_chat_at(kk: &Kk, user: &UserId, at: Option<MenuItem>) -> Result<Opened> {
    let Some(who) = kk.who_checked(user).await? else {
        return Ok(Opened::Locked);
    };
    if kk.engine.is_survey() && !kk.engine.has_survey_for(&who, Utc::now()).await? {
        return Ok(Opened::Nothing);
    }
    let mxid = user.to_string();
    match kk.chats.open(user).await? {
        private::Opened::Existing(room) => {
            let _op = kk.ops.write().await;
            let menu = match at {
                Some(item) => {
                    kk.engine
                        .open_at(&who, room.room_id().as_str(), item, Utc::now())
                        .await?
                }
                None => {
                    kk.engine
                        .fresh_menu(&who, room.room_id().as_str(), Utc::now())
                        .await?
                }
            };
            deliver(kk, &room, &mxid, menu).await;
            kk.wake.notify_one();
            Ok(Opened::Existing)
        }
        // (a chat that waits for them: only for a bot that keeps no chats)
        private::Opened::Reinvited(_) | private::Opened::Waiting(_) => Ok(Opened::Invited),
        private::Opened::Created(_) => {
            tracing::info!("Opened a Kummerkasten chat");
            Ok(Opened::Invited)
        }
        private::Opened::Unsure => Ok(Opened::Unsure),
    }
}

/// What a whole message in an authorized room may say: `!kummerkasten` (any case), as written.
const ROOM: Commands = Commands::flat(&[Spec::new("kummerkasten", "", "")]).raw_body();

/// `!kummerkasten` in an authorized room: open their chat, nod with 📬.
pub async fn on_room_message(
    kk: &Kk,
    room: &Room,
    sender: &UserId,
    event_id: &OwnedEventId,
    said: &Said,
) -> Outcome {
    let MessageType::Text(text) = said.msgtype() else {
        return Outcome::Done;
    };
    if !matches!(ROOM.parse(&text.body), Parsed::Run(asked) if asked.rest.is_empty()) {
        return Outcome::Done;
    }
    match open_chat(kk, sender).await {
        Ok(Opened::Locked | Opened::Nothing) => {}
        Ok(Opened::Unsure) => return Outcome::RetryIn(private::ASK_AGAIN),
        Ok(_) => {
            let _ = reaction::react(room, event_id, "📬", &SendKey::fresh()).await;
        }
        Err(error) => tracing::warn!(%error, "Could not open a Kummerkasten chat"),
    }
    Outcome::Done
}

/// 📮 on an entry message (📈 / 💡 too, under a plenum summary).
pub async fn on_entry_reaction(
    kk: &Kk,
    room: &Room,
    sender: &UserId,
    tap: &OwnedEventId,
    reaction: &Reaction,
) -> Outcome {
    let Some(at) = destination(&reaction.key) else {
        return Outcome::Done;
    };
    let (room_id, target) = (room.room_id().to_string(), reaction.target.to_string());
    let is_entry = kk
        .engine
        .db
        .run(move |c| store::is_entry(c, &room_id, &target))
        .await
        .unwrap_or(false);
    if !is_entry {
        return Outcome::Done;
    }
    match open_chat_at(kk, sender, at).await {
        Ok(Opened::Unsure) => return Outcome::RetryIn(private::ASK_AGAIN),
        Ok(_) => {}
        Err(error) => tracing::warn!(%error, "Could not open a Kummerkasten chat"),
    }
    consume(room, tap).await;
    Outcome::Done
}

/// Post an entry message with its 📮 into an authorized room.
pub async fn post_entry(kk: &Kk, room: &Room) -> Result<()> {
    let text = "📮 **Kummerkasten**\n\n\
                Something on your mind? A problem, an idea, a thank-you? 🌱\n\
                Tap 📮 (or write `!kummerkasten`) and I'll open a private chat with you.\n\n\
                🥷 anonymous if you like · 🔐 private · 🧹 tidied up after every plenum";
    let event_id = post_with_keys(kk, room, text, &[ENTRY]).await?;
    let (room_id, id) = (room.room_id().to_string(), event_id.to_string());
    kk.engine
        .db
        .run(move |c| store::mark_entry_posted(c, &room_id, &id))
        .await
}

/// `entry = true` rooms of the config: post the 📮 entry message where
/// none was posted yet and the bot is in the room (it may be invited later).
pub async fn post_missing_entries(kk: &Kk) {
    // Survey-only mode: residents are asked; there is nothing to open.
    if kk.engine.is_survey() {
        return;
    }
    let Some(rooms) = &kk.managed_rooms else {
        return;
    };
    for config in rooms.iter().filter(|r| r.entry) {
        let id = config.id.clone();
        if kk
            .engine
            .db
            .run(move |c| store::entry_posted(c, &id))
            .await
            .unwrap_or(true)
        {
            continue;
        }
        let Some(room) = OwnedRoomId::try_from(config.id.as_str())
            .ok()
            .and_then(|id| kk.client.get_room(&id))
            .filter(|r| r.state() == RoomState::Joined)
        else {
            continue;
        };
        match post_entry(kk, &room).await {
            Ok(()) => tracing::info!(room = %config.label, "Posted the entry message"),
            Err(error) => {
                tracing::warn!(%error, room = %config.label, "Could not post the entry message")
            }
        }
    }
}

/// `text` with buttons that open a private chat: 📮 (and 📈 / 💡).
pub async fn post_with_keys(
    kk: &Kk,
    room: &Room,
    text: &str,
    keys: &[&str],
) -> Result<OwnedEventId> {
    post_with_keys_txn(kk, room, text, keys, &TransactionId::new()).await
}

/// [`post_with_keys`] with the transaction ID `txn` (the outbox's).
pub async fn post_with_keys_txn(
    kk: &Kk,
    room: &Room,
    text: &str,
    keys: &[&str],
    txn: &TransactionId,
) -> Result<OwnedEventId> {
    let event_id = send::post(
        room,
        &markup::notice(text),
        &SendKey::stored(txn.to_owned()),
    )
    .await
    .context("Posting into a house room")?;
    // Buttons in a house room are not tracked: the bot redacts nothing there.
    reaction::seed(
        room,
        &event_id,
        keys,
        &SendKey::stored(txn.to_owned()).part("buttons"),
    )
    .await;
    let (room_id, id) = (room.room_id().to_string(), event_id.to_string());
    kk.engine
        .db
        .run(move |c| store::add_entry(c, &room_id, &id))
        .await?;
    Ok(event_id)
}

/// Who edits what the bot posted in house rooms ([`edit_notice`]).
pub fn edits(client: &Client) -> Live<live::Given, MemoryStore> {
    Live::given("notice edits", client.clone())
}

/// Change a message the bot posted in a house room, in place: through live (in order, and
/// not to the text it shows already), a quiet notice as before.
pub async fn edit_notice(kk: &Kk, room: &Room, event_id: &str, text: &str) -> Result<()> {
    let original = OwnedEventId::try_from(event_id).context("not an event ID")?;
    let at = vec![(
        room.room_id().to_owned(),
        original.clone(),
        View::new(markup::notice(text)),
    )];
    match kk.edits.edit_to(original.as_str(), at).await?.as_slice() {
        [(_, live::Edited::Out)] => Ok(()),
        other => anyhow::bail!("the edit did not go out: {other:?}"),
    }
}

/// The homeserver as [`reconcile`] needs it. `only`: just this user
/// (someone who just joined an authorized room).
pub struct Matrix<'a> {
    pub kk: &'a Kk,
    pub only: Option<OwnedUserId>,
}

impl Homeserver for Matrix<'_> {
    async fn members(&self) -> Result<Vec<String>> {
        if let Some(user) = &self.only {
            return Ok(vec![user.to_string()]);
        }
        let mut users = Vec::new();
        for room_id in self.kk.authorized_rooms().await {
            let Some(room) = self.kk.client.get_room(&room_id) else {
                continue;
            };
            for member in room
                .members(mxbot_common::matrix_sdk::RoomMemberships::JOIN)
                .await?
            {
                if member.user_id() != self.kk.bot {
                    users.push(member.user_id().to_string());
                }
            }
        }
        Ok(users)
    }

    async fn rooms_of(&self, user: &str) -> Vec<String> {
        match OwnedUserId::try_from(user) {
            Ok(user) => self
                .kk
                .who(&user)
                .await
                .map(|w| w.rooms)
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        }
    }

    async fn create_chat(&self, user: &str) -> Result<String, Failure> {
        let user = OwnedUserId::try_from(user).map_err(|e| Failure::Failed(e.to_string()))?;
        match self.kk.chats.create(&user).await {
            Ok(room) => Ok(room.room_id().to_string()),
            Err(error) => {
                // Rate-limited (or a transient server error): wait and retry.
                let limited = error
                    .downcast_ref::<mxbot_common::matrix_sdk::Error>()
                    .map(mxbot_common::send::classify_error)
                    .filter(|(retryable, _)| *retryable);
                Err(match limited {
                    Some((_, hint)) => Failure::RateLimited(hint),
                    None => Failure::Failed(error.to_string()),
                })
            }
        }
    }

    fn pause(&self, how_long: std::time::Duration) -> impl std::future::Future<Output = ()> + Send {
        tokio::time::sleep(how_long)
    }
}

/// Someone joined an authorized room (`room`): if a check-in meant for them is
/// open and they have no chat yet, open one (they get its notice when they
/// accept the invitation).
pub async fn on_authorized_join(kk: &Kk, member: &Member) {
    if member.membership != MembershipState::Join {
        return;
    }
    let targets = kk
        .engine
        .db
        .run(|c| {
            let mut targets = Vec::new();
            for id in checkins::announced_open_runs(c, Utc::now())? {
                targets.push(checkins::run(c, id)?.target);
            }
            Ok(targets)
        })
        .await
        .unwrap_or_default();
    let hs = Matrix {
        kk,
        only: Some(member.user.clone()),
    };
    for target in targets {
        match reconcile::reconcile(&kk.engine.db, &hs, &target).await {
            // One chat is enough: the first target that includes them made it.
            Ok(out) if out.eligible > 0 => break,
            Ok(_) => {}
            Err(error) => tracing::warn!(%error, "Could not reconcile a new member"),
        }
    }
}

/// Send `run`'s notice or reminder into `who`'s chat `room` if they should
/// hear about it now (open, theirs, unanswered; chat still private).
/// Returns whether it went out.
/// What became of one message.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Told {
    Sent,
    /// Not needed (any more): answered, closed, no chat, not private.
    NotNeeded,
    /// Sending failed; it may work later.
    Failed,
}

async fn tell(kk: &Kk, room: &Room, who: &Who, run_id: i64, which: CheckinText) -> bool {
    tell_txn(kk, room, who, run_id, which, &TransactionId::new()).await == Told::Sent
}

/// Tell `who` about `run` (notice or reminder) in their chat `room`, with
/// the transaction ID `txn` (the outbox's, so a retry isn't posted twice).
pub async fn tell_txn(
    kk: &Kk,
    room: &Room,
    who: &Who,
    run_id: i64,
    which: CheckinText,
    txn: &TransactionId,
) -> Told {
    let now = Utc::now();
    let Ok((run, text)) = kk.engine.checkin_text(run_id, which, now).await else {
        return Told::Failed;
    };
    let Ok(user) = OwnedUserId::try_from(who.mxid.as_str()) else {
        return Told::NotNeeded;
    };
    if !kk.engine.should_tell(&run, who, now).await.unwrap_or(false) {
        return Told::NotNeeded;
    }
    match kk.chat_privacy(room, &user).await {
        Privacy::Private => {}
        Privacy::NotPrivate(_) => return Told::NotNeeded,
        // the outbox tries it again later
        Privacy::Unknown => return Told::Failed,
    }
    if kk.engine.is_survey() {
        return tell_survey(kk, room, who, run_id, which, txn).await;
    }
    let notify = kk
        .settings
        .get()
        .checkin_notifies
        .then_some(who.mxid.as_str());
    let event_id = match send::post(
        room,
        &markup::notice_or_alert(&text, notify),
        &SendKey::stored(txn.to_owned()),
    )
    .await
    {
        Ok(id) => id,
        Err(error) => {
            tracing::warn!(%error, "Could not send a check-in message");
            return Told::Failed;
        }
    };
    record(kk, room, &event_id, false).await;
    let e = event_id.to_string();
    let _ = kk
        .engine
        .db
        .run(move |c| checkins::add_message(c, &e, run_id))
        .await;
    place_buttons(
        kk,
        room,
        &event_id,
        &[screens::START_CHECKIN.to_owned()],
        &SendKey::stored(txn.to_owned()).part("buttons"),
        false,
    )
    .await;
    Told::Sent
}

/// Survey-only mode: the notice is the check-in itself (its intro, a new
/// message, so it notifies); the reminder a note with their screen below.
/// Nothing while they answer another one: this one comes up after it.
async fn tell_survey(
    kk: &Kk,
    room: &Room,
    who: &Who,
    run_id: i64,
    which: CheckinText,
    txn: &TransactionId,
) -> Told {
    // The outbox doesn't hold `ops`; this changes the conversation.
    let _op = kk.ops.write().await;
    let ttl = kk.settings.get().session_ttl();
    let msgs = match kk
        .engine
        .survey_message(who, room.room_id().as_str(), run_id, which, Utc::now(), ttl)
        .await
    {
        Ok(Some(msgs)) => msgs,
        Ok(None) => return Told::NotNeeded,
        Err(error) => {
            tracing::warn!(%error, "Could not prepare a check-in message");
            return Told::Failed;
        }
    };
    // the first one is the news (the check-in, the reminder's note): it rings her phone
    let mut msgs = msgs.into_iter();
    let first = msgs
        .next()
        .map(|msg| match kk.settings.get().checkin_notifies {
            true => msg.notifying(&who.mxid),
            false => msg,
        });
    let msgs: Vec<Msg> = first.into_iter().chain(msgs).collect();
    let sent = deliver_txn(kk, room, &who.mxid, msgs, Some(txn)).await;
    kk.wake.notify_one();
    if sent {
        Told::Sent
    } else {
        Told::Failed
    }
}

/// Survey-only mode: someone accepted their chat. The check-in waiting for
/// them, if any (counted as its notice); else nothing at all. The caller
/// holds `ops`.
async fn join_survey(kk: &Kk, room: &Room, who: &Who) {
    let now = Utc::now();
    let msgs = match kk
        .engine
        .fresh_menu(who, room.room_id().as_str(), now)
        .await
    {
        Ok(msgs) => msgs,
        Err(error) => {
            tracing::error!(%error, "Could not open a check-in for a new chat");
            return;
        }
    };
    let run = kk
        .engine
        .db
        .run({
            let mxid = who.mxid.clone();
            move |c| crate::engine::session_run(c, &mxid)
        })
        .await
        .ok()
        .flatten();
    let shown = !msgs.is_empty();
    deliver(kk, room, &who.mxid, msgs).await;
    if let (true, Some(run_id)) = (shown, run) {
        let _ = kk
            .engine
            .db
            .run(move |c| checkins::count_batch(c, run_id, Batch::Notice, 0, 1))
            .await;
    }
    kk.wake.notify_one();
}

/// Survey-only mode, at startup: what the full Kummerkasten left in the
/// chats (menus, drafts, notes) is tidied away, and buttons under a
/// deletion-code receipt are taken off (the receipt stays: it holds their
/// code). Old 📊 notices keep working: they open their check-in.
pub async fn survey_cleanup(kk: &Kk) {
    let ttl = kk.settings.get().session_ttl();
    let receipts = match kk.engine.survey_cleanup(Utc::now(), ttl).await {
        Ok(receipts) => receipts,
        Err(error) => {
            tracing::error!(%error, "Survey-only cleanup failed");
            return;
        }
    };
    for (room_id, receipt) in receipts {
        let (Some(room), Ok(receipt)) = (
            OwnedRoomId::try_from(room_id.as_str())
                .ok()
                .and_then(|id| kk.client.get_room(&id)),
            OwnedEventId::try_from(receipt.as_str()),
        ) else {
            continue;
        };
        // Also buttons the ledger never knew (from before it tracked them).
        if let Ok(collected) = reaction::collect(&room, &receipt).await {
            for (_, reaction) in collected.own().0 {
                let _ = send::redact(&room, &reaction, None, &SendKey::fresh()).await;
            }
        }
    }
    kk.wake.notify_one();
}

#[cfg(test)]
mod tests {
    use super::*;
    use mxbot_common::matrix_sdk::ruma::api::client::discovery::get_capabilities::v3::{
        RoomVersionStability, RoomVersionsCapability,
    };
    use mxbot_common::matrix_sdk::ruma::RoomVersionId;
    use mxbot_common::private::choose_room_version;

    fn member(user: &str, membership: &str) -> Member {
        Member {
            user: UserId::parse(user).unwrap(),
            membership: MembershipState::from(membership),
            before: None,
            display_name: None,
        }
    }

    #[test]
    fn only_a_join_from_another_server_waits() {
        let bot = UserId::parse("@kummerkasten-bot:example.org").unwrap();
        assert!(waits_after_join(
            &bot,
            &member("@admin:other.example", "join")
        ));
        assert!(!waits_after_join(
            &bot,
            &member("@admin:example.org", "join")
        ));
        assert!(!waits_after_join(
            &bot,
            &member("@admin:other.example", "leave")
        ));
        assert!(!waits_after_join(
            &bot,
            &member("@admin:other.example", "invite")
        ));
    }

    fn server(stable: &[&str], unstable: &[&str]) -> RoomVersionsCapability {
        let mut available = std::collections::BTreeMap::new();
        for v in stable {
            available.insert(
                RoomVersionId::try_from(*v).unwrap(),
                RoomVersionStability::Stable,
            );
        }
        for v in unstable {
            available.insert(
                RoomVersionId::try_from(*v).unwrap(),
                RoomVersionStability::Unstable,
            );
        }
        RoomVersionsCapability::new(RoomVersionId::V10, available)
    }

    #[test]
    fn room_versions_follow_our_policy_not_numbers() {
        // new chats (the register's `create`): the fleet's list
        let pick = |cap| choose_room_version(&cap, &mxbot_common::private::PREFERRED_ROOM_VERSIONS);
        assert_eq!(
            pick(server(&["10", "11", "12"], &[])),
            Some(RoomVersionId::V12)
        );
        // A version we don't support yet is never chosen, however "new".
        assert_eq!(
            pick(server(&["11", "12", "13"], &[])),
            Some(RoomVersionId::V12)
        );
        // Unstable doesn't count.
        assert_eq!(
            pick(server(&["10", "11"], &["12"])),
            Some(RoomVersionId::V11)
        );
        // Nothing in common: the server's default (None).
        assert_eq!(pick(server(&["9"], &[])), None);
    }
}

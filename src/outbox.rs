//! 📤 Messages that must go out even across a crash or a homeserver
//! hiccup: check-in notices, reminders and announcements, plenum summaries
//! and the update when an announced plenum moves or is cancelled.
//!
//! A batch is queued in the same transaction that marks it as due (the
//! run's `notified_at`, the plenum's `announced_at` …), as a row of
//! `outbox_batches`: who gets it is decided when it goes out. Then it
//! becomes one row per chat (notices, reminders) or room (the rest) of the
//! shared outbox (`mxbot_common::outbox`), decided against who is there
//! *then*, in the batch's group and in one transaction with the batch row's
//! removal ([`expand`]). The shared outbox sends each when its turn in its
//! room comes, with the transaction ID it chose for it (so a send that
//! succeeded just before a crash is not posted twice when it is retried),
//! through the scheduler's sender, which checks right before and renders the
//! text then. A failed send is tried again with a growing wait (up to six
//! hours between tries) and never given up: after [`STUCK_AFTER`] tries it
//! counts as stuck and admins see it in `!kk round`. What isn't needed any
//! more (a check-in closed meanwhile, no chat) is dropped on purpose, by the
//! sender, not by the retry count. A row is deleted as soon as it is done
//! (`forget_done`), and once nothing of a batch is left to send, all its rows
//! are: who was told is kept only while a batch is going out (the counts on
//! the run stay).
//!
//! Redactions go the same way ([`redaction`]): what the database marked for
//! redaction becomes a row each (`store::hand_over`), which the shared outbox
//! sends on its own, apart from the messages: tried again after any failure,
//! waiting longer each time, never given up while the event may be there,
//! done when the server says it is gone. Its row is deleted once it is done.

use std::time::Duration;

use anyhow::{bail, Result};
use chrono::{DateTime, Utc};
use mxbot_common::{
    matrix_sdk::ruma::{EventId, OwnedTransactionId, RoomId},
    outbox::{
        sqlite::{self as store, SqliteStore},
        Outbox, Outgoing, Policy, Row,
    },
};
use rusqlite::{params, Connection};
use serde_json::json;

use crate::{db::Db, time};

/// After this many failed tries a message counts as stuck: still tried
/// (every six hours), and shown to admins.
pub const STUCK_AFTER: i64 = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// A check-in's start notice, into each resident's chat (`ref`: run).
    Notice,
    /// A check-in's one reminder (`ref`: run).
    Reminder,
    /// A check-in announced in the central room(s) (`ref`: run).
    Announcement,
    /// The day-before summary (`ref`: plenum).
    Summary,
    /// The short update: an announced plenum moved (`ref`: plenum).
    Moved,
    /// … or was cancelled.
    Cancelled,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Notice => "notice",
            Kind::Reminder => "reminder",
            Kind::Announcement => "announcement",
            Kind::Summary => "summary",
            Kind::Moved => "moved",
            Kind::Cancelled => "cancelled",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "notice" => Kind::Notice,
            "reminder" => Kind::Reminder,
            "announcement" => Kind::Announcement,
            "summary" => Kind::Summary,
            "moved" => Kind::Moved,
            "cancelled" => Kind::Cancelled,
            other => bail!("unknown outbox kind {other:?}"),
        })
    }

    /// Into residents' chats (targets are Matrix IDs), else house rooms.
    pub fn to_chats(self) -> bool {
        matches!(self, Kind::Notice | Kind::Reminder)
    }
}

/// One message to send.
#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub kind: Kind,
    pub ref_id: i64,
    /// A resident's Matrix ID or a room ID.
    pub target: String,
    /// The Matrix transaction ID it is sent with, every time (the outbox's).
    pub txn: OwnedTransactionId,
}

/// The dedup keys of redactions start with this.
pub const REDACTIONS: &str = "kk:redact:";

/// The reason a redaction gives.
pub const CLEARED: &str = "🧹 Kummerkasten: cleared";

/// The redaction of `event_id` in `room_id`, as a row of the shared outbox (`None`: not IDs).
pub fn redaction(room_id: &str, event_id: &str) -> Option<Outgoing> {
    let room = RoomId::parse(room_id).ok()?;
    let event = EventId::parse(event_id).ok()?;
    Some(Outgoing::redaction(
        format!("{REDACTIONS}{room_id}:{event_id}"),
        &room,
        &event,
        Some(CLEARED),
    ))
}

/// The group of a batch's rows in the shared outbox.
pub fn group(kind: Kind, ref_id: i64) -> String {
    format!("{}:{ref_id}", kind.as_str())
}

/// The message a row of the shared outbox is.
pub fn item_of(row: &Row) -> Result<Item> {
    let meta = &row.meta;
    let (Some(kind), Some(ref_id), Some(target)) = (
        meta["kind"].as_str(),
        meta["ref"].as_i64(),
        meta["target"].as_str(),
    ) else {
        bail!("an outbox row without its message");
    };
    Ok(Item {
        kind: Kind::parse(kind)?,
        ref_id,
        target: target.to_owned(),
        txn: row.txn.clone(),
    })
}

/// Queue a batch (who gets it is decided when it goes out). Queuing the
/// same batch again while it is waiting changes nothing.
pub fn queue(conn: &Connection, kind: Kind, ref_id: i64, now: DateTime<Utc>) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO outbox_batches (kind, ref_id, created_at) VALUES (?1, ?2, ?3)",
        params![kind.as_str(), ref_id, time::to_text(now)],
    )?;
    Ok(())
}

/// Batches whose recipients are still to be decided: `(row, kind, ref)`.
pub fn batches(conn: &Connection) -> Result<Vec<(i64, Kind, i64)>> {
    let mut stmt = conn.prepare("SELECT rowid, kind, ref_id FROM outbox_batches ORDER BY rowid")?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (id, kind, ref_id) = row?;
        out.push((id, Kind::parse(&kind)?, ref_id));
    }
    Ok(out)
}

/// The batch `row` goes to `targets` (a resident's Matrix ID or a room, and the room it goes
/// into): one row of the shared outbox each instead of the batch row, in one transaction. No
/// targets: the batch is done.
pub fn expand(conn: &Connection, row: i64, targets: &[(String, String)]) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    let (kind, ref_id): (String, i64) = tx.query_row(
        "SELECT kind, ref_id FROM outbox_batches WHERE rowid = ?1",
        [row],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let kind = Kind::parse(&kind)?;
    for (target, room) in targets.iter().filter(|(t, _)| !t.is_empty()) {
        let Ok(room) = RoomId::parse(room.as_str()) else {
            continue;
        };
        store::enqueue(
            &tx,
            &Outgoing::later(format!("kk:{}:{ref_id}:{target}", kind.as_str()), &room)
                .group(group(kind, ref_id))
                .meta(json!({ "kind": kind.as_str(), "ref": ref_id, "target": target })),
        )?;
    }
    tx.execute("DELETE FROM outbox_batches WHERE rowid = ?1", [row])?;
    tx.commit()?;
    Ok(())
}

/// Messages still waiting (batches not yet expanded too), and how many of them are stuck
/// (for `!kk round`). Redactions are not messages (`store::stuck_redactions`).
pub fn waiting(conn: &Connection) -> Result<(i64, i64)> {
    Ok(conn.query_row(
        "SELECT (SELECT count(*) FROM outbox_batches)
                + (SELECT count(*) FROM mxbot_outbox WHERE state IN ('pending', 'sending')
                   AND dedup_key NOT LIKE 'kk:redact:%'),
                (SELECT coalesce(sum(attempts >= ?1), 0) FROM mxbot_outbox
                 WHERE state IN ('pending', 'sending') AND dedup_key NOT LIKE 'kk:redact:%')",
        [STUCK_AFTER],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?)
}

/// The shared outbox on the bot's database (queue `outbox` in the status file): never given
/// up, the pause after a failed try from a minute doubling up to six hours, nothing kept of a
/// row once it is done.
pub fn outbox(db: &Db) -> Outbox<SqliteStore> {
    Outbox::new("outbox", SqliteStore(db.clone())).with_policy(policy())
}

pub fn policy() -> Policy {
    Policy {
        backoff: Duration::from_secs(60),
        backoff_max: Duration::from_secs(6 * 3600),
        max_attempts: None,
        forget_done: true,
        ..Policy::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plenums::tests::{at, with_house_calendar};

    fn rows(conn: &Connection) -> Vec<(String, String)> {
        let mut stmt = conn
            .prepare("SELECT dedup_key, state FROM mxbot_outbox ORDER BY id")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    #[test]
    fn a_batch_goes_to_each_target_in_its_group() {
        let now = at(2026, 11, 2, 12);
        let conn = with_house_calendar(now);
        queue(&conn, Kind::Notice, 7, now).unwrap();
        queue(&conn, Kind::Notice, 7, now).unwrap();
        let batches = batches(&conn).unwrap();
        assert_eq!(batches.len(), 1, "queued twice: one batch");
        assert_eq!(waiting(&conn).unwrap(), (1, 0), "a batch counts as waiting");
        expand(
            &conn,
            batches[0].0,
            &[
                ("@a:x".into(), "!a:x".into()),
                ("@b:x".into(), "!b:x".into()),
            ],
        )
        .unwrap();
        assert!(super::batches(&conn).unwrap().is_empty());
        assert_eq!(
            rows(&conn),
            [
                ("kk:notice:7:@a:x".into(), "pending".into()),
                ("kk:notice:7:@b:x".into(), "pending".into())
            ]
        );
        let row = store::by_key(&conn, "kk:notice:7:@a:x").unwrap().unwrap();
        assert_eq!(row.group.as_deref(), Some("notice:7"));
        assert_eq!(
            item_of(&row).unwrap(),
            Item {
                kind: Kind::Notice,
                ref_id: 7,
                target: "@a:x".into(),
                txn: row.txn.clone()
            }
        );
        let other = store::by_key(&conn, "kk:notice:7:@b:x").unwrap().unwrap();
        assert_ne!(row.txn, other.txn);
        assert_eq!(waiting(&conn).unwrap(), (2, 0));
    }

    #[test]
    fn a_batch_without_targets_is_simply_done() {
        let now = at(2026, 11, 2, 12);
        let conn = with_house_calendar(now);
        queue(&conn, Kind::Announcement, 1, now).unwrap();
        let first = batches(&conn).unwrap()[0].0;
        expand(&conn, first, &[]).unwrap();
        assert!(rows(&conn).is_empty());
        assert_eq!(waiting(&conn).unwrap(), (0, 0));
    }

    #[test]
    fn a_failed_message_waits_longer_each_time_and_is_never_given_up() {
        let policy = policy();
        assert_eq!(policy.max_attempts, None);
        // 1, 2, 4 … minutes, at most six hours (the outbox doubles the policy's pause)
        let minutes = |n: u32| {
            policy
                .backoff
                .saturating_mul(1u32 << n.saturating_sub(1).min(20))
                .min(policy.backoff_max)
                .as_secs()
                / 60
        };
        assert_eq!(
            (1..=10).map(minutes).collect::<Vec<_>>(),
            [1, 2, 4, 8, 16, 32, 64, 128, 256, 360]
        );
    }
}

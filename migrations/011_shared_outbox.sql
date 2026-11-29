-- The outbox moves onto the shared one (mxbot_outbox, migration 10). A batch whose
-- recipients are still to be decided is a row here until then; then it becomes one row there
-- per chat or room, in the batch's group (`kind:ref`), with its kind, ref and target as the
-- row's data.
CREATE TABLE outbox_batches (
    kind        TEXT NOT NULL CHECK (kind IN
                    ('notice', 'reminder', 'announcement', 'summary', 'moved', 'cancelled')),
    ref_id      INTEGER NOT NULL,
    created_at  TEXT NOT NULL,
    UNIQUE (kind, ref_id)
);

-- The old outbox's batches, and its messages of batches going out (sent ones too: the batch
-- is forgotten once none is left), with their transaction IDs (`kk-out-<id>-<created>`, as
-- it made them), tries and waits. A message into a resident's chat goes into the chat the
-- resident has now; one without a chat would not be sent and is not taken. The old table
-- stays as it is and is not read any more.
INSERT INTO outbox_batches (kind, ref_id, created_at)
    SELECT kind, ref_id, created_at FROM outbox WHERE target = '' ORDER BY id;
INSERT INTO mxbot_outbox (dedup_key, room_id, event_type, content, txn_id, state, attempts,
        created_at, next_try_at, done_at, meta, grp)
    SELECT 'kk:' || o.kind || ':' || o.ref_id || ':' || o.target,
        CASE WHEN o.kind IN ('notice', 'reminder') THEN r.dm_room_id ELSE o.target END,
        'm.room.message', NULL,
        'kk-out-' || o.id || '-' || replace(replace(o.created_at, ':', ''), '-', ''),
        CASE o.sent WHEN 1 THEN 'sent' ELSE 'pending' END,
        o.attempts,
        coalesce(CAST(strftime('%s', o.created_at) AS INTEGER), 0),
        coalesce(CAST(strftime('%s', o.retry_at) AS INTEGER), 0),
        CASE o.sent WHEN 1 THEN coalesce(CAST(strftime('%s', o.created_at) AS INTEGER), 0) END,
        json_object('kind', o.kind, 'ref', o.ref_id, 'target', o.target),
        o.kind || ':' || o.ref_id
    FROM outbox o LEFT JOIN residents r ON r.mxid = o.target
    WHERE o.target != ''
      AND (o.kind NOT IN ('notice', 'reminder') OR r.dm_room_id IS NOT NULL)
    ORDER BY o.id;

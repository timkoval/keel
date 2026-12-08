-- Several drafts per card. The old reply columns stay. A sent row is queued,
-- not delivered: the file write was observed, the post was not.
CREATE TABLE messages (
  id            TEXT PRIMARY KEY,
  item_id       TEXT NOT NULL REFERENCES items(id),
  job_id        TEXT REFERENCES jobs(id),
  target_json   TEXT NOT NULL,
  text          TEXT NOT NULL,
  state         TEXT NOT NULL,
  author        TEXT NOT NULL,
  created_at    TEXT NOT NULL,
  queued_at     TEXT,
  delivered_at  TEXT,
  file_name     TEXT,
  error         TEXT,
  mention_id    TEXT,
  mention_name  TEXT
);

CREATE INDEX idx_messages_item ON messages(item_id, created_at);
CREATE INDEX idx_messages_state ON messages(state);

INSERT INTO messages (
    id, item_id, job_id, target_json, text, state, author,
    created_at, queued_at, delivered_at, file_name, error,
    mention_id, mention_name
)
SELECT
    'm_mig_' || substr(id, 3),
    id,
    NULL,
    reply_target,
    COALESCE(reply_sent, reply_draft),
    CASE WHEN reply_sent IS NOT NULL THEN 'queued' ELSE 'draft' END,
    'daemon',
    updated_at,
    CASE WHEN reply_sent IS NOT NULL THEN updated_at ELSE NULL END,
    NULL,
    CASE WHEN reply_sent IS NOT NULL THEN 'keel-' || id || '.json' ELSE NULL END,
    NULL,
    NULL,
    NULL
FROM items
WHERE reply_target IS NOT NULL
  AND COALESCE(reply_sent, reply_draft) IS NOT NULL
  AND COALESCE(reply_sent, reply_draft) != '';

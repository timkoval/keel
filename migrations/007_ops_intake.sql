ALTER TABLE items ADD COLUMN kind TEXT NOT NULL DEFAULT 'code';
ALTER TABLE items ADD COLUMN prepare_json TEXT;
ALTER TABLE items ADD COLUMN apply_json TEXT;
ALTER TABLE items ADD COLUMN drop_reason TEXT;
ALTER TABLE items ADD COLUMN link TEXT;

CREATE TABLE intake_cursors (
  source  TEXT PRIMARY KEY,
  cursor  TEXT NOT NULL DEFAULT '',
  ran_at  TEXT
);

CREATE TABLE calendar_entries (
  id         TEXT PRIMARY KEY,
  kind       TEXT NOT NULL,
  title      TEXT NOT NULL,
  body       TEXT NOT NULL DEFAULT '',
  date       TEXT NOT NULL,
  start_min  INTEGER,
  end_min    INTEGER,
  done       INTEGER NOT NULL DEFAULT 0,
  meta       TEXT NOT NULL DEFAULT '{}',
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

CREATE INDEX calendar_entries_date ON calendar_entries(date);

CREATE TABLE calendar_links (
  entry_id   TEXT NOT NULL REFERENCES calendar_entries(id) ON DELETE CASCADE,
  item_id    TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
  created_at TEXT NOT NULL,
  PRIMARY KEY (entry_id, item_id)
);

CREATE INDEX calendar_links_item ON calendar_links(item_id);

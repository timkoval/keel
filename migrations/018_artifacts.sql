CREATE TABLE artifacts (
  id          TEXT PRIMARY KEY,
  slug        TEXT NOT NULL UNIQUE,
  title       TEXT NOT NULL,
  sandbox     TEXT NOT NULL DEFAULT 'strict',
  current_rev INTEGER NOT NULL DEFAULT 1,
  created_at  TEXT NOT NULL,
  updated_at  TEXT NOT NULL
);

CREATE TABLE artifact_revs (
  artifact_id  TEXT NOT NULL REFERENCES artifacts(id) ON DELETE CASCADE,
  rev          INTEGER NOT NULL,
  entry_path   TEXT NOT NULL DEFAULT '',
  manifest_json TEXT NOT NULL,
  size_bytes   INTEGER NOT NULL,
  sha256       TEXT NOT NULL,
  note         TEXT NOT NULL DEFAULT '',
  created_at   TEXT NOT NULL,
  PRIMARY KEY (artifact_id, rev)
);

CREATE TABLE artifact_links (
  artifact_id TEXT NOT NULL REFERENCES artifacts(id) ON DELETE CASCADE,
  item_id     TEXT NOT NULL REFERENCES items(id) ON DELETE CASCADE,
  created_at  TEXT NOT NULL,
  PRIMARY KEY (artifact_id, item_id)
);

CREATE INDEX artifact_links_item ON artifact_links(item_id);

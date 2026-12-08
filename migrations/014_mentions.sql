-- Every person a send should notify. Older rows keep the single pair.
ALTER TABLE messages ADD COLUMN mentions_json TEXT;

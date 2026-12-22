-- One click: the daemon approved this ops plan because its env is listed in
-- `[ops] one_click_envs`. The person approves the dry run once, and the drafts
-- that existed at that approval are sent after a verified apply.
ALTER TABLE items ADD COLUMN one_click INTEGER NOT NULL DEFAULT 0;
ALTER TABLE messages ADD COLUMN approved_at TEXT;

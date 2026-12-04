ALTER TABLE items ADD COLUMN filed INTEGER NOT NULL DEFAULT 0;
UPDATE items SET filed = 1
 WHERE source != 'board' OR state != 'inbox' OR repo IS NOT NULL;

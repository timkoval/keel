-- What GitHub says about the feature pull request after the local merge.
-- NULL until a url is stored. `open`, `merged`, or `closed`.
ALTER TABLE items ADD COLUMN pr_state TEXT;
ALTER TABLE items ADD COLUMN pr_merged_at TEXT;
ALTER TABLE items ADD COLUMN pr_merge_sha TEXT;
UPDATE items SET pr_state = 'open' WHERE pr_url IS NOT NULL;

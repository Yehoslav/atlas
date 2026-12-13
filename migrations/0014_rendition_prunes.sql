-- Prune superseded generations and unconfigured rendition formats (issue #55).
--
-- Additive: three new tables. A pruned rendition row leaves a tombstone in
-- `pruned_renditions`, so its URL answers `410` instead of `404`. The
-- tombstone keeps the file name, so an unlink that a crash interrupted is
-- finished at the next startup. Tombstones go with the asset when it is
-- purged, like every other rendition row.
--
-- The job tables follow the re-render ones. Items snapshot the selection and
-- hold each asset's result, so progress is counted from the outcomes.

CREATE TABLE IF NOT EXISTS pruned_renditions (
    asset_id TEXT NOT NULL REFERENCES assets(id) ON DELETE CASCADE,
    generation INTEGER NOT NULL,
    max_width INTEGER NOT NULL,
    -- The actual width of the pruned row. A profile URL with no row of its
    -- own falls back by actual width, so this is what decides whether a
    -- request would have resolved to the pruned row.
    width INTEGER NOT NULL,
    format TEXT NOT NULL,
    file_name TEXT NOT NULL,
    pruned_at INTEGER NOT NULL,
    PRIMARY KEY (asset_id, generation, max_width, format)
);

CREATE TABLE IF NOT EXISTS prune_jobs (
    id TEXT PRIMARY KEY NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    state TEXT NOT NULL,
    error TEXT,
    generations TEXT NOT NULL,
    prune_unconfigured_formats INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS prune_job_items (
    job_id TEXT NOT NULL REFERENCES prune_jobs(id) ON DELETE CASCADE,
    position INTEGER NOT NULL,
    id TEXT NOT NULL,
    outcome TEXT NOT NULL,
    result TEXT,
    PRIMARY KEY (job_id, position)
);

CREATE INDEX IF NOT EXISTS prune_jobs_state ON prune_jobs (state);

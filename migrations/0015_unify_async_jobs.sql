-- Unify the async job lifecycle across upload, re-render, and prune jobs.
--
-- Additive where possible. Existing upload rows are mapped onto the shared
-- queued/completed vocabulary, and re-render/prune job-level errors gain a
-- code beside their existing message so all job endpoints can return the same
-- structured error shape.

UPDATE upload_jobs SET state = 'queued' WHERE state = 'converting';
UPDATE upload_jobs SET state = 'completed' WHERE state = 'ready';

ALTER TABLE re_render_jobs ADD COLUMN error_code TEXT;
ALTER TABLE prune_jobs ADD COLUMN error_code TEXT;

UPDATE re_render_jobs SET error_code = 'internal_error' WHERE error IS NOT NULL;
UPDATE prune_jobs SET error_code = 'internal_error' WHERE error IS NOT NULL;

CREATE INDEX IF NOT EXISTS re_render_jobs_created_at ON re_render_jobs (created_at);
CREATE INDEX IF NOT EXISTS upload_jobs_created_at ON upload_jobs (created_at);
CREATE INDEX IF NOT EXISTS prune_jobs_created_at ON prune_jobs (created_at);

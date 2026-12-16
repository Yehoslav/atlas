-- Jobs now remember which asset collection they operate on. Upload, re-render,
-- and prune jobs created before this migration are all still images.

ALTER TABLE upload_jobs ADD COLUMN kind TEXT NOT NULL DEFAULT 'image';
ALTER TABLE re_render_jobs ADD COLUMN kind TEXT NOT NULL DEFAULT 'image';
ALTER TABLE prune_jobs ADD COLUMN kind TEXT NOT NULL DEFAULT 'image';

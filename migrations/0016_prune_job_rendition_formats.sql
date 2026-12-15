-- Snapshot the configured rendition formats for a prune job. The target of
-- `prune_unconfigured_formats` otherwise depends on the live configuration,
-- so a settings change during a long job would change which formats later
-- items consider configured. Existing rows keep NULL and use the live set
-- once when the job resumes.

ALTER TABLE prune_jobs ADD COLUMN rendition_formats TEXT;

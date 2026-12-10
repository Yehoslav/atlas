-- How many frames an animated rendition holds, and how long they play.
--
-- An animation's renditions are one file per (width, format), like any other
-- rendition: the container carries the frames. The frame count and the sum
-- of the frame delays are facts of those bytes that a consumer wants without
-- decoding them, and that a re-encode must carry into the generation it
-- supersedes, so both tables gain them.
--
-- Both NULL for a still rendition, which is every row written before this
-- migration, every image rendition and every animation's poster.
--
-- Additive only: nullable columns, nothing backfilled, nothing rebuilt.

ALTER TABLE renditions ADD COLUMN frame_count INTEGER;
ALTER TABLE renditions ADD COLUMN duration_ms INTEGER;

ALTER TABLE superseded_renditions ADD COLUMN frame_count INTEGER;
ALTER TABLE superseded_renditions ADD COLUMN duration_ms INTEGER;

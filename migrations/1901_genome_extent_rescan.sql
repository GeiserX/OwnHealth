-- 1901, genome: scan the raw files of every genome dataset again (#546, docs/design/genomics.md section 5).
--
-- The scan now also stores a record whose INFO/END lies before the end of its REF bases, which a tabix
-- index places too short. A dataset scanned before this change has no such row. Clearing the scan time
-- makes the startup backfill scan it once more. Until then its lookups check the extents it already has,
-- which stay, and also look back 1 Mb, so nothing it withheld before is answered in between.
update genome_dataset set extents_scanned_at = null where extents_scanned_at is not null;

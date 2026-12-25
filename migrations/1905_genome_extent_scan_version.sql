-- 1905, genome: record which version of the scan read a dataset's raw files (#565, docs/design/genomics.md
-- section 5).
--
-- An app of the version before can still run while this database is migrated. A scan it finishes after migration
-- 1901 cleared the scan time sets that time again, without the records the newer scan stores. It does not know this
-- column, so the version stays null, and null counts as not scanned: the startup backfill scans the dataset again.
-- That also scans once more every dataset scanned before this column. Until then its lookups use the extents it
-- has and also look back 1 Mb, as for any dataset not scanned yet.
alter table genome_dataset add column extents_scan_version integer;

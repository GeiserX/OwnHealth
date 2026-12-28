-- 1920 wearables: the Low and High marks of a CGM export, with their time.
--
-- LibreView and Dexcom Clarity write a reading outside the sensor's range as a word, with no number.
-- It is no wearable_sample (that table holds numbers) and no figure ever counts it: the 14-day summary
-- says how many of its window were left out. Each export keeps its own marks, so withdrawing one never
-- takes a mark another one holds; the summary counts a sensor's mark at one time once.
--
-- A mark names its sensor as wearable_source does (provider, device, external_id; '' when the export gives
-- none), and has no source_id. Of two sensors of equal rank the summary prefers the lower id, so a row
-- made for a mark would give its sensor a place before it ever brought a number, and change the figures.
--
-- Exports read before this file have no marks here. An export whose marks are stored says so in
-- flags.cgm_csv.markers; without that key the summary answers that it does not know.
--
-- Locks: only the new table, plus a short SHARE ROW EXCLUSIVE lock on document and profile for the
-- foreign keys (no row of theirs is read). wearable_sample, partitioned or not, is not touched.
create table cgm_marker (
  document_id uuid not null references document on delete cascade,
  profile_id uuid not null references profile,
  provider text not null,
  device text not null,
  external_id text not null,
  t timestamptz not null,
  side text not null check (side in ('below', 'above')),
  primary key (document_id, provider, device, external_id, t));
create index cgm_marker_window on cgm_marker (profile_id, t);

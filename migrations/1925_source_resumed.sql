-- When a person last switched a source back on. A push feed that is silent too long opens a notice, and the
-- time a feed was paused must not count: its interval starts again here. Null: never switched off and on.
-- A nullable column without a default: no table is rewritten. The ACCESS EXCLUSIVE lock is on source only
-- (one row per configured source) and lasts for the catalogue change; wearable_sample is not touched.
alter table source add column resumed_at timestamptz;

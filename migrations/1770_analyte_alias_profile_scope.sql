-- A household alias can be saved for one profile only. A reviewer who may review one profile maps a
-- local abbreviation for that profile; only a reviewer of every profile in the household may share
-- a mapping with all of them. Existing aliases stay shared (profile_id null), as they were saved.
alter table analyte_alias add column profile_id uuid references profile on delete cascade;

drop index analyte_alias_key;
create unique index analyte_alias_key on analyte_alias (coalesce(household_id::text, ''),
  coalesce(profile_id::text, ''), alias_norm, coalesce(lang, ''), coalesce(unit, ''), coalesce(specimen, ''));

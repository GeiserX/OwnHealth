-- A report can print a result that is on file with a sensitive label while the import is not sure that both are the
-- same. The row then waits for a person and the report gets no link (1910), so its file and the card of the row stayed
-- open (issue 617). The file rule, the review card and the export ask this one function.
--
-- A row may be a sensitive result when it waits, or was not accepted, and one of the results it is said to repeat or
-- to replace is sensitive in any version. A rejection does not take the value off the page. Accepting it does settle
-- it: the row is then a result of its own, or a source of the one on file.
--   * a result it would replace (an amended report, or a source update of a result);
--   * the result a failed `duplicate` or `edition` check names, at the end of its detail. A `conflict` is another
--     value of the day, so it tells nothing of this one.
--   * A check from before issue 551 names no result: any result of the same analyte within two days may be it. When
--     none is left there, the result it was about is gone or moved. The row of a copy that says the original report
--     has no result for it is about none.
-- A named result that is not on file any more counts as sensitive, as nothing says that it was not.
-- Rows an agent proposes do not count: its agent would learn from a closed file that such a result is on file.

-- The results near a row whose check names none, replaced and withdrawn ones too: 0001's index holds live ones only.
create index observation_analyte_day on observation (profile_id, alias_group, effective_at);

-- Whether a check of the row matches or replaces a sensitive result. Only oh_review_item_may_be_sensitive calls it, for
-- the few rows that have such a check. A plan for the recursion looks expensive and is not, so it is never compiled.
create function oh_held_match_is_sensitive(item review_item) returns boolean language sql stable set jit = off as $$
  with recursive told as (
    select substring(c.value->>'detail' from
             '([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})\)?$')::uuid as id,
      c.value->>'name' = 'edition'
        and c.value->>'detail' is not distinct from 'the original report has no stored result for this row' as unmatched
    from (values (item.payload->'checks'), (item.payload->'stored_matches')) as list(checks)
      cross join lateral jsonb_array_elements(
        case when jsonb_typeof(list.checks) = 'array' then list.checks else '[]' end) as c(value)
    where c.value->>'name' in ('duplicate', 'edition') and c.value->'ok' is distinct from 'true'::jsonb),
  named(id) as (
    select id from told where id is not null
    union
    select case when pg_input_is_valid(replaced.id, 'uuid') then replaced.id::uuid end
    from (select case when item.kind = 'amended_report' then item.payload->>'old_observation_id'
                      when item.payload->'observation' is not null then item.payload->>'supersedes' end) as replaced(id)
    where replaced.id is not null),
  stated(alias_group, at) as (
    select item.payload->'observation'->>'alias_group',
      case when pg_input_is_valid(item.payload->'observation'->>'effective_at', 'timestamptz')
           then (item.payload->'observation'->>'effective_at')::timestamptz end),
  -- no date arithmetic on an infinite or extreme date: it raises an error, and with it every list of documents
  held(alias_group, at) as (
    select alias_group, case when at between '0002-01-01 00:00Z' and '9999-01-01 00:00Z' then at end from stated),
  near(id) as (
    select o.id from held join observation o on o.profile_id = item.profile_id and o.alias_group = held.alias_group
      and o.effective_at >= (((held.at at time zone 'UTC')::date - 2)::timestamp at time zone 'UTC')
      and o.effective_at < (((held.at at time zone 'UTC')::date + 3)::timestamp at time zone 'UTC')
    where exists (select 1 from told where told.id is null)),
  version(id) as (
    select id from (select id from named union select id from near) start
    union
    select next.id from version v cross join lateral (
      select o.id from observation o where o.supersedes = v.id
      union all
      select o.supersedes from observation o where o.id = v.id and o.supersedes is not null) next)
  select exists (select 1 from named n
                 where n.id is not null and not exists (select 1 from observation o where o.id = n.id))
    or (exists (select 1 from told where id is null and not unmatched) and not exists (select 1 from near))
    or exists (select 1 from version v join observation o on o.id = v.id where cardinality(o.sensitivity) > 0)
$$;

-- One plain expression, so that the planner puts it into the query of the caller: a row without such a check costs a
-- look at its payload and no call.
create function oh_review_item_may_be_sensitive(item review_item) returns boolean language sql stable as $$
  select item.kind in ('candidate_row', 'amended_report') and item.status <> 'accepted'
    and (item.payload ? 'old_observation_id' or item.payload ? 'supersedes'
      or item.payload @> '{"checks": [{"name": "duplicate"}]}' or item.payload @> '{"checks": [{"name": "edition"}]}'
      or item.payload @> '{"stored_matches": [{"name": "duplicate"}]}'
      or item.payload @> '{"stored_matches": [{"name": "edition"}]}')
    and oh_held_match_is_sensitive(item)
$$;

-- 1910's rule, with the rows above.
create or replace function oh_document_is_sensitive(doc uuid) returns boolean language sql stable as $$
  select
    exists (select 1 from observation o left join src s on s.id = o.src_id
            where (o.document_id = doc or s.document_id = doc) and cardinality(o.sensitivity) > 0)
    or exists (select 1 from observation_link l join observation o on o.id = l.observation_id
               where l.document_id = doc and cardinality(o.sensitivity) > 0)
    or exists (select 1 from src s join observation_link l on l.src_id = s.id join observation o on o.id = l.observation_id
               where s.document_id = doc and cardinality(o.sensitivity) > 0)
    or exists (select 1 from review_item r where r.document_id = doc and (
         oh_held_is_sensitive(r.payload->'observation')
      or oh_held_is_sensitive(r.payload->'record')
      or oh_held_is_sensitive(r.payload->'member')
      or (r.payload->>'projection' = 'health_log' and r.payload->>'record_kind' = 'dose_event'
          and exists (select 1 from dose_event f where f.profile_id = r.profile_id
                      and f.id::text = r.payload->>'supersedes' and oh_dose_event_is_sensitive(f)))))
    or exists (select 1 from review_item r where r.document_id = doc and oh_review_item_may_be_sensitive(r))
    or exists (select 1 from medication_label l join medication_statement m on m.id = l.medication_id
               where l.document_id = doc and cardinality(m.sensitivity) > 0)
    or exists (select 1 from document u where u.id = doc
               and (u.flags->'unprojected' is not null or u.flags->'sensitive' is not null))
    or exists (select 1 from family_source_observation fo where fo.document_id = doc
               and jsonb_typeof(fo.facts->'sensitivity') = 'array' and jsonb_array_length(fo.facts->'sensitivity') > 0)
    or exists (select 1 from condition f join src s on s.id = f.src_id where s.document_id = doc and cardinality(f.sensitivity) > 0)
    or exists (select 1 from medication_statement f join src s on s.id = f.src_id where s.document_id = doc and cardinality(f.sensitivity) > 0)
    or exists (select 1 from allergy f join src s on s.id = f.src_id where s.document_id = doc and cardinality(f.sensitivity) > 0)
    or exists (select 1 from immunization f join src s on s.id = f.src_id where s.document_id = doc and cardinality(f.sensitivity) > 0)
    or exists (select 1 from procedure f join src s on s.id = f.src_id where s.document_id = doc and cardinality(f.sensitivity) > 0)
    or exists (select 1 from encounter f join src s on s.id = f.src_id where s.document_id = doc and cardinality(f.sensitivity) > 0)
    or exists (select 1 from note f join src s on s.id = f.src_id where s.document_id = doc and cardinality(f.sensitivity) > 0)
    or exists (select 1 from cycle_entry f join src s on s.id = f.src_id where s.document_id = doc and cardinality(f.sensitivity) > 0)
    or exists (select 1 from cycle_interval f join src s on s.id = f.src_id where s.document_id = doc and cardinality(f.sensitivity) > 0)
    or exists (select 1 from cycle_source_link l join src s on s.id = l.src_id where s.document_id = doc)
    or exists (select 1 from dose_event f join src s on s.id = f.src_id where s.document_id = doc and oh_dose_event_is_sensitive(f))
    or exists (select 1 from pregnancy_episode f join src s on s.id = f.src_id where s.document_id = doc and cardinality(f.sensitivity) > 0)
$$;

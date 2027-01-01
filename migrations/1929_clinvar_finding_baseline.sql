-- 1929, genome: compare a finding that shows without what is known of a finding that is kept back (#600,
-- docs/design/genomics.md section 9).
--
-- A child's guardians read a comparison of the findings that show alone. For it, each finding has its own waiting
-- class per ClinVar record here. clinvar_withdrawn_baseline, with one per record for all findings together, stays for
-- the reading of a person of age.
create table if not exists clinvar_finding_baseline (
  dataset_id uuid not null references genome_dataset on delete cascade,
  fact_id text not null,
  variation_id bigint not null,
  significance text not null,
  stars smallint not null check (stars between 0 and 4),
  release_date date,
  primary key (dataset_id, fact_id, variation_id)
);

-- Each release that an app with this migration compared, also when no class waits and nothing changed. No row for
-- genome_dataset.clinvar_compared: an older app compared last, and the next comparison starts the reading of the findings
-- that show anew.
create table if not exists clinvar_finding_state (
  dataset_id uuid not null references genome_dataset on delete cascade,
  release_date date not null,
  -- this comparison set that start: a minor's guardians read the day of it on the Genome page
  starts boolean not null,
  primary key (dataset_id, release_date)
);

-- Who reads an event: true, the guardians of a minor; false, the person once they are of age; null, both. An event
-- without a row here is from an older app and is the person's, and so is one that this migration marks as `older`.
create table if not exists genome_event_reader (
  event_id uuid primary key references genome_event on delete cascade,
  minor boolean,
  older boolean not null default false
);

-- Whose each ClinVar alert is. The guardians of a minor and the person of age each have their own, and closing one says
-- nothing of the other. One alert counts for each reader, record and release. An alert that does not count any more stays
-- on file: its genome file was retracted, and no other file has the change. An alert without a row is the person's.
create table if not exists clinvar_alert (
  item_id uuid primary key references review_item on delete cascade,
  profile_id uuid not null references profile on delete cascade,
  variation_id bigint not null,
  release_to text not null,
  minor boolean not null,              -- true: the guardians'
  counts boolean not null default true,
  for_a_minor boolean                  -- made while the minor rule applied; null: an older app made it
);
create unique index if not exists clinvar_alert_one on clinvar_alert (profile_id, variation_id, release_to, minor)
  where counts;

-- The last release had this record at more than one row, with different classes. The snapshot keeps one of them, and
-- it says something only of a finding at the variant of that row. An older app writes no value and means false.
alter table clinvar_carried add column if not exists conflicting boolean not null default false;

-- The findings that cite a place or a record, looked up for each event a minor's guardian reads
-- (withdrawal::supported_until_retracted_sql). A minor can have thousands of events of the raw calls alone.
-- Without fastupdate, because each lookup would read the list of the rows not yet sorted in.
-- Dropped first, so an index of the same name with another definition cannot stay.
drop index if exists genome_finding_variants;
create index genome_finding_variants on genome_finding using gin ((fact -> 'variants') jsonb_path_ops)
  with (fastupdate = off);

-- A waiting row that says the record was not in a release gets the class and the place of the change that is on file for
-- that release. Without such a change the row stays as it is.
update clinvar_withdrawn_baseline b set significance = e.new ->> 'significance', stars = (e.new ->> 'stars')::smallint,
  chrom = e.chrom, pos = e.pos, ref_allele = e.ref_allele, alt_allele = e.alt_allele
  from genome_event e where e.dataset_id = b.dataset_id and e.variation_id = b.variation_id
  and b.significance = 'ownhealth:absent' and e.release_to = b.release_date::text
  and e.new ->> 'significance' is not null and (e.new ->> 'stars')::smallint between 0 and 4 and e.pos is not null;

-- A change that calls a record new without an alert, where the upgrade to P/LP of the release that it is compared with
-- is on file with its alert: the person of age reads it as a downgrade, with an alert as the upgrade had. The change on
-- file stays there, and nobody reads it. Every other change stays as it is, and so does one of a finding that the minor
-- rule keeps back: whether it has an alert depends on the age of that day.
-- One change has one alert, by the rule of the comparison: a change that has an alert through another genome file, open
-- or decided, gets no second one, and an open alert of a chip becomes the one of a later genome file.
with missed as materialized (
  select distinct on (e.id) gen_random_uuid() as id, e.id as told, e.new as now, e.fact_id, u.new as was,
    r.household_id, r.payload, r.reasons, e.profile_id, e.dataset_id, e.variation_id, e.gene, e.release_from,
    e.release_to, e.chrom, e.pos, e.ref_allele, e.alt_allele, d.document_id,
    d.assay in ('chip', 'chip_imputed') as chip, d.imported_at
  from genome_event e
  join genome_event u on u.dataset_id = e.dataset_id and u.variation_id = e.variation_id
    and u.release_to = e.release_from
  join review_item r on r.kind = 'genome_reinterpretation' and r.ref_table = 'genome_event' and r.ref_id = u.id
  join genome_dataset d on d.id = e.dataset_id and d.status = 'current'
  where e.kind = 'new_assertion_on_carried_variant' and not e.alerted
    and not exists (select 1 from genome_event_reader m where m.event_id = e.id)
    and not (e.sensitive or e.adult_onset or e.carrier) and u.alerted and u.new ->> 'class' = 'plp'
    and not exists (select 1 from document doc where doc.id = d.document_id and doc.status = 'retracted')
    and exists (select 1 from genome_finding f where f.dataset_id = e.dataset_id and f.fact_id = e.fact_id
      and coalesce(f.fact ->> 'hidden_by_default', 'false') <> 'true')
  order by e.id, r.created_at
), change as (
  insert into genome_event (id, profile_id, dataset_id, variation_id, kind, gene, sensitive, adult_onset, carrier,
    old, new, release_from, release_to, alerted, fact_id, chrom, pos, ref_allele, alt_allele)
  select id, profile_id, dataset_id, variation_id,
    case when now ->> 'class' = 'conflicting' then 'became_conflicting' else 'downgraded_from_plp' end, gene,
    false, false, false,
    jsonb_build_object('class', 'plp', 'stars', was -> 'stars', 'significance', was -> 'significance',
      'fact_id', fact_id),
    now, release_from, release_to, true, fact_id, chrom, pos, ref_allele, alt_allele
  from missed
), reader as (
  insert into genome_event_reader (event_id, minor, older)
  select id, false, true from missed union all select told, true, true from missed
), alert as materialized (
  select distinct on (profile_id, variation_id, release_to) id, household_id, profile_id, variation_id, release_to,
    reasons, document_id, chip,
    payload || jsonb_build_object('event_id', id, 'release_from', release_from, 'release_to', release_to) as payload
  from missed order by profile_id, variation_id, release_to, chip, imported_at, told
), earlier as materialized (
  select a.id as alert, bool_and(coalesce((r.payload ->> 'unconfirmed')::boolean, false)) as chip_only,
    (array_agg(r.id order by r.created_at, r.id) filter (where r.status = 'open'))[1] as open
  from alert a
  join genome_event g on g.profile_id = a.profile_id and g.variation_id = a.variation_id
    and g.release_to = a.release_to
  join review_item r on r.kind = 'genome_reinterpretation' and r.ref_id = g.id and r.profile_id = a.profile_id
  join genome_dataset d on d.id = g.dataset_id and d.status <> 'retracted'
  where not exists (select 1 from document doc where doc.id = d.document_id and doc.status = 'retracted')
  group by a.id
), confirmed as (
  update review_item r set ref_id = a.id, document_id = a.document_id, payload = a.payload
  from alert a join earlier e on e.alert = a.id where r.id = e.open and e.chip_only and not a.chip
)
insert into review_item (kind, household_id, profile_id, payload, reasons, ref_table, ref_id, document_id)
select 'genome_reinterpretation', household_id, profile_id, payload, reasons, 'genome_event', id, document_id
from alert a where not exists (select 1 from earlier e where e.alert = a.id);

-- Every alert on file is the person's. Of two for one record and release, which two checks at the same time could make,
-- one counts.
insert into clinvar_alert (item_id, profile_id, variation_id, release_to, minor, counts)
select r.id, r.profile_id, e.variation_id, e.release_to, false, f.stands and row_number() over (
    partition by r.profile_id, e.variation_id, e.release_to, f.stands order by r.status <> 'open', r.created_at, r.id) = 1
  from review_item r join genome_event e on e.id = r.ref_id and e.profile_id = r.profile_id
  join genome_dataset d on d.id = e.dataset_id
  cross join lateral (select d.status <> 'retracted' and not exists
    (select 1 from document doc where doc.id = d.document_id and doc.status = 'retracted') as stands) f
  where r.kind = 'genome_reinterpretation'
on conflict do nothing;

-- The next check compares the last release again, or a newer one, and starts the reading of the findings that show. It is
-- due now for each household with a genome that was compared, and not only a week after the last one.
update source s set last_run_at = least(s.last_run_at, now() - make_interval(secs => s.poll_seconds))
  where s.kind = 'clinvar' and s.last_run_at is not null and s.poll_seconds is not null
  and exists (select 1 from genome_dataset d join profile p on p.id = d.profile_id
    where p.household_id = s.household_id and d.clinvar_compared is not null);

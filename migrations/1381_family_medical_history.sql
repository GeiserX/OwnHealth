-- Preserve the recorded precision without assigning an invented month or day.
alter table family_member
  drop constraint family_member_born_year_check,
  add check (born_year between 1 and 2200),
  add column born_date text,
  add column born_precision text check (born_precision in ('year', 'month', 'day')),
  add column born_place text,
  add column death_date text,
  add column death_precision text check (death_precision in ('year', 'month', 'day')),
  add column death_place text,
  add column notes text;

-- Lifecycle rules apply to clinical edits. Backfill the representation without adding versions.
alter table family_member disable trigger family_member_lifecycle;
update family_member set born_date = lpad(born_year::text, 4, '0'), born_precision = 'year'
where born_year is not null;
alter table family_member enable trigger family_member_lifecycle;

create table family_member_document (
  family_member_id uuid not null references family_member on delete cascade,
  document_id uuid not null references document on delete cascade,
  primary key (family_member_id, document_id)
);
create index on family_member_document (document_id);

-- The deceased ancestor has a household and an editor ACL, independent of any descendant profile.
create table family_ancestor (
  id uuid primary key default gen_random_uuid(),
  household_id uuid not null references household on delete cascade,
  created_by uuid references app_user on delete set null,
  created_at timestamptz not null default now(),
  revision_id uuid
);
create index on family_ancestor (household_id);
create table family_ancestor_editor (
  ancestor_id uuid not null references family_ancestor on delete cascade,
  user_id uuid not null references app_user on delete cascade,
  primary key (ancestor_id, user_id)
);
create table family_ancestor_revision (
  id uuid primary key default gen_random_uuid(),
  ancestor_id uuid not null references family_ancestor on delete cascade,
  previous_id uuid,
  facts jsonb not null check (
    jsonb_typeof(facts) = 'object'
    and not (facts ?| array['profile_id', 'relationship', 'fhir', 'linked_profile', 'deceased'])
  ),
  changed_by uuid references app_user on delete set null,
  received_fhir jsonb,
  recorded_at timestamptz not null default now(),
  unique (ancestor_id, id),
  foreign key (ancestor_id, previous_id) references family_ancestor_revision (ancestor_id, id)
);
create index on family_ancestor_revision (ancestor_id, recorded_at desc, id);
alter table family_ancestor add foreign key (id, revision_id)
  references family_ancestor_revision (ancestor_id, id) deferrable initially deferred;

-- The existing family_member id remains the versioned, profile-specific endpoint of the pedigree.
alter table family_member add column ancestor_id uuid references family_ancestor;
create unique index family_member_current_ancestor
  on family_member (profile_id, ancestor_id) where ancestor_id is not null and status = 'current';
alter table family_member add constraint family_member_ancestor_has_no_private_facts
  check (ancestor_id is null or (
    deceased and display_name is null and sex_at_birth is null and born_year is null and death_age is null
    and born_date is null and born_precision is null and born_place is null
    and death_date is null and death_precision is null and death_place is null and notes is null
    and conditions = '[]' and sensitivity = '{}'
  ));

-- A shared file has its own sealed storage owner. It never grants access to a profile document row.
create table family_ancestor_document (
  id uuid primary key default gen_random_uuid(),
  ancestor_id uuid references family_ancestor on delete cascade,
  staged_profile_id uuid references profile on delete cascade,
  blob_sha256 bytea not null,
  filename text,
  mime text not null,
  size_bytes bigint not null,
  sensitivity boolean not null default false,
  uploaded_by uuid references app_user on delete set null,
  created_at timestamptz not null default now(),
  revoked_at timestamptz,
  check ((ancestor_id is null) <> (staged_profile_id is null))
);
create index on family_ancestor_document (ancestor_id, created_at, id);
create index on family_ancestor_document (staged_profile_id, uploaded_by) where ancestor_id is null;

-- Legacy deceased relatives without a personal profile become shared records with one link.
-- A name match is not proof that two households recorded the same person.
alter table family_member disable trigger family_member_lifecycle;
do $$
declare
  old record;
  anchor uuid;
  revision uuid;
begin
  for old in
    select m.*, p.household_id, coalesce(p.user_id, (
      select g.user_id from profile_grant g where g.profile_id = p.id
      and g.role in ('owner', 'guardian') and not g.break_glass
      and (g.expires_at is null or g.expires_at > now())
      order by g.granted_at, g.user_id limit 1
    )) as user_id
    from family_member m join profile p on p.id = m.profile_id
    where m.deceased and m.status = 'current'
    and not exists (select 1 from family_member_link l where l.family_member_id = m.id)
  loop
    insert into family_ancestor (household_id, created_by, created_at)
      values (old.household_id, old.user_id, old.recorded_at) returning id into anchor;
    insert into family_ancestor_revision (ancestor_id, facts, recorded_at, received_fhir)
      values (anchor, jsonb_build_object(
        'display_name', old.display_name, 'sex_at_birth', old.sex_at_birth,
        'born_year', old.born_year, 'born_date', old.born_date, 'born_precision', old.born_precision,
        'born_place', old.born_place, 'death_age', old.death_age,
        'death_date', old.death_date, 'death_precision', old.death_precision,
        'death_place', old.death_place, 'notes', old.notes, 'conditions', old.conditions,
        'sensitivity', old.sensitivity
      ), old.recorded_at, old.fhir) returning id into revision;
    update family_ancestor set revision_id = revision where id = anchor;
    update family_member set ancestor_id = anchor, display_name = null, sex_at_birth = null,
      born_year = null, born_date = null, born_precision = null, born_place = null,
      death_age = null, death_date = null, death_precision = null, death_place = null,
      notes = null, conditions = '[]', sensitivity = '{}',
      fhir = jsonb_build_object('resourceType', 'FamilyMemberHistory', 'status', 'completed', 'deceasedBoolean', true)
      where id = old.id;
  end loop;
end;
$$;
alter table family_member enable trigger family_member_lifecycle;

-- Sources and edges use the current shared sensitivity and membership as well as old local tags.
create view family_member_access as
select m.id, m.src_id, m.profile_id,
  case when m.ancestor_id is null then cardinality(m.sensitivity) > 0
       else coalesce(jsonb_array_length(r.facts->'sensitivity') > 0, true) end as sensitive,
  m.ancestor_id is not null and (m.status <> 'current' or a.id is null) as unavailable
from family_member m
join profile p on p.id = m.profile_id
left join family_ancestor a on a.id = m.ancestor_id and a.household_id = p.household_id
left join family_ancestor_revision r on r.id = a.revision_id;

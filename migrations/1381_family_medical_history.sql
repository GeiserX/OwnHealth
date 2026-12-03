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
with dates as (
  select id, lpad(born_year::text, 4, '0') as year, fhir->>'bornDate' as received
  from family_member where born_year is not null
), recovered as (
  select id, case
    when left(received, 4) = year and (
      received ~ '^[0-9]{4}-(0[1-9]|1[0-2])$'
      or (received ~ '^[0-9]{4}-[0-9]{2}-[0-9]{2}$' and pg_input_is_valid(received, 'date'))
    ) then received
    else year
  end as born
  from dates
)
update family_member m set
  born_date = r.born,
  born_precision = case length(r.born) when 10 then 'day' when 7 then 'month' else 'year' end
from recovered r where m.id = r.id;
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
create index on family_ancestor (created_by);
create table family_ancestor_editor (
  ancestor_id uuid not null references family_ancestor on delete cascade,
  user_id uuid not null references app_user on delete cascade,
  primary key (ancestor_id, user_id)
);
create index on family_ancestor_editor (user_id);
create table family_ancestor_revision (
  id uuid primary key default gen_random_uuid(),
  ancestor_id uuid not null references family_ancestor on delete cascade,
  previous_id uuid,
  facts jsonb not null check (
    jsonb_typeof(facts) = 'object'
    and not (facts ?| array['profile_id', 'relationship', 'fhir', 'linked_profile', 'deceased'])
  ),
  changed_by uuid references app_user on delete set null,
  src_id text references src on delete set null,
  source_member_id uuid references family_member on delete set null,
  received_fhir jsonb,
  recorded_at timestamptz not null default now(),
  unique (ancestor_id, id),
  foreign key (ancestor_id, previous_id) references family_ancestor_revision (ancestor_id, id)
);
create index on family_ancestor_revision (ancestor_id, recorded_at desc, id);
create index on family_ancestor_revision (ancestor_id, previous_id);
create index on family_ancestor_revision (changed_by);
create index on family_ancestor_revision (src_id);
create index on family_ancestor_revision (source_member_id);
alter table family_ancestor add foreign key (id, revision_id)
  references family_ancestor_revision (ancestor_id, id) deferrable initially deferred;

-- The existing family_member id remains the versioned, profile-specific endpoint of the pedigree.
alter table family_member add column ancestor_id uuid references family_ancestor;
create index on family_member (ancestor_id);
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
create index on family_ancestor_document (staged_profile_id, uploaded_by, created_at desc, id);
create index on family_ancestor_document (uploaded_by);
create index on family_ancestor_document (blob_sha256);

-- Existing relatives stay profile-local until an editor explicitly shares them.
-- This preserves their editable relationship, living status, and received FHIR.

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

create view family_ancestor_revision_access as
select r.src_id, s.profile_id,
  coalesce(jsonb_array_length(r.facts->'sensitivity') > 0, true)
    or coalesce(jsonb_array_length(current_revision.facts->'sensitivity') > 0, true) as sensitive,
  m.id is null as unavailable
from family_ancestor_revision r
join src s on s.id = r.src_id
join family_ancestor a on a.id = r.ancestor_id
left join family_ancestor_revision current_revision on current_revision.id = a.revision_id
left join profile p on p.id = s.profile_id and p.household_id = a.household_id
left join family_member m on m.ancestor_id = a.id and m.profile_id = p.id and m.status = 'current'
where s.profile_id is not null;

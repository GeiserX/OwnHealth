-- 1330, MCP v2 Lane D: directed parent links between family history members (ancestors beyond grandparents).
--
-- family_edge is a clinical table under the lifecycle trigger: a change is a new version that
-- supersedes the old one, and removal is a retraction with a reason.
-- Each edge records `parent_of`: `from_member_id` is a parent of `to_member_id` (or of the profile
-- subject itself when `to_member_id` is NULL).
--
-- When a `family_member` is superseded by a new version, `family::supersede` also supersedes any
-- current `family_edge` rows pointing to the old member ID so current edges always reference current
-- member IDs. Retracting a member retracts its current edges in the same transaction.

create table family_edge (
  id uuid primary key default gen_random_uuid(),
  profile_id uuid not null references profile on delete cascade,
  from_member_id uuid not null references family_member on delete cascade,
  to_member_id uuid references family_member on delete cascade,
  relationship text not null default 'parent_of' check (relationship = 'parent_of'),
  recorded_at timestamptz not null default now(),
  src_id text not null references src,
  accepted_by text not null default 'person' check (accepted_by in ('auto', 'person', 'import')),
  status text not null default 'current' check (status in ('provisional', 'current', 'superseded', 'retracted')),
  status_reason text,
  supersedes uuid references family_edge,
  superseded_at timestamptz,
  check (to_member_id is null or from_member_id <> to_member_id)
);
create index on family_edge (profile_id, status);
create index on family_edge (from_member_id) where status = 'current';
create index on family_edge (to_member_id) where status = 'current' and to_member_id is not null;
create unique index family_edge_one_successor on family_edge (supersedes) where supersedes is not null;
create unique index family_edge_unique_current_member
  on family_edge (profile_id, from_member_id, to_member_id, relationship)
  where status = 'current' and to_member_id is not null;
create unique index family_edge_unique_current_subject
  on family_edge (profile_id, from_member_id, relationship)
  where status = 'current' and to_member_id is null;
create trigger family_edge_lifecycle before update on family_edge
  for each row execute function oh_clinical_lifecycle_guard();

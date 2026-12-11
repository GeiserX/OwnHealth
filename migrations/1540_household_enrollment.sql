-- Independent households on one instance (ownhealth-auth household.rs `enroll_household`).
--
-- The instance's operator can issue a single-use, expiring enrollment link. Whoever redeems it gets a
-- household of their own: a login, their own profile as owner, and that profile's data key, all in
-- one transaction. The new household has no link to the operator's household.

alter table auth_challenge drop constraint auth_challenge_purpose_check;
alter table auth_challenge add constraint auth_challenge_purpose_check check (purpose in ('setup', 'register',
  'login', 'step_up', 'enroll', 'invite', 'oidc', 'connector', 'household_enroll'));

-- What belongs to the instance rather than to a household (ownhealth-core instance.rs). One row.
--
-- `operator_user_id` is the login that runs the instance: it issues enrollment links, grants host
-- resources to households and sees the whole audit chain. It is a login, never "whoever holds the
-- founder's profile", so a profile handed to another account never carries it along. Only the
-- operator passes it on (step-up), and it ends when that login closes.
--
-- `hosts_households` turns true when the first enrollment link is redeemed, never back. Until then the
-- instance has one household, which uses the host's resources as it always did; from then on a
-- household uses only what `household_host_access` grants it.
create table instance_authority (
  id boolean primary key default true check (id),
  operator_user_id uuid references app_user,
  hosts_households boolean not null default false,
  updated_at timestamptz not null default now());

-- The founder is the first login the instance made (first-run setup makes it before any invite can).
-- An install whose founder already closed their login has no operator until the host names one
-- (`ownhealth operator --user <id>`).
insert into instance_authority (operator_user_id)
  select (select u.id from app_user u where u.disabled_at is null
          and u.id = (select f.id from app_user f order by f.created_at, f.id limit 1));

-- The host's own resources a household may use (ownhealth-core instance.rs `HostAccess`): its private
-- network (a mail server, Paperless or Nightscout at a LAN address), files on the server's disk (a
-- local ClinVar release, a mail CA file), a drop folder below OWNHEALTH_INBOX_DIR, and the imaging
-- server. Only the operator grants them. `drop_dir` is a relative path ('' for the whole inbox
-- folder); two households' drop folders never overlap.
create table household_host_access (
  household_id uuid primary key references household on delete cascade,
  private_network boolean not null default false,
  local_files boolean not null default false,
  drop_dir text check (drop_dir is null or (drop_dir !~ '^/' and drop_dir !~ '(^|/)\.' and drop_dir !~ '//')),
  imaging boolean not null default false,
  granted_by uuid references app_user,
  granted_at timestamptz not null default now());
-- One Orthanc serves the instance, and its study ids are global: one household holds it at a time.
create unique index household_host_access_one_imaging on household_host_access (imaging) where imaging;

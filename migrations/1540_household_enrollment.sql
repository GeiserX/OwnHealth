-- Independent households on one instance (ownhealth-auth household.rs `enroll_household`).
--
-- The instance's operator can issue a single-use, expiring enrollment link. Whoever redeems it gets a
-- household of their own: a login, their own profile as owner, and that profile's data key, all in
-- one transaction. The new household has no link to the operator's household.

alter table auth_challenge drop constraint auth_challenge_purpose_check;
alter table auth_challenge add constraint auth_challenge_purpose_check check (purpose in ('setup', 'register',
  'login', 'step_up', 'enroll', 'invite', 'oidc', 'connector', 'household_enroll'));

-- The isolation primitive. Every surface (UI, REST, MCP, export, search, counts) reaches a profile only
-- through a `profile_grant` row of the caller (access.rs `effective_permission`), so a grant never joins
-- a login to a profile of another household. A route that forgets to check the household cannot open
-- a path to another household: the grant itself is refused here.
create function profile_grant_same_household() returns trigger language plpgsql as $$
begin
  if not exists (select 1 from app_user u join profile p on p.household_id = u.household_id
                 where u.id = new.user_id and p.id = new.profile_id) then
    raise exception 'a grant joins a login and a profile of the same household'
      using errcode = 'check_violation', constraint = 'profile_grant_same_household';
  end if;
  return new;
end $$;

create trigger profile_grant_same_household before insert or update of user_id, profile_id on profile_grant
  for each row execute function profile_grant_same_household();

-- Genome-facts files are deduplicated within a household, never across households: otherwise one
-- household's import can block or reveal another household's file.
alter table genome_dataset drop constraint genome_dataset_facts_sha256_key;
create unique index genome_dataset_profile_facts_sha256 on genome_dataset (profile_id, facts_sha256);

-- Rows that join two things of one household never join two households (ownhealth-core access.rs).
--
-- Every surface reaches a profile through a grant, an emergency contact or request, a family share or
-- an ancestor editor row. The access queries also check that both ends sit in one household, so a row
-- that slipped past these checks (an old bug, a hand-edited restore) still authorizes nothing.

-- A row never moves to another household: a check on insert would mean little if the parent moved.
create function oh_household_fixed() returns trigger language plpgsql as $$
begin
  if new.household_id is distinct from old.household_id then
    raise exception 'a % row never moves to another household', tg_table_name
      using errcode = 'check_violation', constraint = tg_table_name || '_household_fixed';
  end if;
  return new;
end $$;
create trigger profile_household_fixed before update of household_id on profile
  for each row execute function oh_household_fixed();
create trigger app_user_household_fixed before update of household_id on app_user
  for each row execute function oh_household_fixed();
create trigger family_ancestor_household_fixed before update of household_id on family_ancestor
  for each row execute function oh_household_fixed();

-- The household a referenced row belongs to; null when it does not exist (its foreign key says so).
create function oh_household_of(kind text, ref uuid) returns uuid language sql stable as $$
  select case kind
    when 'household' then ref
    when 'user' then (select household_id from app_user where id = ref)
    when 'profile' then (select household_id from profile where id = ref)
    when 'ancestor' then (select household_id from family_ancestor where id = ref)
    when 'family_member' then (select p.household_id from family_member m join profile p on p.id = m.profile_id
                               where m.id = ref)
  end
$$;

-- Trigger arguments: pairs of (column, kind). Every non-null column must name a row of one household.
create function oh_same_household() returns trigger language plpgsql as $$
declare
  r jsonb := to_jsonb(new);
  first uuid;
  h uuid;
  i int := 0;
begin
  while i < tg_nargs loop
    if r->>tg_argv[i] is not null then
      h := oh_household_of(tg_argv[i + 1], (r->>tg_argv[i])::uuid);
      if h is not null then
        if first is not null and h <> first then
          raise exception 'a % row joins two households', tg_table_name
            using errcode = 'check_violation', constraint = tg_table_name || '_same_household';
        end if;
        first := h;
      end if;
    end if;
    i := i + 2;
  end loop;
  return new;
end $$;

-- What a restore or a migration must not carry: every such row, by relation.
create function oh_cross_household_rows() returns table (relation text, n bigint) language sql stable as $$
  select 'profile_grant', count(*) from profile_grant g
    where oh_household_of('user', g.user_id) <> oh_household_of('profile', g.profile_id)
  union all select 'break_glass_contact', count(*) from break_glass_contact c
    where oh_household_of('user', c.contact_user_id) <> oh_household_of('profile', c.profile_id)
  union all select 'break_glass_request', count(*) from break_glass_request c
    where oh_household_of('user', c.contact_user_id) <> oh_household_of('profile', c.profile_id)
  union all select 'profile', count(*) from profile p
    where p.user_id is not null and oh_household_of('user', p.user_id) <> p.household_id
  union all select 'family_share', count(*) from family_share s
    where oh_household_of('profile', s.source_profile_id) <> oh_household_of('profile', s.target_profile_id)
  union all select 'family_ancestor_editor', count(*) from family_ancestor_editor e
    where oh_household_of('ancestor', e.ancestor_id) <> oh_household_of('user', e.user_id)
  union all select 'family_member_link', count(*) from family_member_link l
    where oh_household_of('family_member', l.family_member_id) <> oh_household_of('profile', l.linked_profile_id)
  union all select 'api_token', count(*) from api_token t
    where t.default_profile is not null and oh_household_of('user', t.user_id) <> oh_household_of('profile', t.default_profile)
  union all select 'oauth_consent', count(*) from oauth_consent t
    where t.default_profile is not null and oh_household_of('user', t.user_id) <> oh_household_of('profile', t.default_profile)
$$;

-- An install made before households could be several has none of these; any that exist authorized
-- nothing they should have, so they go (a default profile only loses its default).
do $$
declare
  r record;
begin
  for r in select * from oh_cross_household_rows() where n > 0 loop
    raise notice 'removing % cross-household % rows', r.n, r.relation;
  end loop;
end $$;
delete from profile_grant g where oh_household_of('user', g.user_id) <> oh_household_of('profile', g.profile_id);
delete from break_glass_request c
  where oh_household_of('user', c.contact_user_id) <> oh_household_of('profile', c.profile_id);
delete from break_glass_contact c
  where oh_household_of('user', c.contact_user_id) <> oh_household_of('profile', c.profile_id);
update profile p set user_id = null where p.user_id is not null and oh_household_of('user', p.user_id) <> p.household_id;
delete from family_share s
  where oh_household_of('profile', s.source_profile_id) <> oh_household_of('profile', s.target_profile_id);
delete from family_ancestor_editor e where oh_household_of('ancestor', e.ancestor_id) <> oh_household_of('user', e.user_id);
delete from family_member_link l
  where oh_household_of('family_member', l.family_member_id) <> oh_household_of('profile', l.linked_profile_id);
update api_token t set default_profile = null
  where t.default_profile is not null and oh_household_of('user', t.user_id) <> oh_household_of('profile', t.default_profile);
update oauth_consent t set default_profile = null
  where t.default_profile is not null and oh_household_of('user', t.user_id) <> oh_household_of('profile', t.default_profile);

create trigger profile_grant_same_household before insert or update of user_id, profile_id on profile_grant
  for each row execute function oh_same_household('user_id', 'user', 'profile_id', 'profile');
create trigger break_glass_contact_same_household before insert or update of contact_user_id, profile_id
  on break_glass_contact for each row execute function oh_same_household('contact_user_id', 'user', 'profile_id', 'profile');
create trigger break_glass_request_same_household before insert or update of contact_user_id, profile_id
  on break_glass_request for each row execute function oh_same_household('contact_user_id', 'user', 'profile_id', 'profile');
create trigger profile_user_same_household before insert or update of user_id on profile
  for each row execute function oh_same_household('household_id', 'household', 'user_id', 'user');
create trigger family_share_same_household before insert or update of source_profile_id, target_profile_id
  on family_share for each row
  execute function oh_same_household('source_profile_id', 'profile', 'target_profile_id', 'profile');
create trigger family_ancestor_editor_same_household before insert or update of ancestor_id, user_id
  on family_ancestor_editor for each row execute function oh_same_household('ancestor_id', 'ancestor', 'user_id', 'user');
create trigger family_member_link_same_household before insert or update of family_member_id, linked_profile_id
  on family_member_link for each row
  execute function oh_same_household('family_member_id', 'family_member', 'linked_profile_id', 'profile');
create trigger api_token_same_household before insert or update of user_id, default_profile on api_token
  for each row execute function oh_same_household('user_id', 'user', 'default_profile', 'profile');
create trigger oauth_consent_same_household before insert or update of user_id, default_profile on oauth_consent
  for each row execute function oh_same_household('user_id', 'user', 'default_profile', 'profile');

-- Genome-facts files are deduplicated within a household, never across households: otherwise one
-- household's import can block or reveal another household's file. Within a household one file has
-- one dataset, whichever profile it went to, so two imports racing into two profiles cannot both land.
alter table genome_dataset add column household_id uuid;
update genome_dataset d set household_id = p.household_id from profile p where p.id = d.profile_id;
alter table genome_dataset alter column household_id set not null;
create function genome_dataset_household() returns trigger language plpgsql as $$
begin
  new.household_id := coalesce(new.household_id, (select household_id from profile where id = new.profile_id));
  return new;
end $$;
create trigger genome_dataset_household before insert on genome_dataset
  for each row execute function genome_dataset_household();
alter table profile add constraint profile_id_household_key unique (id, household_id);
alter table genome_dataset add constraint genome_dataset_profile_household_fkey
  foreign key (profile_id, household_id) references profile (id, household_id);
alter table genome_dataset drop constraint genome_dataset_facts_sha256_key;
create unique index genome_dataset_household_facts_sha256 on genome_dataset (household_id, facts_sha256);

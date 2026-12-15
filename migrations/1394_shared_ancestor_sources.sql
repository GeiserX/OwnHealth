-- 1394: shared ancestors derived from immutable inputs (docs/design/shared-ancestor-sources.md).
--
-- Files and people only add inputs: a frozen observation of what a file said, a publication of one
-- observation on one stay of its file on a profile, and a person's authored change of one field.
-- The resolver (`family::resolve`) derives the current facts on read; the views below derive which
-- inputs count and which links show. No code path writes current facts, so none can leave them stale.

-- Composite keys, so that child rows can prove they belong to one household.
alter table family_ancestor add unique (id, household_id);
alter table profile add unique (id, household_id);
alter table document add unique (id, household_id);

-- The last committed version of the household's retained family history. A transaction that adds
-- family history inputs locks this row first and stamps every row it writes with one new version.
create table family_history_head (
  household_id uuid primary key references household on delete cascade,
  version      bigint not null default 0 check (version >= 0)
);

-- When the old revision writers stopped. A timestamp read before it uses the retained revisions.
create table family_history_cutover (
  only_row boolean primary key default true check (only_row),
  at       timestamptz not null
);
insert into family_history_cutover (at) values (clock_timestamp());

-- Lock the household's history head (creating it at version 0), before any other write lock.
-- A debug build marks every profile lock its helpers take (`ownhealth.profile_locked`, set by
-- `access::note_profile_locked`), so a path that locks a profile before this head fails its tests here
-- instead of deadlocking with a move once in production. A release build never sets the mark. The
-- head this transaction holds is marked too (`ownhealth.head_<household>`), so taking it again later
-- is no error. A rollback to a savepoint undoes both marks with the locks they stand for.
create function oh_history_lock(h uuid) returns bigint language plpgsql as $$
declare
  v bigint;
  k text := 'ownhealth.head_' || replace(h::text, '-', '');
begin
  if current_setting('ownhealth.profile_locked', true) = '1'
     and current_setting(k, true) is distinct from '1' then
    raise exception 'lock order: the family history head of household % comes before any profile lock', h;
  end if;
  insert into family_history_head (household_id) values (h) on conflict do nothing;
  select version into v from family_history_head where household_id = h for update;
  perform set_config(k, '1', true);
  return v;
end $$;

-- The history version this transaction writes at: the head advances once per transaction and
-- household, and every input row of the transaction carries the same version.
create function oh_history_advance(h uuid) returns bigint language plpgsql as $$
declare
  k text := 'ownhealth.hv_' || replace(h::text, '-', '');
  v bigint := nullif(current_setting(k, true), '')::bigint;
begin
  if v is not null then
    return v;
  end if;
  perform oh_history_lock(h);
  update family_history_head set version = version + 1 where household_id = h returning version into v;
  perform set_config(k, v::text, true);
  return v;
end $$;

alter table family_ancestor add column created_in bigint check (created_in >= 0);
update family_ancestor set created_in = 0;
alter table family_ancestor alter column created_in set not null;

create function oh_family_ancestor_created_in() returns trigger language plpgsql as $$
begin
  if new.created_in is null then
    new.created_in := oh_history_advance(new.household_id);
  end if;
  return new;
end $$;
create trigger family_ancestor_created_in before insert on family_ancestor
  for each row execute function oh_family_ancestor_created_in();

-- 1. Each interval when a document was active on a profile.
create table family_document_placement (
  document_id  uuid not null,
  generation   int  not null check (generation > 0),
  household_id uuid not null,
  profile_id   uuid not null,
  opened_at    timestamptz not null default clock_timestamp(),
  opened_in    bigint not null check (opened_in > 0),
  opened_by    uuid references app_user on delete set null,
  closed_at    timestamptz,
  closed_in    bigint,
  close_reason text check (close_reason in ('moved', 'retracted')),
  primary key (document_id, generation),
  unique (document_id, generation, profile_id),
  foreign key (document_id, household_id) references document (id, household_id) on delete cascade,
  foreign key (profile_id, household_id) references profile (id, household_id) on delete cascade,
  check ((closed_at is null) = (close_reason is null)),
  check ((closed_in is null) = (close_reason is null)),
  check (closed_in is null or opened_in <= closed_in)
);
create unique index family_document_placement_open
  on family_document_placement (document_id) where closed_in is null;
create index on family_document_placement (profile_id) where closed_in is null;
create index on family_document_placement (opened_by);

-- 2. What a file said, frozen at receipt. Every FamilyMemberHistory receipt is stored here, on the
--    local route too, so that adoption and moves never need a replay.
create table family_source_observation (
  id              uuid primary key default gen_random_uuid(),
  household_id    uuid not null,
  document_id     uuid not null,
  entry_locator   text not null,
  received_at     timestamptz not null default now(),
  ns_kind         text check (ns_kind in ('shc_signer', 'connector', 'fhir_base', 'ccda_root')),
  ns              text,
  patient         text,
  resource        text,
  source_version  text check (source_version <> ''),
  standalone_id   uuid,
  content_sha256  bytea not null check (octet_length(content_sha256) = 32),
  version_key     bytea not null check (octet_length(version_key) = 32),
  received        jsonb not null,
  facts           jsonb not null check (jsonb_typeof(facts) = 'object'),
  relationship    text not null,
  deceased        boolean not null,
  tagged_ancestor text,
  -- the relative belongs to the Patient the file is about (or the file names no one): a person's
  -- placement of the file vouches for it on a move or copy, and for no other Patient's relative
  file_patient    boolean not null default false,
  unique (document_id, entry_locator),
  unique (id, document_id),
  foreign key (document_id, household_id) references document (id, household_id) on delete cascade,
  check (num_nulls(ns_kind, ns, patient, resource) in (0, 4)),
  check ((standalone_id is null) = (ns is not null)),
  check (source_version is null or ns is not null)
);
create index family_source_observation_stream
  on family_source_observation (household_id, ns_kind, ns, patient, resource, version_key)
  where ns is not null;
create index on family_source_observation (household_id, tagged_ancestor) where tagged_ancestor is not null;
create index on family_source_observation (standalone_id) where standalone_id is not null;

-- 3. Which ancestor a stream means on one profile. ancestor_id null means "keep local".
create table family_source_binding (
  id           uuid primary key default gen_random_uuid(),
  household_id uuid not null,
  profile_id   uuid not null,
  ns_kind      text not null check (ns_kind in ('shc_signer', 'connector', 'fhir_base', 'ccda_root')),
  ns           text not null,
  patient      text not null,
  resource     text not null,
  ancestor_id  uuid,
  bound_by     uuid references app_user on delete set null,
  bound_at     timestamptz not null default now(),
  retired_at   timestamptz,
  foreign key (profile_id, household_id) references profile (id, household_id) on delete cascade,
  foreign key (ancestor_id, household_id) references family_ancestor (id, household_id) on delete cascade
);
create unique index family_source_binding_open
  on family_source_binding (profile_id, ns_kind, ns, patient, resource) where retired_at is null;
create index on family_source_binding (ancestor_id);
create index on family_source_binding (bound_by);

-- 4. The first acceptance rank of a version in a household. It outlives the publications.
create table family_accepted_version (
  household_id uuid not null references household on delete cascade,
  version_key  bytea not null check (octet_length(version_key) = 32),
  version_rank bigint generated always as identity unique,
  primary key (household_id, version_key)
);

-- 5. An acceptance: this observation, on this stay of its file, feeds this ancestor.
create table family_publication (
  id             uuid primary key default gen_random_uuid(),
  seq            bigint generated always as identity unique,
  household_id   uuid not null,
  observation_id uuid not null,
  document_id    uuid not null,
  generation     int not null,
  profile_id     uuid not null,
  ancestor_id    uuid not null,
  version_key    bytea not null,
  src_id         text not null references src on delete cascade,
  accepted_by    uuid references app_user on delete set null,
  accepted_at    timestamptz not null default clock_timestamp(),
  accepted_in    bigint not null check (accepted_in > 0),
  review_item_id uuid references review_item on delete set null,
  unique (observation_id, generation),
  foreign key (observation_id, document_id)
    references family_source_observation (id, document_id) on delete cascade,
  foreign key (document_id, generation, profile_id)
    references family_document_placement (document_id, generation, profile_id) on delete cascade,
  foreign key (document_id, household_id) references document (id, household_id) on delete cascade,
  foreign key (household_id, version_key) references family_accepted_version (household_id, version_key),
  foreign key (ancestor_id, household_id) references family_ancestor (id, household_id) on delete cascade
);
create index on family_publication (ancestor_id);
create index on family_publication (profile_id, ancestor_id);
create index on family_publication (document_id, generation);
create index on family_publication (src_id);
create index on family_publication (accepted_by);
create index on family_publication (review_item_id);

-- 6. What a person said about one field of an ancestor. One row for each field operation.
create table family_authored_change (
  seq              bigint generated always as identity primary key,
  ancestor_id      uuid not null references family_ancestor on delete cascade,
  change_set       uuid not null,
  actor_id         uuid references app_user on delete set null,
  recorded_at      timestamptz not null default clock_timestamp(),
  recorded_in      bigint not null check (recorded_in >= 0),
  reason           text,
  src_id           text references src on delete set null,
  source_member_id uuid references family_member on delete set null,
  review_item_id   uuid references review_item on delete set null,
  unit             text not null check (unit ~ '^(display_name|sex_at_birth|born|born_place|death|death_place|notes|sensitivity|restricted|condition:.+)$'),
  op               text not null check (op in ('set', 'clear', 'release', 'choose')),
  value            jsonb,
  chosen           jsonb,
  -- a value a person kept or picked from sensitive support: it keeps the ancestor sensitive after
  -- that support leaves (resolve::authored_sensitive)
  sensitive        boolean not null default false,
  check ((op = 'set') = (value is not null)),
  check ((op = 'choose') = (chosen is not null)),
  check (unit <> 'sensitivity' or (op = 'set' and jsonb_array_length(value) > 0)),
  check (unit <> 'restricted' or (op = 'set' and value = 'true'::jsonb and sensitive))
);
create index on family_authored_change (ancestor_id, seq);
create index on family_authored_change (actor_id);
create index on family_authored_change (src_id);
create index on family_authored_change (source_member_id);
create index on family_authored_change (review_item_id);
create index on family_authored_change (change_set);

-- 7. The profile's endpoint stays the existing family_member row. `linked_in` is the history version
--    at which the link began: an as-of read shows a link only when it existed at the captured version.
--    `manual_in` is the version at which a link became manual: before it, a link a file endpoint
--    turned manual showed only while a file supported it. `restricted` is the generic restriction of a
--    local relative: our export marks a relative sensitive only through its files with it (no clinical
--    label to carry), and a local relative restored from that export keeps it, apart from its labels.
alter table family_member
  add column link_kind text check (link_kind in ('manual', 'file')),
  add column unlinked_at timestamptz,
  add column unlinked_in bigint check (unlinked_in >= 0),
  add column linked_in bigint check (linked_in >= 0),
  add column manual_in bigint check (manual_in >= 0),
  add column restricted boolean not null default false,
  add constraint family_member_unlinked_in check ((unlinked_at is null) = (unlinked_in is null));

-- ---------------------------------------------------------------- write guards ----

-- History versions: a row that leaves its version empty takes the transaction's version.
create function oh_family_history_stamp() returns trigger language plpgsql as $$
begin
  if tg_table_name = 'family_document_placement' then
    if new.opened_in is null then
      new.opened_in := oh_history_advance(new.household_id);
    end if;
  elsif tg_table_name = 'family_publication' then
    if new.accepted_in is null then
      new.accepted_in := oh_history_advance(new.household_id);
    end if;
  elsif tg_table_name = 'family_authored_change' then
    if new.recorded_in is null then
      new.recorded_in := oh_history_advance(
        (select household_id from family_ancestor where id = new.ancestor_id));
    end if;
  end if;
  return new;
end $$;
create trigger family_document_placement_stamp before insert on family_document_placement
  for each row execute function oh_family_history_stamp();
create trigger family_publication_stamp before insert on family_publication
  for each row execute function oh_family_history_stamp();
create trigger family_authored_change_stamp before insert on family_authored_change
  for each row execute function oh_family_history_stamp();

-- Observations and acceptance ranks never change.
create function oh_family_frozen() returns trigger language plpgsql as $$
begin
  raise exception '% rows are immutable', tg_table_name using errcode = 'check_violation';
end $$;
create trigger family_source_observation_frozen before update on family_source_observation
  for each row execute function oh_family_frozen();
create trigger family_accepted_version_frozen before update on family_accepted_version
  for each row execute function oh_family_frozen();

-- Publications and authored changes only lose attribution when the attributed row is deleted.
create function oh_family_attribution_only() returns trigger language plpgsql as $$
declare
  cols text[] := tg_argv;
  c text;
  o jsonb := to_jsonb(old);
  n jsonb := to_jsonb(new);
  parent_alive boolean;
begin
  foreach c in array cols loop
    if n->c is distinct from o->c then
      if not (o->>c is not null and n->c = 'null'::jsonb) then
        raise exception '% rows are immutable', tg_table_name using errcode = 'check_violation';
      end if;
      parent_alive := case
        when c in ('accepted_by', 'actor_id', 'changed_by') then exists (select 1 from app_user where id = (o->>c)::uuid)
        when c = 'review_item_id' then exists (select 1 from review_item where id = (o->>c)::uuid)
        when c = 'src_id' then exists (select 1 from src where id = o->>c)
        when c = 'source_member_id' then exists (select 1 from family_member where id = (o->>c)::uuid)
        else true end;
      if parent_alive then
        raise exception '% rows are immutable', tg_table_name using errcode = 'check_violation';
      end if;
    end if;
  end loop;
  if (n - cols) is distinct from (o - cols) then
    raise exception '% rows are immutable', tg_table_name using errcode = 'check_violation';
  end if;
  return new;
end $$;
create trigger family_publication_attribution before update on family_publication
  for each row execute function oh_family_attribution_only('accepted_by', 'review_item_id');
create trigger family_authored_change_attribution before update on family_authored_change
  for each row execute function oh_family_attribution_only('actor_id', 'review_item_id', 'src_id', 'source_member_id');

-- A placement closes once. Its opener can only become unknown when the account is deleted.
create function oh_family_placement_guard() returns trigger language plpgsql as $$
declare
  o jsonb := to_jsonb(old) - array['opened_by', 'closed_at', 'closed_in', 'close_reason'];
  n jsonb := to_jsonb(new) - array['opened_by', 'closed_at', 'closed_in', 'close_reason'];
begin
  if n is distinct from o then
    raise exception 'placements only close' using errcode = 'check_violation';
  end if;
  if new.opened_by is distinct from old.opened_by
     and (new.opened_by is not null or exists (select 1 from app_user where id = old.opened_by)) then
    raise exception 'placements only close' using errcode = 'check_violation';
  end if;
  if (new.close_reason, new.closed_at, new.closed_in) is distinct from (old.close_reason, old.closed_at, old.closed_in) then
    if old.close_reason is not null then
      raise exception 'a placement closes once' using errcode = 'check_violation';
    end if;
    if new.closed_in is null then
      new.closed_in := oh_history_advance(new.household_id);
    end if;
    if new.closed_at is null then
      new.closed_at := clock_timestamp();
    end if;
  end if;
  return new;
end $$;
create trigger family_document_placement_guard before update on family_document_placement
  for each row execute function oh_family_placement_guard();

-- A publication carries its observation's version and lands on an open placement of its household.
create function oh_family_publication_check() returns trigger language plpgsql as $$
declare
  obs record;
  pl record;
begin
  select version_key, household_id into obs from family_source_observation where id = new.observation_id;
  if obs.version_key is distinct from new.version_key or obs.household_id is distinct from new.household_id then
    raise exception 'a publication carries its observation''s version' using errcode = 'check_violation';
  end if;
  select opened_in, closed_in into pl from family_document_placement
   where document_id = new.document_id and generation = new.generation;
  if pl.closed_in is not null or new.accepted_in < pl.opened_in then
    raise exception 'a publication needs an open placement' using errcode = 'check_violation';
  end if;
  return new;
end $$;
create trigger family_publication_check before insert on family_publication
  for each row execute function oh_family_publication_check();

-- A publication needs a current endpoint for its (profile, ancestor) when it is inserted. A
-- foreign key cannot target the partial unique index on family_member, so a deferred check does.
create function oh_family_publication_endpoint() returns trigger language plpgsql as $$
begin
  if not exists (select 1 from family_member m
                 where m.profile_id = new.profile_id and m.ancestor_id = new.ancestor_id
                   and m.status = 'current' and m.unlinked_at is null) then
    raise exception 'a publication needs a current endpoint on its profile' using errcode = 'check_violation';
  end if;
  return null;
end $$;
create constraint trigger family_publication_endpoint after insert on family_publication
  deferrable initially deferred for each row execute function oh_family_publication_endpoint();

-- An open placement stands for the document's active assignment: a move or a retraction closes it
-- in the same transaction. An active document may have no open placement yet (a re-upload opens
-- its next generation when the import routes a relative to the shared path).
create function oh_family_placement_matches(doc uuid) returns void language plpgsql as $$
declare
  d record;
  open_profile uuid;
begin
  select profile_id into open_profile from family_document_placement where document_id = doc and closed_in is null;
  if open_profile is null then
    return;
  end if;
  select status, profile_id into d from document where id = doc;
  if not found then
    return;
  end if;
  if d.status <> 'active' or d.profile_id is distinct from open_profile then
    raise exception 'document % moved without its family placement', doc using errcode = 'check_violation';
  end if;
end $$;
create function oh_family_document_placement_check() returns trigger language plpgsql as $$
begin
  if tg_table_name = 'document' then
    perform oh_family_placement_matches(new.id);
  else
    perform oh_family_placement_matches(new.document_id);
  end if;
  return null;
end $$;
create constraint trigger document_family_placement after update of status, profile_id on document
  deferrable initially deferred for each row execute function oh_family_document_placement_check();
create constraint trigger family_document_placement_matches after insert or update on family_document_placement
  deferrable initially deferred for each row execute function oh_family_document_placement_check();

-- The lifecycle of a family member row, plus the one change the old guard forbids: an explicit
-- unlink stamps unlinked_at and unlinked_in when it retracts a shared endpoint.
create function oh_family_member_lifecycle_guard() returns trigger language plpgsql as $$
declare
  frozen text[] := array['status', 'status_reason', 'superseded_at', 'unlinked_at', 'unlinked_in'];
begin
  if (to_jsonb(new) - frozen) is distinct from (to_jsonb(old) - frozen) then
    raise exception 'clinical rows are immutable: insert a new version instead (table %)', tg_table_name
      using errcode = 'check_violation';
  end if;
  if new.unlinked_at is distinct from old.unlinked_at then
    if not (old.unlinked_at is null and new.ancestor_id is not null
            and old.status = 'current' and new.status = 'retracted') then
      raise exception 'unlinked_at is set once, by the unlink that retracts a shared link'
        using errcode = 'check_violation';
    end if;
    if new.unlinked_in is null then
      new.unlinked_in := oh_history_advance((select household_id from profile where id = new.profile_id));
    end if;
  elsif new.unlinked_in is distinct from old.unlinked_in then
    raise exception 'unlinked_in changes only with unlinked_at'
      using errcode = 'check_violation';
  end if;
  if new.status is distinct from old.status then
    if not (
      (old.status = 'provisional' and new.status in ('current', 'superseded', 'retracted'))
      or (old.status = 'current' and new.status in ('superseded', 'retracted'))
    ) then
      raise exception 'lifecycle transition % -> % not allowed (table %)', old.status, new.status, tg_table_name
        using errcode = 'check_violation';
    end if;
  elsif new.superseded_at is distinct from old.superseded_at
        or new.status_reason is distinct from old.status_reason then
    raise exception 'status_reason and superseded_at change only with the lifecycle (table %)', tg_table_name
      using errcode = 'check_violation';
  end if;
  return new;
end $$;

-- ------------------------------------------------------- backfill (section 8) ----

alter table family_member disable trigger family_member_lifecycle;
update family_member set link_kind = 'manual', linked_in = 0, manual_in = 0 where ancestor_id is not null;
alter table family_member enable trigger family_member_lifecycle;
drop trigger family_member_lifecycle on family_member;
create trigger family_member_lifecycle before update on family_member
  for each row execute function oh_family_member_lifecycle_guard();
alter table family_member
  add constraint family_member_link_kind check ((ancestor_id is null) = (link_kind is null));

-- A new link takes the transaction's history version; a new version of the same link keeps the
-- version its link began at. A manual version keeps the version its link became manual at: a new
-- manual link's own, a manual predecessor's, or this transaction's when it replaces a file endpoint,
-- so an as-of read never shows the link across the time no file supported the file endpoint. The
-- insert advances (and so locks) the household's history head, which every writer of a link takes
-- before its other locks.
create function oh_family_member_linked_in() returns trigger language plpgsql as $$
declare
  prev_kind text;
  prev_manual bigint;
  prev_linked bigint;
begin
  if new.ancestor_id is null then
    return new;
  end if;
  select m.linked_in, m.link_kind, m.manual_in into prev_linked, prev_kind, prev_manual from family_member m
   where m.id = new.supersedes and m.profile_id = new.profile_id and m.ancestor_id = new.ancestor_id
     and m.unlinked_at is null;
  if new.linked_in is null then
    new.linked_in := coalesce(prev_linked,
                              oh_history_advance((select household_id from profile where id = new.profile_id)));
  end if;
  if new.link_kind = 'manual' and new.manual_in is null then
    new.manual_in := case
      when prev_kind = 'manual' then prev_manual
      when prev_kind is null then new.linked_in
      else oh_history_advance((select household_id from profile where id = new.profile_id))
    end;
  end if;
  return new;
end $$;
create trigger family_member_linked_in before insert on family_member
  for each row execute function oh_family_member_linked_in();
alter table family_member
  add constraint family_member_linked_in check ((ancestor_id is null) = (linked_in is null)),
  add constraint family_member_manual_in check ((link_kind is not distinct from 'manual') = (manual_in is not null));

-- One baseline change set per existing ancestor, at version 0: a `set` for each non-empty unit of
-- its current revision, with the revision's actor, time, source and source link.
-- The slot of a condition, the same string as `resolve::condition_slot`: `system|code` when it has a
-- code, `text:<text>` when it has text, `kind:<kind>` otherwise. Each part escapes `\`, `|` and `#`
-- with a `\`, so the `|` between system and code and the `#n` of a second condition in one slot are the
-- only bare separators. Text lowercases ASCII letters only and folds runs of Unicode white space (the
-- set Rust's `char::is_whitespace` uses) to one space, rules SQL and Rust apply exactly alike.
create function oh_slot_part(t text) returns text language sql immutable as $$
  select regexp_replace(t, '([\\|#])', '\\\1', 'g')
$$;
create function oh_slot_text(t text) returns text language sql immutable as $$
  select translate(
    regexp_replace(
      regexp_replace(t, '[\u0009-\u000D\u0020\u0085\u00A0\u1680\u2000-\u200A\u2028\u2029\u202F\u205F\u3000]+', ' ', 'g'),
      '^ | $', '', 'g'),
    'ABCDEFGHIJKLMNOPQRSTUVWXYZ', 'abcdefghijklmnopqrstuvwxyz')
$$;
create function oh_condition_slot(c jsonb) returns text language sql immutable as $$
  select case
    when coalesce(c->>'code_system', '') <> '' and coalesce(c->>'code', '') <> ''
      then oh_slot_part(c->>'code_system') || '|' || oh_slot_part(c->>'code')
    when oh_slot_text(coalesce(c->>'text', '')) <> ''
      then 'text:' || oh_slot_part(oh_slot_text(c->>'text'))
    else 'kind:' || oh_slot_part(coalesce(c->>'kind', ''))
  end
$$;

with current_revision as (
  select a.id as ancestor_id, gen_random_uuid() as change_set, r.facts f, r.changed_by, r.recorded_at,
         r.src_id, r.source_member_id
  from family_ancestor a join family_ancestor_revision r on r.id = a.revision_id
), units as (
  select c.*, u.ord, u.unit, u.value from current_revision c
  cross join lateral (
    select 1 as ord, 'display_name' as unit, to_jsonb(c.f->>'display_name') as value
      where coalesce(c.f->>'display_name', '') <> ''
    union all
    select 2, 'sex_at_birth', to_jsonb(c.f->>'sex_at_birth') where coalesce(c.f->>'sex_at_birth', '') <> ''
    union all
    select 3, 'born', jsonb_strip_nulls(jsonb_build_object(
        'date', coalesce(c.f->>'born_date', lpad(c.f->>'born_year', 4, '0')),
        'precision', coalesce(c.f->>'born_precision',
          case length(coalesce(c.f->>'born_date', lpad(c.f->>'born_year', 4, '0')))
            when 10 then 'day' when 7 then 'month' else 'year' end),
        'year', coalesce((c.f->>'born_year')::int, left(c.f->>'born_date', 4)::int)))
      where coalesce(c.f->>'born_date', c.f->>'born_year') is not null
    union all
    select 4, 'born_place', to_jsonb(c.f->>'born_place') where coalesce(c.f->>'born_place', '') <> ''
    union all
    select 5, 'death', jsonb_strip_nulls(jsonb_build_object(
        'date', c.f->>'death_date',
        'precision', case when c.f->>'death_date' is not null then coalesce(c.f->>'death_precision',
          case length(c.f->>'death_date') when 10 then 'day' when 7 then 'month' else 'year' end) end,
        'age', (c.f->>'death_age')::int))
      where coalesce(c.f->>'death_date', c.f->>'death_age') is not null
    union all
    select 6, 'death_place', to_jsonb(c.f->>'death_place') where coalesce(c.f->>'death_place', '') <> ''
    union all
    select 7, 'notes', to_jsonb(c.f->>'notes') where coalesce(c.f->>'notes', '') <> ''
    union all
    select 8, 'sensitivity', (select jsonb_agg(distinct t order by t) from jsonb_array_elements_text(c.f->'sensitivity') t)
      where jsonb_typeof(c.f->'sensitivity') = 'array' and jsonb_array_length(c.f->'sensitivity') > 0
    union all
    select 100 + s.n, 'condition:' || s.slot || case when s.dup > 1 then '#' || s.dup else '' end, s.value
    from (
      select e.value, e.n, oh_condition_slot(e.value) as slot,
             row_number() over (partition by oh_condition_slot(e.value) order by e.n) as dup
      from jsonb_array_elements(case when jsonb_typeof(c.f->'conditions') = 'array' then c.f->'conditions' else '[]' end)
        with ordinality as e(value, n)
    ) s
  ) u
)
insert into family_authored_change
  (ancestor_id, change_set, actor_id, recorded_at, recorded_in, reason, src_id, source_member_id, unit, op, value)
select ancestor_id, change_set, changed_by, recorded_at, 0, 'baseline', src_id, source_member_id, unit, 'set', value
from units order by ancestor_id, ord;

-- ------------------------------------------------------------ eligibility ----

-- One rule for a held payload (a review item's `observation`, `record` or relative `member`): it is
-- sensitive when it has labels of its own or carries a relative's generic restriction. The review
-- list keeps the same rule in Rust (`review_shown::held_sensitive`).
create function oh_held_is_sensitive(held jsonb) returns boolean language sql immutable as $$
  select case when jsonb_typeof(held->'sensitivity') = 'array'
              then jsonb_array_length(held->'sensitivity') > 0 else false end
      or coalesce(held->'restricted' = 'true'::jsonb, false)
$$;

-- One rule for "this document is sensitive", for document access and the family views alike:
-- `documents::sensitive_document_sql` calls it.
create function oh_document_is_sensitive(doc uuid) returns boolean language sql stable as $$
  select
    exists (select 1 from observation o left join src s on s.id = o.src_id
            where (o.document_id = doc or s.document_id = doc) and cardinality(o.sensitivity) > 0)
    or exists (select 1 from review_item r where r.document_id = doc and (
         oh_held_is_sensitive(r.payload->'observation')
      or oh_held_is_sensitive(r.payload->'record')
      or oh_held_is_sensitive(r.payload->'member')))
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
$$;

-- The publications that count now: an open placement of an active document on that profile.
create view family_eligible_publication as
select p.id, p.seq, p.household_id, p.ancestor_id, p.profile_id, p.document_id, p.generation,
       p.observation_id, p.src_id, p.accepted_at, p.version_key, v.version_rank,
       oh_document_is_sensitive(p.document_id) as document_sensitive,
       o.ns_kind, o.ns, o.patient, o.resource, o.standalone_id, o.content_sha256, o.facts
from family_publication p
join family_document_placement pl
  on pl.document_id = p.document_id
 and pl.generation = p.generation
 and pl.profile_id = p.profile_id
join document d on d.id = p.document_id
join family_source_observation o on o.id = p.observation_id
join family_accepted_version v
  on v.household_id = p.household_id and v.version_key = p.version_key
where pl.closed_in is null
  and d.status = 'active'
  and d.profile_id = p.profile_id;

-- The publications that counted at `cutoff_version`: the placement interval stands for the
-- document's historical active assignment.
create function family_eligible_publication_at(h uuid, cutoff_version bigint)
returns table (id uuid, seq bigint, household_id uuid, ancestor_id uuid, profile_id uuid, document_id uuid,
               generation int, observation_id uuid, src_id text, accepted_at timestamptz, version_key bytea,
               version_rank bigint, document_sensitive boolean, ns_kind text, ns text, patient text,
               resource text, standalone_id uuid, content_sha256 bytea, facts jsonb)
language sql stable as $$
  select p.id, p.seq, p.household_id, p.ancestor_id, p.profile_id, p.document_id, p.generation,
         p.observation_id, p.src_id, p.accepted_at, p.version_key, v.version_rank,
         oh_document_is_sensitive(p.document_id),
         o.ns_kind, o.ns, o.patient, o.resource, o.standalone_id, o.content_sha256, o.facts
  from family_publication p
  join family_document_placement pl
    on pl.document_id = p.document_id and pl.generation = p.generation and pl.profile_id = p.profile_id
  join family_source_observation o on o.id = p.observation_id
  join family_accepted_version v on v.household_id = p.household_id and v.version_key = p.version_key
  where p.household_id = h
    and pl.opened_in <= cutoff_version
    and (pl.closed_in is null or cutoff_version < pl.closed_in)
    and p.accepted_in <= cutoff_version
$$;

create view family_link_visible as
select m.id as member_id, m.profile_id, m.ancestor_id, m.relationship
from family_member m
where m.ancestor_id is not null
  and m.status = 'current'
  and m.unlinked_at is null
  and (m.link_kind = 'manual'
       or exists (select 1 from family_eligible_publication e
                  where e.profile_id = m.profile_id and e.ancestor_id = m.ancestor_id));

create view family_ancestor_sensitive as
select a.id as ancestor_id,
       exists (select 1 from family_eligible_publication e
               where e.ancestor_id = a.id
                 and (e.document_sensitive
                      or (jsonb_typeof(e.facts->'sensitivity') = 'array'
                          and jsonb_array_length(e.facts->'sensitivity') > 0)))
       or exists (select 1 from family_authored_change c
                  where c.ancestor_id = a.id and (c.unit = 'sensitivity' or c.sensitive)) as sensitive
from family_ancestor a;

-- Sources and edges take a shared relative's availability from its visible link and its
-- sensitivity from its current inputs.
drop view family_member_access;
create view family_member_access as
select m.id, m.src_id, m.profile_id,
  case when m.ancestor_id is null then cardinality(m.sensitivity) > 0 or m.restricted
       else coalesce(s.sensitive, true) end as sensitive,
  m.ancestor_id is not null and (a.id is null or v.member_id is null) as unavailable
from family_member m
join profile p on p.id = m.profile_id
left join family_ancestor a on a.id = m.ancestor_id and a.household_id = p.household_id
left join family_ancestor_sensitive s on s.ancestor_id = a.id
left join family_link_visible v on v.member_id = m.id;

-- A correction's source: a retained revision (before the cutover) or an authored change. It keeps
-- the historical revision's own tag check and adds the ancestor's current sensitivity.
drop view family_ancestor_revision_access;
create view family_ancestor_revision_access as
select r.src_id, s.profile_id,
  coalesce(jsonb_array_length(r.facts->'sensitivity') > 0, true) or coalesce(cs.sensitive, true) as sensitive,
  v.member_id is null as unavailable
from family_ancestor_revision r
join src s on s.id = r.src_id
join family_ancestor a on a.id = r.ancestor_id
left join family_ancestor_sensitive cs on cs.ancestor_id = a.id
left join profile p on p.id = s.profile_id and p.household_id = a.household_id
left join family_link_visible v on v.ancestor_id = a.id and v.profile_id = p.id
where s.profile_id is not null
union all
select c.src_id, s.profile_id,
  (c.unit = 'sensitivity') or c.sensitive or coalesce(cs.sensitive, true) as sensitive,
  v.member_id is null as unavailable
from family_authored_change c
join src s on s.id = c.src_id
join family_ancestor a on a.id = c.ancestor_id
left join family_ancestor_sensitive cs on cs.ancestor_id = a.id
left join profile p on p.id = s.profile_id and p.household_id = a.household_id
left join family_link_visible v on v.ancestor_id = a.id and v.profile_id = p.id
where s.profile_id is not null
union all
select e.src_id, e.profile_id, coalesce(cs.sensitive, true), v.member_id is null
from family_publication e
left join family_ancestor_sensitive cs on cs.ancestor_id = e.ancestor_id
left join family_link_visible v on v.ancestor_id = e.ancestor_id and v.profile_id = e.profile_id;

-- The revision pointer is gone: the resolver derives the current facts. The revisions stay as
-- read-only history of the time before the cutover.
alter table family_ancestor drop column revision_id;
create trigger family_ancestor_revision_closed before insert on family_ancestor_revision
  for each row execute function oh_family_frozen();
create trigger family_ancestor_revision_attribution before update on family_ancestor_revision
  for each row execute function oh_family_attribution_only('changed_by', 'src_id', 'source_member_id');

alter table review_item drop constraint review_item_kind_check;
alter table review_item add constraint review_item_kind_check check (kind in ('candidate_row', 'agent_proposal',
  'fhir_unmapped', 'document_identity', 'amended_report', 'rederive_diff', 'genome_reinterpretation', 'job_failed',
  'restore_check_failed', 'pending_document', 'near_duplicate', 'encrypted_document', 'source_gap',
  'fhir_unmapped_summary', 'family_proposal', 'imaging_study', 'mcp_change', 'family_link', 'family_change',
  'family_conflict', 'family_adopt'));

-- ------------------------------------------------------------- history head guard ----

-- Every write to the shared history advances its household's head, in the transaction that writes
-- (#305 review round 6): a link, an unlink, a placement, a publication, an authored change or an
-- ancestor, whether it is inserted, ended or deleted (a profile delete removes its links and
-- placements, a retraction ends a link). `family::shared::Snapshot` reads the heads before and after
-- a read committed read and trusts equal heads, so no such write may leave them equal. The guard is
-- the write itself: it advances the head, which locks it, so a path that took a profile lock first
-- fails the debug-build order check (`oh_history_lock`) in its tests. A local relative (no ancestor)
-- is no shared history: a read takes it in one statement. A row whose household is being deleted
-- has no head to advance.
create function oh_family_history_touch() returns trigger language plpgsql as $$
declare
  r record;
  h uuid;
begin
  if tg_op = 'DELETE' then
    r := old;
  else
    r := new;
  end if;
  if tg_table_name = 'family_member' then
    if r.ancestor_id is null then
      return null;
    end if;
    h := (select household_id from profile where id = r.profile_id);
  elsif tg_table_name = 'family_authored_change' then
    h := (select household_id from family_ancestor where id = r.ancestor_id);
  else
    h := r.household_id;
  end if;
  if h is not null and exists (select 1 from household where id = h) then
    perform oh_history_advance(h);
  end if;
  return null;
end $$;
create trigger family_member_history_touch after insert or delete on family_member
  for each row execute function oh_family_history_touch();
create trigger family_member_history_lifecycle after update on family_member
  for each row when (old.status is distinct from new.status or old.unlinked_at is distinct from new.unlinked_at)
  execute function oh_family_history_touch();
-- An insert of the rows below advances the head already (their version stamp); an update of a
-- publication, an authored change or an ancestor changes attribution only (a deleted user's id goes),
-- which no read of the history depends on.
create trigger family_document_placement_history_close after update on family_document_placement
  for each row when (old.closed_in is distinct from new.closed_in) execute function oh_family_history_touch();
create trigger family_document_placement_history_touch after delete on family_document_placement
  for each row execute function oh_family_history_touch();
create trigger family_publication_history_touch after delete on family_publication
  for each row execute function oh_family_history_touch();
create trigger family_authored_change_history_touch after delete on family_authored_change
  for each row execute function oh_family_history_touch();
create trigger family_ancestor_history_touch after delete on family_ancestor
  for each row execute function oh_family_history_touch();

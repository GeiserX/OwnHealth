-- 1530: what supports or disputes one fact of a shared ancestor (data-gap design 7).
--
-- A claim says how one field of a shared ancestor stands: reported (someone said so), documented (a
-- file of the ancestor shows it) or disputed (someone doubts it). Several claims of one field can
-- stand at once, so a birth year can be documented by a certificate and disputed by a letter. A claim
-- names the field by the same unit key the authored changes use (`family_authored_change.unit`).
-- Rows never change, apart from one withdrawal and the attribution a deleted account or review loses.
-- Every write advances the household's family history head, so an as-of read sees a claim only from
-- the version that added it until the version that withdrew it.

-- A claim's document must be evidence of the same ancestor.
alter table family_ancestor_document add unique (id, ancestor_id);

create table family_claim (
  id             uuid primary key default gen_random_uuid(),
  ancestor_id    uuid not null references family_ancestor on delete cascade,
  unit           text not null check (unit ~ '^(display_name|sex_at_birth|born|born_place|death|death_place|notes|condition:.+)$'),
  assertion      text not null check (assertion in ('reported', 'documented', 'disputed')),
  document_id    uuid,
  note           text check (note is null or (char_length(note) between 1 and 500)),
  added_by       uuid references app_user on delete set null,
  added_at       timestamptz not null default clock_timestamp(),
  added_in       bigint check (added_in > 0),
  review_item_id uuid references review_item on delete set null,
  withdrawn_by   uuid references app_user on delete set null,
  withdrawn_at   timestamptz,
  withdrawn_in   bigint,
  foreign key (document_id, ancestor_id) references family_ancestor_document (id, ancestor_id) on delete cascade,
  -- a documented claim names the file that documents it
  check (assertion <> 'documented' or document_id is not null),
  check ((withdrawn_at is null) = (withdrawn_in is null)),
  check (withdrawn_in is null or withdrawn_in >= added_in)
);
create index on family_claim (ancestor_id, unit, added_in);
create index on family_claim (document_id);
create index on family_claim (added_by);
create index on family_claim (withdrawn_by);
create index on family_claim (review_item_id);
-- One open claim per field, assertion and file (or none): a second identical claim adds nothing.
create unique index family_claim_open
  on family_claim (ancestor_id, unit, assertion, coalesce(document_id, '00000000-0000-0000-0000-000000000000'::uuid))
  where withdrawn_in is null;

-- An insert takes the transaction's history version; a withdrawal takes it once.
create function oh_family_claim_guard() returns trigger language plpgsql as $$
declare
  h uuid := (select household_id from family_ancestor where id = new.ancestor_id);
  o jsonb;
  n jsonb;
begin
  if tg_op = 'INSERT' then
    if new.withdrawn_in is not null or new.withdrawn_at is not null or new.withdrawn_by is not null then
      raise exception 'a claim is added open' using errcode = 'check_violation';
    end if;
    new.added_in := oh_history_advance(h);
    new.added_at := clock_timestamp();
    return new;
  end if;
  o := to_jsonb(old) - array['added_by', 'review_item_id', 'withdrawn_by', 'withdrawn_at', 'withdrawn_in'];
  n := to_jsonb(new) - array['added_by', 'review_item_id', 'withdrawn_by', 'withdrawn_at', 'withdrawn_in'];
  if n is distinct from o then
    raise exception 'family_claim rows are immutable' using errcode = 'check_violation';
  end if;
  -- attribution only goes, when the account or review it names is deleted
  if (new.added_by is distinct from old.added_by
        and (new.added_by is not null or exists (select 1 from app_user where id = old.added_by)))
     or (new.review_item_id is distinct from old.review_item_id
        and (new.review_item_id is not null or exists (select 1 from review_item where id = old.review_item_id))) then
    raise exception 'family_claim rows are immutable' using errcode = 'check_violation';
  end if;
  if new.withdrawn_in is distinct from old.withdrawn_in or new.withdrawn_at is distinct from old.withdrawn_at then
    if old.withdrawn_in is not null then
      raise exception 'a claim is withdrawn once' using errcode = 'check_violation';
    end if;
    new.withdrawn_in := oh_history_advance(h);
    new.withdrawn_at := clock_timestamp();
  elsif new.withdrawn_by is distinct from old.withdrawn_by
        and (new.withdrawn_by is not null or exists (select 1 from app_user where id = old.withdrawn_by)) then
    raise exception 'family_claim rows are immutable' using errcode = 'check_violation';
  end if;
  return new;
end $$;
create trigger family_claim_guard before insert or update on family_claim
  for each row execute function oh_family_claim_guard();
-- A delete (the ancestor or its file going) changes what a read sees, so it advances the head too.
create function oh_family_claim_touch() returns trigger language plpgsql as $$
declare
  h uuid := (select household_id from family_ancestor where id = old.ancestor_id);
begin
  if h is not null and exists (select 1 from household where id = h) then
    perform oh_history_advance(h);
  end if;
  return null;
end $$;
create trigger family_claim_history_touch after delete on family_claim
  for each row execute function oh_family_claim_touch();

-- 1840 stamp floor: the newest record stamp each backend has committed, so the current view of a
-- read never starts behind a row it can already see.
--
-- A record's `recorded_at`, `superseded_at` and `linked_at` come from the writer's clock, and the
-- current view of an MCP call keeps the rows stamped at or before its cutoff. A cutoff of `now()`
-- alone fails when the clock steps back (an NTP correction, or a VM guest agent resyncing a
-- drifting clock): a write stamped before the step and committed then is later than every `now()`
-- for a while, so the read drops a row it can see. The cutoff is `greatest(now(), max(newest))` over
-- this table instead.
--
-- A statement trigger on every table with one of those columns records the newest stamp the
-- statement wrote, in the same transaction, so the floor commits with the rows and a rolled-back
-- write leaves no trace. There is one row per backend: a backend runs one transaction at a time,
-- so no two writers ever wait on the same row.

create table stamp_floor (
  backend integer primary key,
  newest timestamptz not null
);

create index stamp_floor_newest on stamp_floor (newest);

-- The arguments name the stamp columns of the table the trigger sits on.
create function oh_note_stamp_floor() returns trigger language plpgsql as $$
declare
  top timestamptz;
begin
  execute format('select max(greatest(%s)) from oh_new_rows',
                 (select string_agg(quote_ident(c), ', ') from unnest(tg_argv) c))
    into top;
  if top is not null then
    insert into stamp_floor (backend, newest) values (pg_backend_pid(), top)
    on conflict (backend) do update set newest = greatest(stamp_floor.newest, excluded.newest);
  end if;
  return null;
end
$$;

-- A trigger with a transition table takes one event, so each table gets one for inserts and one
-- for updates (a supersede or retraction sets `superseded_at` by update).
do $$
declare
  t record;
begin
  for t in
    select c.table_name::text as name,
           string_agg(quote_literal(c.column_name), ', ' order by c.column_name) as columns
      from information_schema.columns c
      join information_schema.tables r
        on r.table_schema = c.table_schema and r.table_name = c.table_name
     where c.table_schema = 'public'
       and r.table_type = 'BASE TABLE'
       and c.column_name in ('recorded_at', 'superseded_at', 'linked_at')
       and c.data_type = 'timestamp with time zone'
     group by c.table_name
  loop
    execute format(
      'create trigger %I after insert on %I referencing new table as oh_new_rows '
      'for each statement execute function oh_note_stamp_floor(%s)',
      t.name || '_stamp_floor_insert', t.name, t.columns);
    execute format(
      'create trigger %I after update on %I referencing new table as oh_new_rows '
      'for each statement execute function oh_note_stamp_floor(%s)',
      t.name || '_stamp_floor_update', t.name, t.columns);
  end loop;
end
$$;

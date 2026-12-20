-- 1850 stamp floor follow-ups: keep the floor trigger-owned, seed old stamps, and make the
-- security-definer trigger independent of the caller's search path.

create or replace function public.oh_note_stamp_floor() returns trigger language plpgsql
  security definer set search_path = pg_catalog, pg_temp as $$
declare
  top timestamptz;
begin
  execute format('select max(greatest(%s)) from oh_new_rows',
                 (select string_agg(quote_ident(c), ', ') from unnest(tg_argv) c))
    into top;
  if top is not null then
    insert into public.stamp_floor (backend, newest) values (pg_backend_pid(), top)
    on conflict (backend) do update
      set newest = greatest(public.stamp_floor.newest, excluded.newest);
  end if;
  return null;
end
$$;
revoke all on function public.oh_note_stamp_floor() from public;

-- 1840 started with an empty floor. Preserve the newest stamp already present when this upgrade
-- runs, so a row written ahead of a temporarily slow clock is visible immediately.
do $$
declare
  t record;
  candidate timestamptz;
  top timestamptz;
begin
  for t in
    select c.table_name::text as name,
           string_agg(format('%I', c.column_name), ', ' order by c.column_name) as columns
      from information_schema.columns c
      join information_schema.tables r
        on r.table_schema = c.table_schema and r.table_name = c.table_name
     where c.table_schema = 'public'
       and r.table_type = 'BASE TABLE'
       and c.column_name in ('recorded_at', 'superseded_at', 'linked_at')
       and c.data_type = 'timestamp with time zone'
     group by c.table_name
  loop
    execute format('select max(greatest(%s)) from public.%I', t.columns, t.name) into candidate;
    if candidate is not null and (top is null or candidate > top) then
      top := candidate;
    end if;
  end loop;
  if top is not null then
    insert into public.stamp_floor (backend, newest) values (pg_backend_pid(), top)
    on conflict (backend) do update
      set newest = greatest(public.stamp_floor.newest, excluded.newest);
  end if;
end
$$;

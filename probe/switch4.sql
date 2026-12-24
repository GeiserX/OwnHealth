-- part 4: an old script cannot give the rights back
create table public.retired_app_login (name text primary key);
insert into public.retired_app_login select unnest(olds) from oh_cfg union select 'ownhealth_app' where 'ownhealth_app' <> (select new_login from oh_cfg);
create function public.refuse_retired_login() returns event_trigger language plpgsql set search_path = pg_catalog, pg_temp as $$
declare bad text;
begin
  select l.name into bad from public.retired_app_login l join pg_roles r on r.rolname = l.name
   where exists (select 1 from pg_class c where c.relnamespace = 'public'::regnamespace and c.relkind in ('r', 'p', 'v', 'm')
     and (has_any_column_privilege(r.oid, c.oid, 'insert, update, references') or has_table_privilege(r.oid, c.oid, 'delete, truncate, trigger')
          or (c.relname <> 'schema_migrations' and has_any_column_privilege(r.oid, c.oid, 'select')))) limit 1;
  if bad is not null then
    raise exception 'login % belongs to an older version of the app and gets no rights on this database', bad;
  end if;
end $$;
create event trigger oh_retired_app_login on ddl_command_end when tag in ('GRANT') execute function public.refuse_retired_login();

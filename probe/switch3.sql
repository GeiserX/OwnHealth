-- part 4: take every right from the old logins, then look at what they can still do
do $$
declare cfg oh_cfg; o text; bad text;
begin
  select * into cfg from oh_cfg;
  foreach o in array cfg.olds loop
    execute format('revoke all on all tables in schema public from %I', o);
    execute format('revoke all on all sequences in schema public from %I', o);
    execute format('revoke all on all functions in schema public from %I', o);
    execute format('revoke all on schema public from %I', o);
    -- an old app must be able to read that the schema is newer, or it takes the database for an empty one
    execute format('grant usage on schema public to %I', o);
    execute format('grant select on public.schema_migrations to %I', o);
    select string_agg(distinct what, '; ') into bad from (
      select 'superuser' what from pg_roles where rolname = o and rolsuper
      union all select 'owns ' || oid::regclass from pg_class where relnamespace = 'public'::regnamespace and pg_get_userbyid(relowner) = o
      union all select 'may use ' || c.oid::regclass from pg_class c where c.relnamespace = 'public'::regnamespace and c.relkind in ('r', 'p', 'v', 'm', 'f')
        and (has_table_privilege(o, c.oid, 'insert, update, delete, truncate, references, trigger, maintain')
             or has_any_column_privilege(o, c.oid, 'insert, update, references')
             or (c.oid <> 'public.schema_migrations'::regclass and has_any_column_privilege(o, c.oid, 'select')))
      union all select 'may use ' || c.oid::regclass from pg_class c where c.relnamespace = 'public'::regnamespace and 
        case when c.relkind = 'S' then has_sequence_privilege(o, c.oid, 'usage, select, update') else false end
      union all select 'may create in schema public' where has_schema_privilege(o, 'public', 'create')
      union all select 'may run ' || p.oid::regprocedure from pg_proc p where p.prosecdef and p.pronamespace = 'public'::regnamespace and has_function_privilege(o, p.oid, 'execute')
      union all select 'may become ' || g.rolname from pg_roles g where g.rolname <> o and pg_has_role(o, g.oid, 'member')
        and (g.rolsuper or g.rolname = cfg.new_login or g.rolname like 'pg\_%'
             or exists (select 1 from pg_class c where c.relnamespace = 'public'::regnamespace and c.relkind in ('r', 'p') and has_any_column_privilege(g.oid, c.oid, 'select, insert, update')))
    ) x where not exists (select 1 from pg_roles where rolname = o and rolsuper) or what = 'superuser';
    if bad is not null then raise exception 'refused: old login % still %', o, left(bad, 300); end if;
  end loop;
end $$;

do $$
declare w text;
begin
  if current_user <> (select pg_get_userbyid(datdba) from pg_database where datname = current_database()) then raise exception 'refused: this login is not the owner of the database'; end if;
  select string_agg(datname, ', ' order by datname) into w from pg_database where datname not in (current_database(), 'postgres', 'template0', 'template1');
  if w is not null then raise exception 'refused: this server has other databases: %', w; end if;
  select string_agg(r.rolname, ', ' order by r.rolname) into w from pg_roles r where r.rolname !~ '^pg_' and r.rolname <> current_user and r.rolname <> 'ownhealth_app';
  if w is not null then raise exception 'refused: this server has other logins or groups: %', w; end if;
  if exists (select 1 from pg_prepared_xacts) then raise exception 'refused: a prepared transaction is open'; end if;
  if exists (select 1 from pg_replication_slots) or exists (select 1 from pg_subscription) then raise exception 'refused: this server replicates'; end if;
  select string_agg(name || '=' || setting, ', ') into w from pg_settings where name in ('shared_preload_libraries', 'session_preload_libraries', 'local_preload_libraries') and setting <> '';
  if w is not null then raise exception 'refused: the server loads extra libraries: %', w; end if;
  select string_agg(extname, ', ') into w from pg_extension where extname in ('dblink', 'postgres_fdw', 'file_fdw', 'pg_cron', 'pgaudit', 'pg_stat_statements');
  if w is not null then raise exception 'refused: extension %', w; end if;
  select string_agg(coalesce(auth_method, error), ', ') into w from pg_hba_file_rules
   where error is not null or (type <> 'local' and coalesce(address, '') not in ('127.0.0.1', '::1') and auth_method not in ('scram-sha-256', 'md5', 'reject'));
  if w is not null then raise exception 'refused: login method not supported: %', w; end if;
  if (select setting from pg_settings where name = 'data_directory') is null or not exists (select 1 from pg_ls_dir('/proc') p where p = '1') then raise exception 'refused: cannot see logins that are half done'; end if;
end $$;

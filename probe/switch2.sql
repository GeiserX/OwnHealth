-- part 2: nobody else may be connected as a login of the app or the owner
do $$
declare cfg oh_cfg; who text;
begin
  select * into cfg from oh_cfg;
  select string_agg(usename || ' x' || n, ', ' order by usename) into who from (
    select s.usename, count(*) n from pg_stat_activity s join pg_database d on d.oid = s.datid
     where s.datname = current_database() and s.pid <> pg_backend_pid() and s.backend_type = 'client backend'
       and (s.usename::text = any (cfg.olds || cfg.new_login) or s.usesysid = d.datdba) group by 1) x;
  if who is not null then raise exception 'refused: still connected: %', who; end if;
end $$;

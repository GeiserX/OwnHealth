-- part 1: what must be true before any change, then every table locked
set local lock_timeout = '4s';
create temp table oh_cfg on commit drop as
  select nullif(:'new_login', '') as new_login, :'restored' = '1' as restored, array[]::text[] as olds;
do $$
declare cfg oh_cfg; owner text; olds text[]; t regclass;
begin
  select * into cfg from oh_cfg;
  select pg_get_userbyid(datdba) into owner from pg_database where datname = current_database();
  if cfg.new_login is null then raise exception 'refused: no new app login is configured'; end if;
  if cfg.new_login in (owner, current_user) then raise exception 'refused: the new app login is the owner'; end if;
  -- a login that may write is an old app login, whatever its name; a superuser counts when the app rights name it
  select array_agg(r.rolname::text order by 1) into olds from pg_roles r
   where r.rolcanlogin and r.rolname <> owner and case when r.rolsuper
     then exists (select 1 from pg_class c, aclexplode(c.relacl) a where c.relnamespace = 'public'::regnamespace and a.grantee = r.oid)
     else exists (select 1 from pg_class c where c.relnamespace = 'public'::regnamespace and c.relkind in ('r', 'p')
                  and has_table_privilege(r.oid, c.oid, 'insert')) end;
  olds := coalesce(olds, array[]::text[]);
  if cfg.new_login = any (olds) then raise exception 'refused: the new app login already has rights here, use one of its own'; end if;
  if olds = '{}' and not cfg.restored then raise exception 'refused: this install has no separate app login'; end if;
  if exists (select 1 from pg_default_acl) then raise exception 'refused: default rights give a login access to new tables'; end if;
  execute 'update oh_cfg set olds = $1' using olds;
  for t in select c.oid::regclass from pg_class c where c.relnamespace = 'public'::regnamespace and c.relkind in ('r', 'p') order by c.oid loop
    execute format('lock table %s in access exclusive mode', t);
  end loop;
end $$;

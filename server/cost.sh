set -euo pipefail
psql "$OWNHEALTH_TEST_ADMIN_URL" -X -q -v ON_ERROR_STOP=1 <<'S'
create database cost;
\c cost
create table observation(id uuid primary key default gen_random_uuid(), profile_id int, category text, sensitivity text[] not null default '{}', supersedes uuid references observation, status text, ver int, pad text default repeat('x',600));
create unique index observation_one_successor on observation(supersedes) where supersedes is not null;
create index on observation(profile_id, status);
insert into observation(profile_id,category,status,ver) select 1,'laboratory','current',0 from generate_series(1,30000);
insert into observation(profile_id,category,status,ver) select 2,'laboratory','current',0 from generate_series(1,90000);
insert into observation(profile_id,category,status,ver) select 1,'laboratory','superseded',-1 from generate_series(1,5000);
insert into observation(profile_id,category,status,ver,supersedes) select 1,category,'current',-2,id from observation where ver=-1;
insert into observation(profile_id,category,status,ver) select 1,'laboratory','superseded',1 from generate_series(1,200);
do $$ begin for v in 1..19 loop insert into observation(profile_id,category,status,ver,supersedes) select 1,category,case when v=19 then 'current' else 'superseded' end,v+1,id from observation where ver=v; end loop; end $$;
vacuum analyze observation;
prepare walk(uuid[]) as with recursive version as (select id as named, id, profile_id, category as category, sensitivity from observation where id = any($1) union select v.named, n.id, n.profile_id, n.category, n.sensitivity from version v cross join lateral (select id, profile_id, category as category, sensitivity from observation where supersedes = v.id offset 0) n) select named, profile_id, category, sensitivity from version;
select count(*) all_versions, count(*) filter (where status='current') current, count(*) filter (where status<>'current') replaced from observation where profile_id=1;
with recursive c as (select id,1 n from (select id from observation where ver=1 limit 1) z union all select o.id,n+1 from observation o join c on o.supersedes=c.id) select array_agg(id) as chain from c where n<20 \gset
select array_agg(id) as replaced from observation where profile_id=1 and status<>'current' \gset
select array_agg(id) as once from observation where profile_id=1 and ver=-1 \gset
\timing on
\o /dev/null
\echo LIST current, full rows, three times
select * from observation where profile_id=1 and status='current';
select * from observation where profile_id=1 and status='current';
select * from observation where profile_id=1 and status='current';
\echo LIST all versions, full rows, three times
select * from observation where profile_id=1;
select * from observation where profile_id=1;
select * from observation where profile_id=1;
\echo WALK one chain of 20, three times
execute walk(:'chain');
execute walk(:'chain');
execute walk(:'chain');
\echo WALK 5000 results replaced once, three times
execute walk(:'once');
execute walk(:'once');
execute walk(:'once');
\echo WALK all replaced rows, with 200 chains of 20, three times
execute walk(:'replaced');
execute walk(:'replaced');
execute walk(:'replaced');
S

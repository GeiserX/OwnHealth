-- the prototype of the move alone: made-up data, no app code
set local lock_timeout = '4s';
do $$ declare t text; begin
  foreach t in array array['review_item','genome_event','clinvar_carried','clinvar_withdrawn_baseline','job'] loop
    if to_regclass('public.'||t) is not null then execute format('lock table public.%I in access exclusive mode', t); end if;
  end loop;
  create schema ownhealth_live;
  foreach t in array array['review_item','genome_event','clinvar_carried','clinvar_withdrawn_baseline','job'] loop
    if to_regclass('public.'||t) is not null then execute format('alter table public.%I set schema ownhealth_live', t); end if;
  end loop;
end $$;
insert into schema_migrations (version, name, checksum) values (1906, 'move_live_tables', 'prototype');

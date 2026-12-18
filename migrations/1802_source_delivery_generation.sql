-- A switch off cancels deliveries authenticated before it, even after a switch back on.
-- Keep the token valid for new deliveries. Rotate the generation on every disable path.
alter table source add column delivery_generation bigint not null default 0;

create function oh_source_disabled() returns trigger language plpgsql as $$
begin
    new.delivery_generation := old.delivery_generation + 1;
    return new;
end;
$$;

create trigger source_disabled before update of enabled on source
    for each row when (old.enabled and not new.enabled) execute function oh_source_disabled();

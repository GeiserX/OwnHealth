-- A password login's name (ownhealth-auth password.rs `login_name`), apart from the person's display name.
--
-- Until now a password login signed in with its display name, so renaming a profile changed the name
-- a person signs in with, and two logins with one name locked each other out. Now the sign-in name is
-- set once, when the password is, and never follows a rename. It is unique on the instance.
--
-- The households of one instance never compare names: a household founded through an enrollment link
-- gets a tag, and its logins sign in as `name@tag`. The household made at first run has no tag, so its
-- people keep the names they use today.

alter table household add column login_tag text unique check (login_tag ~ '^[a-z0-9]{4,12}$');
alter table app_user add column login_name text;
create unique index app_user_login_name on app_user (login_name) where login_name is not null;

-- Every open password login keeps the name it signs in with. Two logins that shared a name could not
-- sign in at all; the older keeps the name and the others get a number, shown on their account page.
do $$
declare
  r record;
  name text;
  n int;
begin
  for r in select id, replace(lower(btrim(display_name)), '@', ' ') as base from app_user
           where password_hash is not null and disabled_at is null order by created_at, id loop
    name := r.base;
    n := 1;
    while exists (select 1 from app_user where login_name = name) loop
      n := n + 1;
      name := r.base || ' ' || n;
    end loop;
    update app_user set login_name = name where id = r.id;
  end loop;
end $$;

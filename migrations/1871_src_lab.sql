-- The lab a person names when they type a result by hand. A value read from a report takes its lab
-- from the report's issuer; a value typed by hand has no report, so its source keeps the lab the
-- person wrote, and the value shows it and is compared by it like an imported one.

alter table src
  add column lab text
    check (lab is null or char_length(btrim(lab)) between 1 and 120);

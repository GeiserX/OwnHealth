-- An old row with an invalid dose must still be retractable or replaceable.
-- The lifecycle trigger keeps the original value immutable on those transitions.
alter table immunization
  add constraint immunization_dose_number_range
  check (status in ('superseded', 'retracted') or dose_number between 1 and 99) not valid;

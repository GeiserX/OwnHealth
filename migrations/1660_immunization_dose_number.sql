-- A dose number is 1 to 99 or absent. NOT VALID: rows written before this rule stay as they are and
-- every reader skips them; the next correction of such a row has to fix the number.
alter table immunization
  add constraint immunization_dose_number_range check (dose_number between 1 and 99) not valid;

-- A person explicitly reported that a doctor confirmed this record.
ALTER TABLE src ADD COLUMN doctor_confirmed boolean NOT NULL DEFAULT false
    CHECK (NOT doctor_confirmed OR kind = 'manual');

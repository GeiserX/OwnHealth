### Fixed

- **Accepting an agent's change to a record you are correcting at the same moment no longer fails.** The two could wait for each other until the database stopped one of them, and that person saw an internal error. Now the first one is saved and the other hears that the record has changed. This covers appointments, supplement plans, diagnoses, medication, allergies, vaccines, procedures and visits. (#626)

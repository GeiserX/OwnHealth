### Fixed

- **Approving and correcting the same record at once no longer ends in an error.** This happened with updates from FHIR files. Each change could wait for the other until the database stopped one. Now the second waits its turn.

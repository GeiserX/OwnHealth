### Fixed

- **A FHIR or C-CDA import keeps its counts when its file is removed.** If a second worker was still running the same import, it found no file and replaced the saved counts with zeros.

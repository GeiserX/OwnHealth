### Changed

- **A large FHIR file or connected record is checked against your records with far fewer full searches.** OwnHealth used to search every earlier import again for each result, record and relative. Now it searches once for the whole file and then reads only what it found. What is added, skipped or sent to Review stays the same.

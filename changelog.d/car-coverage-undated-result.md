### Fixed

- **A lab result without a date is no longer stored on its import day.** The report can lack the date, or print its year with two digits. An accept of such a result stored the time of the import as its collection date. Now the accept asks for the day the sample was taken, and nothing is stored without it. A result of a clinical archive that gets its date from your answer about the date order can now be approved, also when a result of that day is already saved. Results that are already stored keep their date.

### Fixed

- **A FHIR, C-CDA or Garmin import that saved its entries is not reported as failed.** This happened when the server stopped right after the last attempt saved them.
- **A partly denied claim keeps its visit prompt when it says "Some services were denied".** The same is true of "several", "many" and "most", and of "Claim denied for some services". It counted as a claim that was denied as a whole.
- **The old copy of a moved file is removed when the server stopped at the end of its import.** This is about FHIR, C-CDA and Apple Health files. The copy stayed under the first profile if the file moved before the import was marked as done.

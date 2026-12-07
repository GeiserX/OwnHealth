Concurrent reviews, uploads, and background jobs could stall one another or fail with an internal error.

- **Review decisions and record changes.** Approvals, document moves and retractions, profile deletion, and imaging upload removal now lock shared records in the same order. If a proposal's source changes during approval, OwnHealth checks the new source or returns a conflict.
- **Background jobs.** ClinVar checks, OCR, source changes, and study restoration now coordinate with profile deletion. Importing a DICOM study allows other profile writes to continue while Orthanc receives the images.
- **Assistant approvals.** Medication label and file approvals lock their document dependencies before deciding the proposal. A large staged file can be verified while other reviews on the profile continue. Rejecting that file during verification discards it without starting an import.

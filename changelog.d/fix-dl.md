Concurrent reviews, uploads, and background jobs could stall one another or fail with an internal error.

- **Review decisions and record changes.** Approvals, document moves and retractions, profile deletion, and imaging upload removal now lock shared records in the same order. If a proposal's source changes during approval, OwnHealth checks the new source or returns a conflict.
- **Background jobs.** ClinVar checks, OCR, source changes, and study restoration now coordinate with profile deletion. Importing a DICOM study allows other profile writes to continue while Orthanc receives the images.
- **Assistant approvals.** Medication label and file approvals lock their document dependencies before deciding the proposal. Staged file verification leaves profile writes and the proposing assistant's MCP requests free to proceed. Approval checks permissions again before starting the import. A rejection that commits first discards the staged file.

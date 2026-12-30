### Fixed

- **A FHIR, C-CDA or Apple Health file that you upload again is shown as already imported.** The receipt called it imported, with the counts of its first import, although nothing was saved this time.
- **A FHIR or C-CDA import whose server stopped right after it saved the entries** keeps its own result when it runs again. If the file was removed in the meantime, it stays removed.

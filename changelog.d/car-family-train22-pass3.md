### Security

- **A finished import no longer tells of an earlier file you may not open.** The result of an import in `GET /api/jobs` counts the rows that match a report already stored. Those counts stayed when the earlier report moved to another profile or was closed. They now show only to people who may open that report. A FHIR, C-CDA or Apple Health import does not keep which file held a resource it skipped, so its result and the document's import summary count such a resource as accepted, for everybody. This also covers imports that finished before the update.
- **The card of an amended result names the earlier report only to people who may open it.** The result itself still shows. This applies to the review list, the card, the answer after you accept or reject it, and the export.

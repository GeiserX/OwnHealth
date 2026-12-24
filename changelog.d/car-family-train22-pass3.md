### Security

- **A finished import no longer tells of an earlier file you may not open.** The result of a PDF import in `GET /api/jobs` counts the rows that match a report already stored. Those counts stayed when the earlier report moved to another profile. They now show only to people who may open that report. This also covers imports that finished before the update.
- **The card of an amended result names the earlier report only to people who may open it.** The result itself still shows. This applies to the review list, the card and the answer after you accept or reject it.
- **A review card no longer quotes a result whose report moved to another profile.** The move withdraws the result, but a card that asked to replace it still showed its value and could not be accepted. That card is now hidden from the review list, its counts and the export. A held row no longer says that it repeats such a result.

### Security

- **A sensitive result also closes the withdrawn version before it.** A lab result that was accepted as the update of a withdrawn one now counts as its next version. When a person or agent has no access to sensitive data and the newer version is sensitive, both versions are closed to them. Results stored before this release are not changed. We recommend the update to everyone who shares a profile (#618).

### Fixed

- **A withdrawn result has one update on file.** When two updates of the same withdrawn lab result waited in the inbox, accepting both stored two current results. OwnHealth now refuses the second one while the first is on file.
- **The audit shows who was told about a saved result.** When you correct a row of a clinical archive, OwnHealth can ask whether a saved result already holds the value. That question names the saved results. The audit now records it, with the sources of those results.
- **An import that ran twice shows no counts when its last run is not known.** An import could start again while OwnHealth was updated, and `GET /api/jobs` then showed counts that no run could explain. Those counts are now left out, as for other imports from before the update.
- **An import that lost its job stores nothing.** An import that stops for more than five minutes is given to another worker. The first one could still finish and store the same report a second time, and `GET /api/jobs` then showed counts that did not match what was stored. OwnHealth now discards the late import and keeps the other one. The same holds for scanned pages.
- **A correction stays on screen when its result changed meanwhile.** Somebody can answer the date order again while you correct a result on **Import & review**. OwnHealth then refused the correction and closed the form, so your entry was lost. The form now stays open with your entry while the result is in the list.

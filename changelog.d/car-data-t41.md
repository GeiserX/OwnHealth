### Fixed

- **A Garmin, Strava or Fitbit export imported again is not reported as failed in two more cases.** The first is an import that was saved while something else used its job. The second is an export that moved on to another profile while its import waited.
- **An old copy of a FHIR, C-CDA or Apple Health file goes when its import ends.** This is about an import that an older version had saved, but not marked as done. When its file moved to another profile in between, a copy could stay under the first one.

### Fixed

- **A FIT, Garmin, Strava or Fitbit import that fails leaves no second file behind.** These imports store a file of their own beside the upload: the workout without its route, or the readings of the export. When the import failed after that, or the server stopped, the file stayed in the document storage and no page showed it. Now it is removed: right after a failure, and about an hour after a stop. Files that earlier versions left behind stay where they are.
- **An uploaded file of these imports goes also when something else is using its import job.** Deleting the upload could wait without a limit for whoever used the job or an earlier removal. Now it waits half a second for each. After that, the upload is removed by a later job, about an hour later at most.

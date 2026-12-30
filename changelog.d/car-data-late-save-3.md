### Fixed

- **A wearable import that was reported as failed no longer saves its readings afterwards.** This could happen when the import of a CGM, Gadgetbridge, FIT, Garmin, Strava or Fitbit file took very long. The report said that the import had failed, and the readings were there. Now nothing is saved, so you can send the file again.
- **A saved CGM, Gadgetbridge or FIT import always counts as saved.** Something else can be using the job of an import just when its readings are saved. Then the job did not note that it was done, and the import could run again or be reported as failed. Now the import waits for up to half a second. If its job is still in use, nothing is saved and it runs again.

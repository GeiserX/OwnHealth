### Fixed

- **An import that was reported as failed no longer saves its entries afterwards.** This could happen to a FHIR or C-CDA file when its import took very long. The report said that the import had failed, and the entries were there. Now nothing is saved, so you can send the file again.
- **Reading a CGM, Gadgetbridge or FIT file again is not reported as failed when it was saved.** A file is read again when you move it. A CGM or Gadgetbridge file is also read again when you remove another one.
- **When reading a stored file again fails, the report gives the real reason.** Before, it could say "lease expired" when something else was using the file. The import could also start again although its error was final.

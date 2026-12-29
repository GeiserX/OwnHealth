### Fixed

- **A CGM, Gadgetbridge or FIT import that saved its readings is not reported as failed.** This happened when the server stopped right after it had saved them. The import now ends as done, and there is one document, also when its file moved to another profile in the meantime. An import that an older version saved, and that was not marked as done before the update, still behaves as before.

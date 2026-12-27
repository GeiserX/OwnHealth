### Fixed

- **A corrected result keeps the way to its printed page.** After a person corrected a lab result, its source panel no longer showed the page the value was read from. The panel now shows that page on its own line, "Printed on", with the page image and the marked row, after any number of corrections. The edits are listed apart from it, each with the value before, the value after, the reason and the time.
- **The printed page follows the reader's access.** Each time the source is opened, OwnHealth checks the earlier versions and the file again. After the report moves to another profile, a reader of both profiles still reaches the page. A reader who cannot open the file, or cannot read one of the earlier versions, gets no link and no note that something is missing.
- **`GET /api/sources/{id}` answers `printed` and `corrections`** for a corrected observation. Both are left out when there is nothing to show.

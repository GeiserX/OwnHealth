### Fixed

- **The note about an incomplete ZIP export stays while emergency access is open.** Emergency access adds nothing to an archive, but the note in Settings counted the access it opens. A guardian whose own grant does not open the genome data then read no note, and the ZIP still left that data out. The note now follows the person's own grant, as the export does. `/api/me`, `/api/profiles` and `/api/household` give that grant's scopes in the new field `own_scopes`.

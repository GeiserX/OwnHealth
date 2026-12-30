### Fixed

- **A page of a clinical archive no longer seems to have printed a value that you corrected later.** When you opened such a page from an answer, the corrected value stood there as the printed one, with nothing changed. It now shows the value of the page, says that it was corrected, and names the value in use. The page is asked for with `GET /api/sources/{src_id}/printed`, and the fields of its answer have the same names as before.

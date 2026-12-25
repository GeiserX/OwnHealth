### Fixed

- **A document that was read more than once shows the right counts for each import.** Once an earlier report had left the profile, each import of the document took all changed values that any reading had found out of its own waiting count. An import could then show more rows than it read, or none waiting while a card still was. Each import now counts only the changed values it found itself.

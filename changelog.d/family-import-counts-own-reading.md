### Fixed

- **A document that was read more than once shows the right number of waiting rows for each import.** Once an earlier report had left the profile, each import of the document took all changed values that any reading had found out of its own waiting count. An import could then show more rows than it read, or none waiting while a card still was. The waiting count of each import now leaves out only the changed values that this import found.

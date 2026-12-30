### Fixed

- **An accept of rows that share a unit looks for a second row of the same test and time until the end.** Such a pair needs a person, so the page keeps it out of the group. The page looked only once, before it sent the first row. A row that came in after that was not seen. Now OwnHealth looks again as it stores each row, and it leaves out a row that is no longer alone. The page names that row, and accepts the others.

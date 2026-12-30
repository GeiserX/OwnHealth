### Fixed

- **A wearable day is no longer shown to an agent when the server cannot read all of its samples (#611).** While the database prepares new partitions, some samples wait in a separate table. If the server had no right to read that table, a day could cite too few imports, and a day that rests on a hidden import could be shown. The request now stops with an error, as the other readers of that table already do. A normal installation has this right.

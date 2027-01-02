### Fixed

- **The inbox no longer asks several questions for each open ClinVar alert that it only counts.** The counts, and the items that a later page passes over, asked the database two to six questions for every alert. These alerts are now decided in batches of 200 items, and a batch costs the same however many alerts it has. An alert on the page itself still asks for its words. The same alerts show, in the same order (#602).

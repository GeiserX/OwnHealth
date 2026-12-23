### Fixed

- **The profile archive follows the switch for sensitive genome results.** With the switch off, the app shows nobody an adult's sensitive genome findings or original genome files, but the ZIP export still held them, for the owner too. The archive now leaves them out until the switch is on, and its manifest says so without saying whether there are any. To get everything, the owner turns the switch on and exports again. The archive also holds an original genome file only for a grant with `read:genome_raw`, as the app does.

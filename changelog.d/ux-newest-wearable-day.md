### Fixed

- **The list of profiles no longer gives an agent the date of a wearable day it may not see (#612).** `list_profiles` and the profiles resource gave the date of the newest wearable day even when that day came from an import hidden from the agent. They now give the newest day the agent may see, or no date when there is none.
- **The list of profiles gives the right date for the newest wearable day in every time zone (#612).** For a person west of Greenwich, a measurement in the evening could give the next date, because the date was read in UTC. It is now the date of the person's own day, and east of Greenwich a new day counts from its first hour. This changes the date for everybody it was wrong for, not only when a day is hidden.

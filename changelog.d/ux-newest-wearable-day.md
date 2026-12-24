### Fixed

- **The list of profiles no longer gives an agent the date of a wearable day it may not see (#612).** `list_profiles` and the profiles resource gave the date of the newest wearable day even when that day came from an import hidden from the agent. They now give the newest day the agent may see, or no date when there is none. The date is now always the person's day. In a time zone west of Greenwich, measurements from the evening could give the next date before.

### Fixed

- **The health status and the risk calculators no longer use wearable days that are hidden from the agent (#616).** `get_health_status` gave an agent the date of the newest hidden day. The calculators resource counted hidden days in the mean blood pressure, so the agent also saw a changed SCORE2 result. Both now answer as if the profile never had those days, and so does the `state_hash`. When a day is hidden, the agent's hash can therefore differ from the one on the person's pages. The pages, the exports and the backups do not change.

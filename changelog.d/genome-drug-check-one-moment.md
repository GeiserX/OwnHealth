### Fixed

- **Agents: a past answer treats a withdrawn genome result the same way in every part.** `check_drug` and `get_health_status` read whole days, but for an `as_of` with a time they judged a withdrawal at that exact time. When a result was withdrawn at that time and restored later the same day, its row or flag was missing, while a sentence of the drug check still named its phenotype and `state_hash` still counted it. Both tools now judge a withdrawal at the end of the day, as they read the record (#623, #628).

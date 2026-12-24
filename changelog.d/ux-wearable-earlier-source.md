### Fixed

- **An agent gets the same wearable days whichever way it names the profile (#568).** A day two Apple Health imports share cites the newer one and lists the earlier one beside it. If the earlier import's file moved to another profile while the agent was reading, `search_observations` left the day out if the profile was named by its handle, but returned it, with the hidden source ID, if the profile was named by its slug. The day is now left out both ways. The same check now covers the day points of `get_trend` and the guidance in `check_drug`.

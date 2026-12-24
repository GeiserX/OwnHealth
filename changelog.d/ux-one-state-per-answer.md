### Fixed

- **An agent's answer now comes from one state of your data (#610).** Before, a file that arrived or was removed while an agent was asking could be in one part of the answer and not in another. `get_wearables` could give a day's old total without naming the file it came from. The health status could use a day from an import that is hidden from agents, so the agent could get the date of that day and a state hash built on it. `get_wearables`, `search_observations`, `get_trend`, `list_profiles`, `get_health_status` and the status, profile and calculator resources now read everything from one moment.
- **Two agent calls at the same time can no longer both use the last of the daily limit.** Each was checked before the other was counted, so together they could pass the limit. This holds for the same tools and for all resources.
- **A resource read that fails with an internal error now shows in the access log.** Failed tool calls already did.

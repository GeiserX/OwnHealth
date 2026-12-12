### Fixed

- **MCP trends of one analyte.** `get_trend` no longer averages two analytes into one series when a name matches both, such as a panel name over LDL and HDL. It lists the analytes in `choices` instead.
- **MCP absence.** `search_observations` and `get_trend` no longer say `not_measured` when results exist but are withheld from the token or left out by `flagged_only`. `flagged_only` now leaves out wearable days, which carry no flag, and says so.
- **MCP resolution.** The codes, groups and name an answer shows now come from the rows it reads. A retracted, later or withheld row no longer adds its code.
- **MCP trend buckets.** Weekly and monthly buckets count and cite only the values they average. Text results, bounds and values in another unit are listed apart, and the latest change is not shown when the newest result cannot count.

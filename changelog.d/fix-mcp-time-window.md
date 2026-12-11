### Fixed

- **MCP observation dates.** `search_observations` and `get_trend` now find, show and bucket a result on its local clinical day, as `list_records` does. A reading taken at 00:30 in UTC+2 no longer moves to the day before.
- **MCP calendar windows.** A `P<n>M` or `P<n>Y` trend window now keeps its day of the month. `P3Y` before 31 March 2026 starts on 31 March 2023, not 28 March.
- **MCP coverage.** `get_trend` coverage counts both ends of the window. `get_wearables` names its summary percentage `coverage_pct`, as the app does, and keeps `coverage` for the daily fraction of the series view.
- **MCP historical answers.** An answer pinned to `as_of` no longer shows wearable days after it, and `get_genome_findings` leaves out a dataset imported later on the same day. Answers that read by whole days or from wearable rollups say so in `limitations`.

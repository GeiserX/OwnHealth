- **Assistant trends follow reading time within a day.** When a day has several readings, the MCP trend change and direction now follow the order they were taken, as the web chart does.
- **Apple Health citations.** Assistants see the exports that supplied each day’s wearable readings. A day that combines readings from several exports cites each contributing export.
- **Record status labels.** The timeline and Records show a diagnosis in relapse or recurrence. Records and Medications show inactive and resolved allergies in the reader’s language.
- **Keep typing while a record saves.** New typing stays in the next draft on the timeline, Medications, and Import & review. The medication type and stopped controls wait for the save to finish.
- **Repeated timed entries.** Saving the same timed observation again adds a source to the existing reading. A different LOINC code, test name, or range keeps its own row.
- **Exact reference bounds.** Manual observation requests preserve the decimal digits of numeric bounds sent as JSON numbers or strings.
- **Bound results in assistant trends.** Histories of bounds or text stay visible as raw points. Longer mixed trends list bound results alongside the averages.
- **Printed values and ranges.** Manual entry keeps the value text as typed and carries a range changed during a save into the next draft.
- **Exact JSON numbers.** The server now parses JSON numbers at full precision (serde_json `arbitrary_precision`), so stored numbers keep the digits they were saved with.


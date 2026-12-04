- **Lab trend status.** A first exact result without a reference range or flag stays unassessed after a censored result such as `<180`.
- **Lab trend history.** An exact measurement before the chart's time window can inform the status of the first point shown.
- **FHIR visit imports.** Re-importing an unchanged visit after accepting it in review keeps its saved end date and skips the duplicate.
- **Due lab decisions.** Snooze, dismiss or complete each never-measured analyte separately. Older decisions still apply. Subscribed calendars replace the affected events once when their IDs change.
- **Dashboard lab gaps.** A snoozed or dismissed lab gap stays hidden on the dashboard.
- **Screening intervals.** Due explains the interval used to set the next date, such as 120 months after a colonoscopy.
- **MCP care-plan proposals.** The schema lists the required fields for new appointments and supplement plans. Corrections still accept partial fields.
- **MCP care-plan pages.** A linked visit or course retracted after the first page stays visible at that page's snapshot.
- **MCP record paging.** Narrow requests skip document and provider checks for unrelated versions when those checks are unnecessary to preserve the withheld counts. A record with an unreadable stored timestamp fails only the requests whose filters select it.


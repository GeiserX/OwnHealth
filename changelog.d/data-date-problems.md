### Changed
- A lab PDF held for its dates now names each problem with a code in the document's `flags.dates.problems` (`date_order_unclear`, `short_year_date`, `mixed_date_formats`, `date_future`, `before_birth`, `after_report`, `report_only`, `date_missing`). When the order is unclear, `flags.dates.readings` gives both possible dates (#453).
- `POST /api/review/bulk-accept` takes an optional `collected_on` (`YYYY-MM-DD`). Its rows held only for their dates are accepted on that day, and the document keeps the date picked in `flags.dates.chosen` (#453).

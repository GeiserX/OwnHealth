### Changed

- **API:** `POST /api/review/{id}/accept` takes an optional `day` (`YYYY-MM-DD`), the day of the row as the caller read it. If an answer about the date order has given the row another day since then, the accept answers 409 `review_item_changed` and stores nothing. Without `day`, the accept works as before.

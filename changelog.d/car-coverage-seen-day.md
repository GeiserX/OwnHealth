### Changed

- **API:** `POST /api/review/{id}/accept` takes an optional `day` (`YYYY-MM-DD`), the day of a result row as the caller read it: the first ten characters of its `effective_at`. If an answer about the date order has given the row another day since then, the accept answers 409 `review_item_changed` and stores nothing. Without `day`, or with null, the accept compares nothing, as before.

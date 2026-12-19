### Fixed
- Lab PDFs that print dates month first (`11/25/2026`, US style) are no longer read day first. The order comes from a date on the page with a part above 12, then from the profile's own birth date, then from the profile's country. When none of these settles it and a date could mean two days, the rows wait for review with that reason instead of a guessed date (#438).

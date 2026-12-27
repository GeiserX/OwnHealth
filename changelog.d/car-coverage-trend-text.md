### Added

- **A biomarker chart can be read without seeing it.** Under the chart, short sentences say the latest result with its unit, date and status, how many results there are and from when to when, and where more than a year passes without one. The table of results can be scrolled with the keyboard, and a screen reader names each row by its date. A number without a unit says "no unit".

### Fixed

- **The chart's name for screen readers says what the chart shows.** It left out the date and the status of the latest result, and passed over a latest result that is text, such as "Negative". The name of a point left out its status, or the lab's own flag when it has no status, and in a converted unit it gave the value in the printed unit.
- **Colours and words of a result agree.** A value that is in range no longer shows in red because the lab flagged it, and every lab flag that has words has its colour. A result without a status reads Unassessed in the table, not a dash.
- **The status at the top of a biomarker belongs to the result beside it.** When the chart left out a newer result because of its unit, the page showed the status of that newer result. If the status has changed since the day of the result, for example to Stale, the page says both.
- **At high zoom the biomarker page fits a 320-pixel window.** Long names wrap, and the tooltip of a point stays on screen.

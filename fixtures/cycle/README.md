# Cycle CSV fixtures

Synthetic files for the cycle CSV import (`ownhealth-core/src/cycle_csv.rs`, `docs/cycle-csv.md`).
Every date and value is invented, and no real export went into these files. The person they belong to
in the tests is Alex Rivera of the synthetic demo family.

| File | What it covers |
|---|---|
| `tracker-export.csv` | Day rows and period rows in one file, with item IDs, a note, and two periods known to the day |
| `remembered-periods.csv` | Periods only, with semicolons: a month known only by its month, an unknown end, a year known only by its year |
| `needs-attention.csv` | Rows the preview marks invalid or ignores in part: an unknown flow, pain over 10, an unknown symptom, a start on a day row, a flow on a period row, two periods that overlap, the same date twice, and a column the format does not name |

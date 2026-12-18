# Cycle CSV format

The Cycle page imports and exports one CSV format. Use it to bring in a cycle history kept in another
app, a spreadsheet or a notebook. The file can hold two kinds of rows, and OwnHealth keeps them apart:

- A **day row** is one logged day: flow, pain, symptoms and a note for one date.
- A **period row** is one period known only by its first and last day. Nobody logged the days in
  between, so OwnHealth stores the period and never turns it into daily values. Days inside a period
  with no day row stay "not logged" on the Cycle page and in every view an agent reads.

The import always shows a preview first. Nothing is stored until you confirm it.

## Columns

The first line names the columns. The order does not matter, and a column you do not need can be left
out. Commas, semicolons and tabs all work as separators. The file must be UTF-8 text of at most 1 MB
and 5,000 rows.

A row may have fewer cells than the header names; the missing cells are empty. A row with more cells
than the header names cannot be imported, because the extra text would be lost. This usually means a
note holds the separator: put that cell in double quotes. A quote inside a cell must be doubled, and
the whole cell must be in quotes. A row with a misplaced quote cannot be imported, and a quote that
never closes stops the whole file.

| Column | Row kind | Values |
|---|---|---|
| `record` | both | `day` or `period`. When it is empty, a row with a `date` is a day and a row with a `start` is a period. |
| `date` | day | The day, as `YYYY-MM-DD`. |
| `flow` | day | `none`, `spotting`, `light`, `medium` or `heavy`. |
| `pain` | day | A whole number from 0 to 10. |
| `symptoms` | day | Symptom IDs separated by `;` (see below). |
| `note` | day | Free text, at most 4,000 characters. |
| `start` | period | The first day: `YYYY-MM-DD`, or `YYYY-MM` or `YYYY` when only the month or the year is known. |
| `end` | period | The last day, in the same forms. Leave it empty when the end is not known. |
| `date_basis` | period | How the dates are known: `recorded` at the time, `reported` later from memory or another record, or `inferred` by a tool. The default is `reported`. |
| `item_id` | both | The row's ID in the app it came from, at most 200 characters. Importing the same item again changes nothing. When the item comes back with another date, the preview shows it as a change to the stored record, never as a second record. One file may use an ID once for a day and once for a period; two day rows or two period rows with the same ID are both refused. |

A day row needs at least one of `flow`, `pain`, `symptoms` or `note`. A row in the export's own form
(`record` set to `day` and an OwnHealth ID as `item_id`) may carry a date alone, as a logged day may.
An OwnHealth ID is any UUID: the import does not ask that the ID exist on the profile, so an export
also imports into an empty profile. A row from another app that has a `record` column set to `day`
and a UUID as its ID is read the same way.

Every date is between 0001-01-01 and 9999-12-31, so each stored record can be exported and imported
again unchanged. A symptoms cell with unknown IDs is refused once. The preview names the first five
and counts the rest.

A start known only by its month is stored as the first day of that month, and an end known only by
its month as the last day. Years work the same way. OwnHealth keeps how precisely each end is known,
so these days never count as logged.

The symptom IDs are `cramps`, `headache`, `migraine`, `bloating`, `fatigue`, `back_pain`,
`pelvic_pain`, `breast_tenderness`, `nausea`, `acne`, `mood_changes`, `anxiety`, `irritability`,
`insomnia`, `hot_flashes`, `dizziness`, `cravings`, `constipation`, `diarrhea` and `discharge_changes`.

## What the preview shows

Each row gets one of these results:

| Result | Meaning |
|---|---|
| New | Nothing is stored for this day or period yet. It will be added. |
| Already imported | This file or this item already brought exactly this. Nothing changes. |
| Confirms a record | Another source already says the same. The file is linked to that record as another source, and no row is added. |
| Differs from a record | A stored record says something else. The preview shows every value of both, the note included. You choose to keep the stored one or to replace it. A replacement keeps the old version in the record's history, with the reason you enter before you confirm. |
| Cannot be imported | The row names the field that is wrong and the values the field takes. |

Columns the format does not name are listed and not stored. A value a row cannot carry, such as a flow
on a period row, is listed as ignored and not stored. An import that writes records also keeps the
file itself, whole, as its source, ignored columns and values included. Remove any column you do not
want kept before you upload the file.

A file cannot hold the same date twice or two periods that overlap. A period that overlaps more than
one stored period cannot be imported: correct the stored periods first. When several rows differ from
the same stored record, only one of them can replace it; keep it on the others.

A period whose end is not known covers its start's whole day, month or year: a start known only as
September covers all of September. No two current periods of a profile may share a day, and the
database itself refuses them.

The preview belongs to the profile and the stored records it was made for. If the profile, the file or
a record it touches changes before you confirm, the import stops and shows a new preview.

## What is stored

The file itself is kept as the source of every row it brought, so each day and period shows where it
came from. Retracting a file in Documents removes its confirmation. A day or period added by the file
stays current while another active file confirms it. When the last file supports a replacement,
OwnHealth asks you to correct that day or period in Cycle first. Check the earlier versions there
and save the values you want to keep. You can then retract the file. If the file was imported on
the wrong profile, import it again on the right one.

The file stays out of the timeline, the record gaps and every summary.

The file is a cycle document. Only people and tokens that read cycle records see it in Documents, in
search, in the full export and in the activity log, and it stays on the profile it was imported to.

Cycle records are reproductive health data. Reading them needs both the records and the sensitive
permissions on the same grant, in the app and over MCP. They never appear in the health summary, the
emergency card or the patient summary export.

## Export

The Cycle page can download the current records in this format. Each row's `item_id` is its OwnHealth
ID, so importing the downloaded file again changes nothing. If you have since moved a record,
the preview compares the old row with its current version. A retracted record cannot be added back
from an older export. Text that starts with `=`, `+`, `-` or `@`,
or with apostrophes before one of them, gets one more leading `'` so spreadsheets do not run it, and
the import removes exactly that one again. A history larger than one importable file (5,000 rows or
1 MB) downloads as `cycle.zip`, with parts `cycle-1.csv`, `cycle-2.csv` and so on that each import on
their own.

## Example

```csv
record,date,flow,pain,symptoms,note,start,end,date_basis,item_id
day,2026-09-01,heavy,6,cramps;fatigue,Long walk,,,,d-0901
day,2026-09-02,medium,4,cramps,,,,,d-0902
period,,,,,,2026-09-01,2026-09-04,recorded,p-0901
period,,,,,,2025-11,2025-11,reported,
```

More examples, all with invented data, are in `fixtures/cycle/`.

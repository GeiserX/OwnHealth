# Clinical archive import

In **Import & review**, choose the profile and open **Upload**. **Upload clinical archive** saves originals and holds extracted PDF rows for review. Open an uploaded file to preview its rows. If a scan has no readable table, open its entry in the review queue and check the original.

**Accept exact matches** links each saved record to its source page and keeps its value. Open a row to compare the saved record with the page. You can edit and save a separate PDF reading or reject a row that the importer read in error. If a saved result may already hold the edited reading, OwnHealth stores nothing and asks: reject the row, or choose **Save as a separate result**. In **Documents**, **Accepted facts** shows the current facts cited by the original.

The preview shows how many rows match, differ or need more information. Open a skipped row to see what needs checking. You can upload a retracted sidecar again to reopen its preview.

## JSONL sidecar format

An adapter can map independently staged rows to a UTF-8 `.jsonl` or `.ndjson` file. Include one header and one JSON object per row. Upload the source reports and sidecar to the same profile. References use the original file's lowercase SHA-256, a one-based page number and an optional `bbox` in PDF points from the top left. A sidecar can hold up to 5,000 rows and 8 MiB. OwnHealth keeps the input bytes, including rows it skips.

This synthetic sidecar contains one lab row and one condition. The sample checksum is a placeholder.

```jsonl
{"schema":"ownhealth.clinical-archive/v1"}
{"kind":"observation","source":{"sha256":"0000000000000000000000000000000000000000000000000000000000000000","page":1},"lab":{"alias_group":"glucose","date":"2026-09-14","name":"Glucosa","value":"92","unit":"mg/dL","range":"70–99"}}
{"kind":"condition","source":{"sha256":"0000000000000000000000000000000000000000000000000000000000000000","page":2},"fields":{"text":"Dermatitis de contacto","onset":"2026-09-14"}}
```

A lab row can also include an RFC 3339 `at` with the printed UTC offset, a `comparator` of `<`, `<=`, `>` or `>=`, and the printed `flag`. When you include `at`, set `date` to the calendar date in that printed offset, not the UTC date. For example, `"at":"2026-09-14T00:30:00+02:00"` needs `"date":"2026-09-14"`. Leave `at` out for a date-only report. A comparator printed in `value`, such as `<92`, counts as the row's comparator. If it differs from `comparator`, the row needs review. Dates must fall between the years 1 and 9999, and text cannot contain the NUL character. The preview skips other rows and keeps their original lines. Use the saved analyte's `alias_group`. Matching compares the units as written. For example, mmol/L and mg/dL appear as different values. If the row comes from a structured source such as FHIR, add the unit code it sent as `unit_code`, beside the printed `unit`. A code OwnHealth can read decides the unit, even when it cannot read the printed text. A placeholder code such as `-` counts as no code. A different issuing lab or uncertain collection time needs a separate review. A single row cites one page. Repeat the row for each additional source.

| Record kind | Required fields | Other matching fields |
| --- | --- | --- |
| `condition` | `text` | `code`, `code_system`, `onset`, `abatement`, `clinical_status`, `verification_status` |
| `medication_statement` | `name`, `kind` (`medication` or `supplement`) | `started`, `stopped`, `ingredient`, `strength`, `dose_text`, `med_status`, `code`, `code_system` |
| `allergy` | `substance` | `code`, `code_system`, `reaction_text`, `criticality`, `clinical_status` |
| `immunization` | `vaccine` | `code`, `code_system`, `occurred`, `dose_number`, `lot` |
| `procedure` | `text` | `code`, `code_system`, `performed` |
| `encounter` | `reason_text` | `class`, `provider_name`, `period_start`, `period_end` |
| `appointment` | `title` | `starts_at`, `ends_at`, `appointment_status`, `provider`, `location` |
| `supplement_plan` | `name` | `decision`, `starts_on`, `ends_on`, `dose_text`, `schedule_text` |

Supply matching fields as recorded. Dates use ISO 8601: `YYYY-MM-DD` for a date, and an RFC 3339 timestamp for `period_start`, `period_end`, `starts_at` and `ends_at`. The preview skips a row with a date in another form. A row can include the optional REST record-version UUID in `record_id`. A label by itself needs individual confirmation. If a sidecar row matches too many records to list, add the saved record ID and upload the revised sidecar. Unmatched sidecar rows stay in the preserved file for follow-up, so they can be reviewed after the corresponding fact is recorded.

Text, Markdown and HTML supporting originals are available as downloads. The app does not render uploaded HTML.

## Agent intake

An agent can stage PDFs, PNG and JPEG images, FHIR JSON or NDJSON, C-CDA and clinical archive sidecars. Use `begin_import`, `append_import_chunk` and `submit_import` to send a file for approval.

Use `format: "clinical_archive_jsonl"` for a sidecar. The transfer needs `read:records`, `read:sensitive`, `write:propose` and the profile's import role. A person approves the transfer before reviewing the sidecar rows in the app.

Agent-staged PDFs use the regular import review. Sidecar rows can cite their pages once OwnHealth indexes them. Use **Upload clinical archive** in the browser to open PDFs in archive row review or upload supporting text, Markdown or HTML.

`list_records` and `search_observations` return authorized `corroborating_sources`. Each handle opens in `get_source`.

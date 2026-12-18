# Health log records

A health log record is one thing that happened to a person at a time: a dose taken or skipped, and later a symptom, a device, a goal, a pregnancy, a questionnaire answer or a specimen. Each kind is its own table and its own FHIR resource, but they share one way to store, correct, protect and move them. This page says how that works, then describes each kind.

## How every kind behaves

- **Versions, never edits.** A record is never changed in place. A correction writes a new version that points at the one it replaces; the old version stays in history with the reason. A retraction keeps the record and the reason, marked retracted. The database refuses a direct edit of a stored row.
- **A correction is a patch.** It names only the fields that change. A field it leaves out keeps its value; a field it sets to `null` is cleared. This means a writer who cannot see a linked record never clears that link by accident.
- **Links point at one version.** A dose links the medication course version it was taken under. When the course changes later, the dose still says what was planned at the time. Corrections may retain the original link even after the course is retracted.
- **Links stay inside one profile and must be visible.** A new link must point at a current or earlier version of a record in the same profile that the writer can see.
- **Labels only grow through links.** A record carries its own sensitivity labels plus the labels of linked versions. Each read also checks the latest version in each linked chain, including for historical entries and child items. A reader without `read:sensitive` never sees a record with a label, and never sees the link to a labelled record.
- **Three ways in, the same checks.** The web page, the REST API and an assistant over MCP all go through the same write, so they refuse the same input with the same message. An error names the field and, for a choice, the allowed values.

| Way in | How |
| --- | --- |
| Web | **Health log** in the menu. Each kind has its own card: add, correct, retract, and the version history. |
| REST | `GET` and `POST /profiles/{p}/<kind>`, `GET /profiles/{p}/<kind>/{id}`, `POST .../{id}/correct` and `POST .../{id}/retract`. `?history=true` lists earlier versions too. Writes need a signed-in person with write access and `read:records`. Changing an existing link or adding a label needs `read:sensitive`. Use `correction_reason` for the reason for a correction and `reason` for a retraction. |
| MCP | `list_records` with the kind, and `propose_change` with `record_kind` set to it. A proposal waits for a person to accept it. Links are record handles from `list_records`; free text comes back as `untrusted_text`. |
| Export | `fhir/<Resource>.ndjson` with every version, tagged with its lifecycle and labels, and `ownhealth/<table>.ndjson` with every stored column. |
| Import | A FHIR bundle or NDJSON file with the resource. The same resource sent again is skipped; a change from the same issuer goes to review and replaces the earlier version on approval. Earlier and retracted versions in an export stay out of the current list. |

## Doses: `dose_event`

One dose of a medicine or supplement: taken, skipped on purpose, or not known. A dose nobody logged is not stored at all, so a gap stays a gap and is never read as a skip.

| Field | Meaning |
| --- | --- |
| `course_id` | The medication course version from the Medications list. Optional: a dose can name its medicine alone. |
| `medicine` | The medicine name. Copied from the course when one is linked. |
| `dose_state` | `taken`, `skipped` or `unknown`. Required. |
| `scheduled_at` | When the dose was due. |
| `occurred_at` | When it was taken. Required for `taken`. |
| `dose`, `unit` | The amount actually taken, such as `0.5` `tablet`. A dose amount needs a unit. |
| `route`, `reason`, `note` | How it was taken, why it was skipped or taken, and a free note. |

A dose needs a course or a medicine name, and a due time or a taken time. Logging a dose never changes the course, the medication list or the drug check.

FHIR: `MedicationAdministration`. `status` is `completed`, `not-done` or `unknown`; `effectiveDateTime` is the taken time (the due time for a dose not taken); the due time also travels in the extension `urn:ownhealth:fhir:scheduled-at`. For skipped and unknown doses an explicit occurrence travels in `urn:ownhealth:fhir:occurred-at`. The skip reason is `statusReason`, the reason for a dose taken is `reasonCode`; `dosage.dose` holds the amount; `supportingInformation` points at the `MedicationStatement` of the course. An imported administration marked `entered-in-error` is not stored.

## Pregnancies: `pregnancy_episode`

One pregnancy a person records: when it started and how sure that date is, the estimated due date, and later the day it ended and how. Every record carries the `reproductive` label, whatever the writer sends, so only a reader with `read:sensitive` sees one. A reader without it is refused outright, never shown an empty list that could read as "not pregnant". A pregnancy is only ever recorded: nothing infers one from missing cycle logs, no other view derives a pregnancy flag, and lab reference ranges never select a pregnancy or trimester band from it.

| Field | Meaning |
| --- | --- |
| `start_on` | The day the pregnancy started. Needed unless `estimated_due_on` is given. |
| `start_precision` | How much of `start_on` is known: `day`, `month` (stored as the first day of the month) or `year` (stored as 1 January). |
| `estimated_due_on` | The estimated due date. Never before `start_on`. |
| `ended_on` | The day the pregnancy ended. Empty while it is ongoing; never before `start_on`. |
| `outcome` | `live_birth`, `miscarriage`, `termination`, `stillbirth`, `ectopic`, `other` or `unknown`. Needs `ended_on`. |
| `dating_source` | What the dates were worked out from: `lmp` (last menstrual period), `ultrasound`, `assisted_reproduction`, `clinician` or `other`. |
| `note` | A free note. |

A new dating (an ultrasound, say) or the end of the pregnancy is a correction, so the earlier dates stay in the history and a read at an earlier time shows them.

FHIR: `EpisodeOfCare`, with `patient`. `type` carries the code `pregnancy_episode` under `urn:ownhealth:fhir:record-kind`; only an `EpisodeOfCare` with that code is imported as a pregnancy, and any other episode of care stays unprojected. `status` is `finished` once ended, else `active`. `period.start` is the start date at its precision (`2026-03` for a month, `2026` for a year) and `period.end` the day it ended. The due date, the precision, the outcome, the dating source and the note travel in the extensions `urn:ownhealth:fhir:pregnancy-estimated-due-on`, `-start-precision`, `-outcome`, `-dating-source` and `urn:ownhealth:fhir:note`. An imported pregnancy gets the `reproductive` label even when the sender omitted it. An episode marked `entered-in-error` is not stored.

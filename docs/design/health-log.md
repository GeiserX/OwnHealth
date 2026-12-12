# Health log records

A health log record is one thing that happened to a person at a time: a dose taken or skipped, or an episode of a symptom. Each kind is its own table and its own FHIR resource, but they share one way to store, correct, protect and move them. This page says how that works, then describes each kind.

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

## Symptom episodes: `symptom_episode`

Each occurrence has its own record under `/profiles/{p}/symptom-episodes`. Two headaches on the same day can have different triggers and durations. A correction can add the end later. The timeline shows each current episode once, on its start day.

| Field | Meaning |
| --- | --- |
| `symptom` | Required description, up to 500 characters. |
| `started_on`, `started_at` | Exactly one start, either a date or an instant with an offset. |
| `ended_on`, `ended_at` | Optional end with the same precision choices. The end cannot precede the start. Mixed precision uses UTC days. Only two instants give an elapsed duration. |
| `site`, `intensity`, `scale` | Body area, whole number from 0 through 10, and the scale used. |
| `triggers`, `note` | Up to 20 distinct possible triggers of up to 200 characters each, and an optional note. |
| `condition_id`, `cycle_entry_id` | Optional links to specific versions. A cycle link always adds the reproductive label. Only the browser can set or see that link. MCP accepts a condition handle. |

Changing precision in a patch requires clearing the old field with `null`. The app does this when a person adds or removes a time.

FHIR `Observation` carries the category `urn:ownhealth:fhir:record-kind` with code `symptom_episode`. The description goes in `code.text`, the interval in `effectivePeriod`, the intensity in `valueInteger` and the location in `bodySite`. The extensions `urn:ownhealth:fhir:symptom-scale` and `urn:ownhealth:fhir:symptom-trigger` carry the scale and individual triggers. The native archive preserves local links. Imported identifiers never select local conditions or cycle entries.

# CONTRACTS.md

The behaviour OwnHealth keeps from one release to the next: the REST routes, the migrations, the MCP
tools and the UI rules. 0.2.0 moved the server from Python to Rust without changing any of it. The crate
map, the Rust names of the shared interfaces and the formats that must stay byte for byte (hashes,
canonical JSON, cookies, blob layout) are in [server/RUST-CONTRACTS.md](server/RUST-CONTRACTS.md). The
design behind each item lives in `docs/design/`; this file only fixes names, owners and shapes. Change
a shape here only in the same commit that changes the code, and say so in the PR.

Sections 1 to 4 and 6 (lanes, file ownership, dependency rules, service interfaces, demo hooks) are in
[server/RUST-CONTRACTS.md](server/RUST-CONTRACTS.md) sections 1 to 4 and 6. The numbering below stays
so older references keep pointing at the right section.

## 5. REST API

All routes are under `/api`, JSON, and resolve `{p}` as a profile slug, `me` or a uuid through
`core::access::require`. Errors are `{"detail": {"code": ..., "message": ..., ...}}`: 401 `unauthenticated`,
403 `forbidden` with the missing scope or action, 404 `profile_not_granted` (with `allowed` slugs),
`blob_missing` (the row is there, its stored file is not) or `unknown`, 409 for lifecycle and review conflicts, 415 `unsupported_upload`. A router module is
`server/crates/ownhealth-api/src/routes/<file>.rs` with a `router()` that `routes.rs` merges.

`lang`, on every route that takes it, is a registry language (`ownhealth_core::langs::LANGS`, today
`es` or `en`, exact and lower case). Any other value, `fr`, `EN` and `en-US` included, is 422
`literal_error` at `["query", "lang"]` (`["body", "lang"]` for a body field), never a silent other
language. An empty `lang=` counts as absent. An absent `lang` keeps the route's default: English on
the timeline and the couple view; the first registry language (Spanish) on observations, the trend
and wearables; the caller's own language on the others (status, dashboard, drug check, next draw and
its sheet, calculators, due, prevention answers, gaps and the gap letter, and the summary sheet,
export and share link bodies). A stored language outside the registry reads the first registry
language: only a `lang` the caller sent is refused. MCP tools take no REST `lang`; they speak the
token's `mcp_lang`.

A sensitive fact requires its category scope and `read:sensitive` from the same permission source.
All readers use `Permission::may_read_sensitive` with the fact's category. An active break-glass
request can add a category for ordinary reads. Sensitive facts still require both scopes on the
contact's grant because the request cannot supply `read:sensitive`.

| Owner | File (`routes/`) | Route | Notes |
|---|---|---|---|
| foundation | core.rs | `GET /me` | user, household, locale, dev flag; `features`: each optional feature of the install (`sharing`, `imaging`, `ocr`, `inbox_folder`, `wearables`) as `{on, settings}`, `settings` naming what turns it on (ownhealth-core features.rs, the same rule the routes refuse by); each profile has its `role`, `scopes`, `can_manage`, and `break_glass` (an emergency grant or an open break-glass request, which never shares). An owner or the guardian of an unclaimed profile can manage it. The count in `review_open` holds what `GET /review` would show: household items (only to a caller who can review on some profile), and the items on profiles where the caller can review whose values their scopes show |
| foundation | core.rs | `GET /profiles` | `ProfileSummary[]` the caller can read, with the same fields as the profiles in `GET /me` |
| foundation | core.rs | `GET /sources/{src_id}` | mcp.md 5.7 shape; `unknown` 404 when not visible |
| foundation | review.rs | `GET /review?status=&profile=&kind=&document_id=` | `{items, open, open_by_kind}`: a page of `limit` (default 100) items, oldest first; `open` and `open_by_kind` (open items per kind, a kind with none left out) count every open item the list would show on the profiles asked for, whatever the page, `status`, `kind` and `document_id`. Writes one read audit event with the visible item IDs. Household items (no profile) show, open and change only for a caller who can review on some profile; 404 `not_found` otherwise |
| foundation | review.rs | `GET /review/{id}` ; `POST /review/{id}/accept` `{edits?}` ; `/reject` `{reason}` ; `/reopen` ; `/dismiss` `{reason?}` | action `review`. An authorized item GET writes one read audit event. Accepting an item read from a document (a `candidate_row`, as bulk accept) needs the document's category on the caller's own grant; a `document_identity` item needs it with import access on the source and the target profile |
| foundation | review.rs | `POST /review/bulk-accept` `{document_id, min_row_conf}` | only items with no reasons that are visible on the caller's own grant. The caller also needs the document's category on that grant |
| foundation | imports.rs | `POST /imports` multipart `profile`, `files[]`, `timezone?` | returns `{items: ImportItem[]}`; action `import`. `timezone` is the browser's IANA zone: a CGM export's job carries it and reads the file's times in it when the server has no `OWNHEALTH_TIMEZONE` or one Postgres does not know. A name Postgres knows travels as it is (`Europe/Oslo`), an old name Postgres lacks (`Asia/Calcutta`) travels as its current one (`Asia/Kolkata`), and a zone Postgres does not know travels as none; a zone never refuses an upload. A PDF that brings a retracted document back also brings back each imaging study retracted with it (its report) on a profile where the caller has `write` and `read:records` on their own grant; the others stay retracted |
| foundation | imports.rs | `GET /jobs?ids=1,2` | The `result`, `filename` and `last_error` of a wearable import job (`WEARABLE_JOBS`) are `null` without `read:wearables` on the job's profile. The job itself stays visible. Each request that returns a wearable result writes one read audit row per profile with the job IDs. |
| — | app.rs | `GET /healthz`, `GET /readyz` (outside `/api`) | `/healthz` is liveness: 200 while the process serves. `/readyz` answers 503 `keyring_unusable` when the app cannot keep profile keys (a keyring folder another user owns or others may write); the answer names the folder's role and the documented fix, never a path or a user id, and the server log has the cause. One keyring check serves the probes for 5 s, off the async workers. `ownhealth healthcheck` (the image's HEALTHCHECK) reads `/readyz`. An upload then answers 503 `keys_unavailable` |
| A | observations.rs | `GET /profiles/{p}/observations?q=&loinc=&alias_group=&category=&from=&to=&units=&lang=` | `{items: ObservationOut[]}` |
| A | observations.rs | `GET /profiles/{p}/trend?code=&window=P3Y&units=&lang=` | `Trend` (mcp.md 5.3 shape) |
| A | observations.rs | `POST /aliases` | `{profile, alias, alias_group, lang?, loinc?, unit?, specimen?}`, action `review`; re-derives the household |
| B | documents.rs | `GET /profiles/{p}/documents?q=&type=&limit=&latest=fhir` ; `GET /documents/{id}` | `latest=fhir`: only documents a FHIR import read, newest stored first |
| B | documents.rs | `GET /documents/{id}/file` ; `/pages/{n}.png` ; `/pages/{n}/words` | words need `read:documents_text` for tokens; a document whose flags hold a CGM import (`cgm_csv`) needs `read:wearables` whatever its `doc_type`, in the list too |
| B | documents.rs | `POST /documents/{id}/assign` `{profile}` ; `POST /documents/{id}/retract` `{reason}` | an imaging study whose report the document is (`report_document_id`) is retracted with it and listed under `retracted_records.imaging_study` (403 `forbidden` when such a study is on a profile where the caller lacks `write` or `read:records` on their own grant: a moved report leaves its study where it was); a moved CGM export (`flags.cgm_csv`) is imported again on its new profile by `import.cgm_csv`, in the zone its file keeps |
| C | records.rs | `GET`/`POST /profiles/{p}/records/{kind}` ; `POST .../{kind}/{id}/correct` ; `.../{id}/retract` | |
| C | records.rs | `POST /profiles/{p}/manual-observations` | `201` creates a row. `200` with `linked: true` returns the existing row’s `id` and `src` after linking a repeated timed entry. |
| v1.0 records | family_history.rs | `POST /profiles/{p}/family/gedcom/preview` multipart `file` ; `POST /profiles/{p}/family/gedcom` multipart `file`, `self` | a GEDCOM 5.5.1 or 7.0 family tree, at most 10 MiB (413 `too_large`), read in memory and never stored: no blob, job or log line, and the file name is not read. Both need the `import` action and `read:records`. The preview answers `{version, people: [{i, sex, born_year, deceased, death_age, parents, partners, children}]}` (positions in the file, never a name); the import takes `self`, the person's position, and answers 201 `{proposed: [review item id], already, left_out, outside}`: one `family_proposal` review item per relative the relationship catalog has a code for (payload `{source: "gedcom", version, relationship, label: {es, en}, sex_at_birth, born_year, deceased, death_age}`, at most 200 per import), none for one already open or recorded with the same relationship, sex and birth year as the caller's family list shows it (a sensitive or masked row the caller cannot see never counts). A file that is not GEDCOM, has a line over 32 KiB, skips a level, holds over 50,000 people or families, or makes someone their own ancestor is 422 `bad_gedcom` with `reason` and `line`, never a value of the file. The items show only with `read:records`; accept (no edits) adds the relative with `family::add` (source label `GEDCOM`), dismiss adds none |
| C | records.rs | `POST /profiles/{p}/records/medication/{id}/label` multipart `file` | a label photo (PNG, JPEG or WebP, at most 15 MiB) stored as a document (doc_type `other`, no job) and linked to the current version; write role; medication reads list `labels` |
| C | wearables.rs | `GET /profiles/{p}/wearables/summary` ; `GET /profiles/{p}/wearables/{metric}?window=` | an HRV series (and the summary HRV entry) is one source for the whole window; `limitations: string[]` is there only when another source was left out |
| v1.0 wearables | ow_proxy.rs | `GET /wearables/setup` | An owner or guardian (403 `forbidden` for anyone else) gets `{api_base_url, providers: [{id, mcp, redirect_uri}], origin_fix}`. `origin_fix` is null, or `{setting, value}` when Open Wearables would build another redirect URI from the configured callback origin and the start could not refuse it (Compose without `wearables` in `COMPOSE_PROFILES` and without `OWNHEALTH_OW_ENABLED=1`); `api_base_url` and every `redirect_uri` are then null, and `value` is the setting written as needed, or null when it is no HTTP or HTTPS origin. The provider policy sets `mcp` to `served` or `withheld` for each allowlisted Open Wearables provider. Each successful read writes one audit event. |
| v1.0 wearables | ow_proxy.rs | `GET` and `HEAD /ow/api/v1/oauth/{provider}/callback`, `GET /ow/api/v1/oauth/success`, and `GET /ow/api/v1/oauth/error` (outside `/api`) | The proxy forwards the request method and query to the configured Open Wearables origin. It drops the incoming headers and body. A HEAD callback returns the sidecar's status with an empty body (a redirect returns 502). The proxy rewrites OAuth result redirects under `/ow`. The public listener needs `OWNHEALTH_OW_CALLBACK=true`. |
| D | genome.rs | `GET /profiles/{p}/genome` ; `GET /profiles/{p}/genome/variant?rsid=` ; `POST /profiles/{p}/genome/consent` | consent needs step-up |
| D | genome/events.rs | `GET /profiles/{p}/genome/events` | read:genome; the ClinVar diff's events, each named or withheld by the reader's gate; `release` (newest release compared, or null), `weekly` (the household's ClinVar check is on) and `rerun` `{en, es}` (OwnGenome's command for a reclassified call) |
| E | status.rs | `GET /profiles/{p}/status?as_of=` ; `GET /profiles/{p}/dashboard?lang=&as_of=` ; `GET /rules` | the dashboard's `review_open` is the `open` that `GET /review?profile=<slug>` answers the caller for that profile: household items and the profile's items whose values the caller's scopes show, 0 where the caller cannot review |
| E | drug_check.rs | `GET /profiles/{p}/drug-check?drug=&lang=` | |
| F | mcp_usage.rs | `GET /tokens/{id}/usage` | `/.well-known/oauth-protected-resource` lands in v0.2 |
| F | session_report.rs | `GET /mcp/session-report` and `PUT /mcp/session-report/consent` | Household owner only. Other people receive 403 without a report or consent state. See Agent session report below. |
| G | auth.rs | passkey register/login, OIDC, `POST /auth/logout`, `POST /auth/step-up` | |
| G | tokens.rs | `GET /tokens` ; `POST /tokens` (returns plaintext once) ; `DELETE /tokens/{id}` | |
| G | audit.rs | `GET /audit?profile=&limit=&before=` | |
| G | family.rs | `GET /household` (with `age_of_majority`, `transfer_pending` and `former_access`; each profile's `birth_date` only where the caller manages it, else null) ; `PUT /household/settings` `{age_of_majority}` (household owner, step-up, 14 to 21) ; `PUT /grants` ; `DELETE /grants?user_id=&profile=` ; `PUT /profiles/{p}/locks` ; `PUT /profiles/{p}/sensitive` ; `PUT /profiles/{p}/identity` `{display_name, birth_date?, sex_at_birth?, country?}` ; `POST /household/profiles` ; `POST /household/invites` ; `DELETE /profiles/{p}?confirm=<slug>` ; `DELETE /account?confirm=<name>&delete_profile=` | `POST /household/profiles` takes `relationship` `partner`, `child`, `parent`, `sibling` or `other`. `PUT /profiles/{p}/identity` replaces a profile's name, birth date, sex at birth and country (absent or null clears the last three) and keeps its slug: the profile's manager (owner, or the guardian of an unclaimed profile; else 403 `forbidden`), with step-up; 422 `bad_input` for an empty name, a birth date in the future or before 1900 or a country that is not two letters, 400 `bad_input` for a name of spaces only; 409 `of_age` (before step-up) when nobody has claimed the profile, it is a `child` of age today (a claim then ends the guardians' grants) and the new birth date is none or makes them a minor; 409 `minor` (before step-up) once the profile has a non-retracted genome dataset (whose facts document is also not retracted) or a `family_share` row where minor status protects the minor's own privacy (`source_profile_id`, or `target_profile_id` with `cascade`), for any birth-date change where the stored or new date makes the person a minor today, or the new value clears the date (a minor's birth date is then frozen both ways, an adult's cannot be cleared or set to a minor's age, and adult-to-adult corrections stay allowed). While neither exists, a guardian may correct a birth date in either direction or clear it, subject to `of_age`; delaying majority handover by moving a minor's birth date later before genome data or such sharing exists is an accepted waiver because a guardian already controls when an unclaimed child is invited to claim. A caller who corrects their own claimed profile renames their login too while it carries the old name; only the household founder (relationship `self`) also renames the household while it carries the old name. It answers `{ok, slug, changed}` (the fields that moved, `account_name` and `household_name` included) and writes one `profile_change` audit row whose `args_summary` lists each moved field: `display_name=changed`, `birth_date=changed`, `account_name=changed`, `household_name=changed` (never a name or a date, not even hashed) and `sex_at_birth=<old>><new>`, `country=<old>><new>` (`-` for none); a request that moves nothing writes none. Documents already imported are not matched again |
| G | export.rs | `POST /profiles/{p}/export` `{fmt}` | step-up; answers the zip itself |
| G | auth.rs | `/auth/state`, `/auth/setup/{begin,finish,password}`, `/auth/login/{begin,finish}`, `/auth/recovery`, `/auth/password/login`, `/auth/step-up/{begin,finish}`, `/auth/passkeys` (GET, `/begin`, `/finish`, `DELETE /{id}`), `/auth/recovery-codes`, `/auth/invite/{code}`, `/auth/enroll/{begin,finish,password}`, `/auth/oidc/{login,callback}` | 403 `step_up_required`, 403 `csrf_failed` |
| H | timeline.rs | `GET /profiles/{p}/timeline?types=&from=&to=&as_of=&lang=` | an `imaging` event (read:records) is one study: `study_id`, `study_instance_uid`, `study_date` (null when the disc names none; the event then sits on its report's day, else on the day the study was recorded), `series`, `instances`, `report_document_id` (the report the import linked to it, while it is an active document the reader sees; that report is then no `document` event of its own while its study's event is in the answer) and `viewer_open` (the path to POST for a viewer link; null while Orthanc holds no study for it, or when only emergency access gives read:records). Medication event titles are localized as planned for dates after `as_of`, which defaults to the server's local day. A stopped or paused medication with no stop date has `"end": null` and `"end_unknown": true` in `spans[].segments[]`. The date filter matches that segment by its known start. A course with `"end": null` and no `end_unknown` is open. A dated end is an ISO date. |
| v1.0 sharing | shl.rs | `GET`/`POST /profiles/{p}/shl` `{categories?, days?, passcode?, label?, lang?}` ; `GET /profiles/{p}/shl/{id}/access` ; `DELETE /profiles/{p}/shl/{id}` | owner or guardian only, never break-glass (else 403 `not_sharer`); a category no link can carry (outside `SHAREABLE`, such as `read:genome` or `read:sensitive`) is 422 `literal_error`, a shareable category this creator cannot share on this profile (a lock, a narrower grant) is 403 `category_closed`, and a summary closed to them (a lock on it, or a grant without it; every link carries it) is 403 `summary_closed`; the list answers `{items, open}`, where `open` is what a new link of this caller may carry (their categories minus the profile's locks, the owner's own too, within `SHAREABLE`), so a form offers exactly what create accepts; create needs step-up and answers `{link, shlink, left_out?: {sensitive}}` once (the key exists only in the link; `left_out.sensitive` counts the sensitive records left out, and is absent unless the creator holds `read:sensitive`; the audit row never holds it); each listed link has `state` (`active`, `paused` while sharing is off, `revoked`, `expired`, `locked_out`) and `reason` (`sharing_off`; for revoked `person`, `locked`, `access_changed`, or `replaced` for an emergency card a new one replaced); a lock on a category, or a grant narrowed below it, revokes every link that carries it for good (a grant that ran out ends its links even when it is extended before any sweep); revoke deletes the file and answers the same twice; list and access are audited; a 422 never repeats a passcode, password, pin, secret or token field, on any route and in any spelling (`passCode`, `pass_code`), nor a recovery or invite code (`recovery_code`, `invite_code`, and `code` on the recovery and enroll routes) |
| v1.0 sharing | shl.rs | `POST /shl/{id}` `{recipient, passcode?}` ; `GET /shl/{id}/file/{ticket}` | public, no cookie, CORS: the SMART Health Links manifest (401 `{remainingAttempts}`; 404 while sharing is off, once revoked, expired or out of attempts, or once the creator may no longer share every category it carries (a lock or a narrower grant revokes it at once, for good); 429 with Retry-After in seconds until the hour has room) and the file (`application/jose`, for at most 1 h); the public site block also passes the ICE file route below. Each is rewritten to its canonical path |
| v1.0 emergency card | ice.rs, shl.rs | `GET /profiles/{p}/ice` ; `POST /profiles/{p}/ice` `{lang?, days?, online?, contacts?: [{name, phone}], sensitive_ids?: [uuid], left_out?: [uuid]}` ; `GET /shl/{id}/ice?recipient=…` | only the owner can list the card's records and issue cards. The GET answers `{items: [{id, kind, name, sensitive}], online}`: every current allergy, condition and medicine, with sensitive ones only when the owner may share them. Every record is on the card except the ids in `left_out` (an id no longer on the record is ignored); a sensitive record also needs its id in `sensitive_ids` (else 422 `ice_picks` when it is not available). Text too long for the QR is 422 `ice_full`. Issue requires step-up and answers 201 `{id, expires_at, pdf, png}`, with both files base64-encoded. Expiry is at 00:00 UTC. Issue replaces the active card, which ends with reason `replaced`. Cards in `/profiles/{p}/shl` have `ice: true` and `online` and use the same revoke route. The public direct GET returns the current JWE with CORS and no-store (a missing or malformed `recipient` is 400 `bad_request`, also with both headers), writes one owner notice per access, and follows the share link's expiry, lock, rate limit, and revocation rules. |
| v1.0 break-glass | break_glass.rs | `GET /profiles/{p}/break-glass` ; `PUT /profiles/{p}/break-glass/contacts/{user}` `{categories?, delay_hours?}` ; `DELETE /profiles/{p}/break-glass/contacts/{user}` ; `POST /profiles/{p}/break-glass/requests/{id}/cancel` ; `.../{id}/revoke` ; `GET /break-glass/requests/{id}` | the owner (`manage_grants`); `GET /break-glass/requests/{id}` answers `{request, profile}` for the cancel screen, and 404 `unknown` unless the caller owns the profile that holds it; `GET /profiles/{p}/break-glass` answers `{contacts, open_requests, requests, calendar_feed, defaults}`; all requested and active requests appear in `open_requests`, with up to 100 closed requests in `requests`; naming a contact needs step-up and the caller's own live calendar feed on the profile (else 409 `no_calendar_feed`); categories default to `read:summary`, `read:records`, `read:labs` and never include `read:sensitive`, `read:genome_raw` or `write:propose` (422 `literal_error`); `delay_hours` 12 to 168 (default 48); removing a contact cancels or revokes their open request; cancel takes a `requested` request, revoke an `active` one (else 409 `conflict`); neither needs step-up |
| v1.0 break-glass | break_glass.rs | `GET /break-glass` ; `POST /break-glass/requests` `{profile, reason}` | the contact: the profiles that named them, each with its last request; a request names the profile by id or slug and needs step-up, a reason of 1 to 500 characters with no NUL character (else 422), and a live calendar feed of an owner (409 `no_calendar_feed`); 404 `not_a_contact` when that profile did not name them, or does not exist; 409 `conflict` while one is open. A request is `requested`, then `active` for 14 days once `activates_at` has passed AND an owner calendar feed has served it (`owner_feed_at`; `waiting_for_calendar` says the delay passed without one), at the next REST request of anyone or the minute sweep; `cancelled`, `revoked` and `expired` end it. While active, the contact's browser session reads the profile with the request's categories joined to their own grant (role `viewer` when they hold none, `break_glass: true` on `/me`). It only reads: a write needs its scope on the contact's own grant (else 403 `break_glass`). Tokens, OAuth consents and share links never get it (403 `break_glass` on token and consent creation, 403 `not_sharer` on share links while a request is open). Exports (the IPS, the summary PDF, the next-draw PDF, a gap letter), calendar feed changes and the imaging viewer read with the contact's own grant alone: 403 `break_glass` when it lacks the scope they need (`read:summary`; `read:labs` for the next-draw PDF; `read:records` for a gap letter, a feed or the viewer); the zip export stays owner-only (403 `forbidden`). Every REST request that reads through it and answers 2xx writes one audit row `break_glass.use` and one outbox row before it answers. If either write fails, the response returns 500 without the emergency data. An ordinary-grant mutation does not record an emergency use |
| v1.0 break-glass | break_glass.rs | `GET /notifications` ; `POST /notifications/read` `{ids?}` | the caller's 200 newest notices plus every older unread notice other than a `.use` or an `ice.access`, all in newest-first order, with `unread`, `ice` (one `{profile, count, unread, last_at}` per profile whose card opens are in the list or unread, counted over all of them) and `uses`: one `{request_id, profile, contact, count, unread, last_at}` per request in the list or with unread uses, counted over all its `.use` notices; each notice names the request's `contact` (`{user_id, display_name}`), the activation and the expiry too; kinds `break_glass.request`, `.cancel`, `.activate`, `.use`, `.expire`, `.revoke`, and `ice.access`, sent to every owner of the profile, the owner who cancelled or revoked receiving theirs already read; read marks the named ones, or all |
| v0.3 prevention, v1.0 break-glass | ics.rs | `GET /ics/{token}.ics` | a feed made by an owner of the profile also carries one timed event per `requested` break-glass request (from the request to `activates_at`, with that time in UTC and the cancel link `<base>/family/break-glass/{id}`, the app's cancel screen, behind the login like every page; a `named` feed adds who asked); serving it stamps `owner_feed_at`. `POST /profiles/{p}/calendar-feeds` is 403 `break_glass` when the creator's own grant lacks `read:records` (it reaches it only through break-glass) |
| v1.0 connections | brands.rs | `POST /brands` ; `GET /brands?q=&limit=` | the US endpoint directory the connection wizard searches; an owner or guardian of the household (else 403 `forbidden`). The POST is the wizard opening: it makes the household's one `brands` source (on, weekly) and queues its first pull, answering 201 `{created: true, directory}`, and 200 `{created: false, directory}` after that; a source switched off stays off. The GET answers `{directory, results: [{name, endpoint, state, vendor}]}` and never makes the source, so `directory` is null and nothing is fetched until the first POST; a `q` outside 2 to 100 characters gives no results, every word must appear in the name, `%` and `_` are literal; `limit` 1 to 50 (default 20, else 422). `directory` is `{source_id, enabled, last_run_at, feeds: [{vendor, fetched_at, entries, stale}], stale, ready}`. `feeds` lists every vendor file (epic, healow, meditech, oracle) and, once a pull has ended, the two fixed entries (nextgen, va); a vendor file with no good copy yet has `fetched_at: null` and 0 entries. A vendor's copy is `stale` after three missed weekly pulls, and a vendor file with no copy is `stale` once a pull has ended without it. `ready` is true once a vendor file has given entries; the fixed entries alone do not make it ready. Every GET writes one audit row in its transaction (`search`, or `read` with an empty `q`; tool `connections`, the directory's source id when it exists; the query text stays out of the row); making the source writes `source.create` |
| v1.0 connections | connectors.rs | `GET /connectors/profiles` ; `GET /connectors/clients` ; `POST /connectors/clients` `{vendor, client_id, client_secret?, issuer?}` | the add wizard (slice 19); an owner or guardian of the household (else 403 `forbidden`); the POST needs a browser session. `GET /connectors/profiles` answers `{redirect_uri, vendors}`: the instance's base URL plus `/api/connectors/callback`, and every vendor of `data/connectors/connectors.yaml` in file order as `{key, name, kind, client_type, servers, directory, registration, scopes, refresh: {rotation, unused_expiry_days}, access_token_seconds, verified_live, sources}`. `GET /connectors/clients` answers `{clients: [{id, vendor, issuer, client_id, confidential, redirect_uri, created_at}]}` and never a secret. Each GET writes one read audit row. The POST saves the household's client for one vendor and server: a `confidential` vendor needs `client_secret` (422 `client_secret_missing`) and, except Blue Button, an `issuer` (422 `issuer_required`); a `public` vendor takes none (422 `client_secret_unexpected`) and serves every server of the vendor when `issuer` is left out; Blue Button's issuer is its v3 production base unless the sandbox is named (else 422 `bad_issuer`); any other issuer must be an https address of at most 2048 bytes (422 `bad_issuer`); 422 `unknown_vendor` and `bad_client_id` (1 to 200 characters, one line) and `bad_client_secret`. The secret is sealed in `secret` (purpose `connector_client_secret`). It answers 201 `{client, replaced: false}`, or 200 `{client, replaced: true}` when a client of the same vendor and issuer was there: its client id and secret are replaced and the old secret deleted. A client that connections of profiles the caller does not manage use is not replaced: 403 `client_in_use`. Each save writes one audit row `connector.client` (`vendor=<key> replaced=<bool>`), never the secret |
| v1.0 connections | connectors.rs | `DELETE /connectors/clients/{id}` | A household manager with a browser session can delete an unused client. Returns 200 `{id}` and deletes the sealed secret. The route unlinks disconnected sources and keeps their import history. It writes one `connector.client.delete` audit row per affected profile, or one household row if no source used the client. A missing client or one in another household returns 404. A source on a profile the caller cannot manage causes 403 `client_in_use`, including when that source is disconnected. An enabled source or one with stored credentials or token expiry causes 409 `connector_client_in_use`. |
| v1.0 connections | connectors.rs | `POST /connectors/{id}/reconnect` | A browser session for a manager of the source profile can request a new grant on the same connection. Returns `{authorize_url}`. A connection whose client was deleted returns 409 `connector_client_deleted`. |
| v1.0 connections | connectors.rs | `POST /connectors/{id}/hide` | A browser session for a manager of the source profile can hide a switched-off connection whose client was deleted. Returns `{id}`, records `connector.hide`, and keeps the source and its imports. An enabled source or one that still has a client returns 409 `connection_not_orphaned`. |
| v1.0 connections | inboxes.rs | `GET /inboxes/health` and `GET /inboxes/{id}/health` | In JSON, the OAuth source manager receives `has_client` and `hidden_from_connections`. The Connections screen uses these fields to control Reconnect and hide dismissed cards. |
| J | app-level | `GET /metrics` (Prometheus, outside `/api`) | |
| C | imaging_proxy.rs | `POST /profiles/{p}/imaging/studies/{uid}/open` ; `GET /ohif/t/{capability}/...` and `GET /dicom-web/t/{capability}/...` (outside `/api`) | a browser session with `read:records` only (a token gets 403 `forbidden`); returns `{viewer_url, expires_in}`, a one-hour link bound to the session, the study and its one Orthanc study (a second open of the study in the same session returns the same live link, with the seconds it has left, and a new one in its last 10 minutes unless the server is full; one session holds at most 50 links); 403 `study_not_bound` unless Orthanc holds exactly that one study under the UID (503 `study_rebuilding` while Orthanc holds none and an `imaging.rebuild` of the profile is queued or running); 403 `study_closed` for a study of a profile whose key a delete shredded (a restore of an older backup brought its rows back); 403 `break_glass` when `read:records` comes only from an open break-glass request (the viewer reads without it); one `imaging.open` audit row per study per session; design in docs/design/architecture.md "Imaging viewer and DICOMweb proxy" |
| C | imaging.rs | `POST /imaging/import` multipart `profile`, `files[]` (one zip, or a CD folder's files, at most 20,000) | Repeating `profile` or sending a file before it returns 400 `bad_request`. The app checks the `import` action on the profile before spooling files. 503 `imaging_off` without Orthanc; 413 `too_many_files` (a folder of more than 20,000 files, or a zip of more than 100,000 entries); 422 `invalid_zip`; 409 `upload_lost` when the stored zip was removed before the upload was recorded (the release of an earlier removed upload of the same bytes); returns `{import_id, duplicate, job_id, files}`: the upload is stored as one zip of the profile, and the `import.dicom` job sends its studies to Orthanc (follow it with `GET /jobs?ids=`; its file name, result, and last error need `read:records`). Job reads that expose those details write one audit event per request. A study held for an identity, text encoding or UID issue waits as an `imaging_study` review item, shown only with `read:records` (a break-glass request may show it; accepting or dismissing it needs `read:records` on the caller's own grant, else 403 `break_glass`) (`payload.reason` `identity_mismatch`, `second_patient` or `unsupported_charset`, which a person may accept, or `other_profile`, `uid_conflict` and `identity_conflict`, which a person may dismiss); the same zip reuses the import. The job rejects a disc that contains a deflated DICOM data set or different files with the same SOP Instance UID. An approved study with an unreadable PatientID uses Orthanc study membership to verify its SOPs. A replay skips sending files when the recorded study already holds every uploaded SOP. The job files each PDF report once, from the instance Orthanc retained. Otherwise the job sends the files and Orthanc deduplicates them. The job counts Orthanc submissions in `submitted_files`, rejected files in `refused_files`, and distinct retained instances in `instances` for newly imported studies. The clinical record uses the actual Orthanc series and instance counts. A study Orthanc refuses entirely is counted as refused with no review item. A StudyInstanceUID is on one record in the whole install: the same study offered to a profile of another household also waits as `other_profile`, which names no holder. `DELETE /imaging/imports/{id}` removes an upload none of whose studies is on the record (an upload to the wrong profile), with its open held studies (dismissed) and, by job, its zip; it needs the `import` action and `read:records` on the caller's own grant (403 `forbidden`, 403 `break_glass`), 404 `not_found` for an upload the caller cannot see, 409 `upload_recorded` when a study of it is on the record (for an upload from before 1.0's upload links, while its profile has any recorded study, until the hourly sweep links it), 409 `upload_importing` while its import is queued or running, 409 `upload_changed` when a new held study of it appeared while the removal waited (look at the held studies, then try again); returns `{import_id, removed, dismissed}`. Rejecting or dismissing the last held study of such an upload removes it the same way and adds `upload_removed: true` to that answer (while its import runs, the upload goes when that import ends, or at the latest at the next hourly sweep); a held study of a removed upload refuses Accept with 409 `upload_removed`. A `job_failed` item of an `import.dicom` job shows only with `read:records` |

Sensitive lab rows require both `read:labs` and `read:sensitive` from the same permission source.
An emergency request cannot carry `read:sensitive`, so both scopes must come from the grant.

The TypeScript shapes for every route are in `ui/src/lib/api/types.ts`; the client functions are in
`ui/src/lib/api/{core,health,manage}.ts`. A server change that alters a response shape updates the type in
the same PR.

### Agent session report

`GET /api/mcp/session-report` returns `{enabled, sessions}` for the household owner. `sessions`
contains up to 50 sessions, ordered by last call, newest first. Each has `started_at`, `ended_at`,
and `tools`. A tool row contains `tool`, `calls`, `not_assessed_calls`, `not_assessed_n`,
`budget_cuts`, `denied`, `errors`, and `arg_bytes`. The two assessment counts are calls
with at least one unassessed item and the total number of those items. `budget_cuts` counts answers
cut to fit the token budget; a call refused because a daily limit ran out counts as `denied`.
`arg_bytes` sums the UTF-8 byte lengths of the compact JSON argument objects. A session is an estimate. It groups recorded
calls from the same token until a gap of at least 30 minutes or an unrecorded call.

`PUT /api/mcp/session-report/consent` takes and returns `{enabled: boolean}`. Turning collection
on needs a fresh step-up (403 `step_up_required`); turning it off does not. Each change writes
a `consent_change` audit event. The `mcp_session_report` household setting defaults to off.
When off, the report contains an empty `sessions` array and new MCP calls leave both measurement
columns null. Turning collection off keeps earlier counts in the append-only audit log. Consent
applies to tokens owned by household members. The report reads only the rows `GET /audit` shows the
owner: calls by the owner's own tokens and calls on profiles the owner manages. Another member's
calls on other profiles, or on no profile, stay out. Recorded tool calls keep the client label (the
token's label) and the argument summary, limited to the keys the tool's schema names, and omit the
user agent. The report returns counts, tool identifiers, and time ranges.

## 7. Migrations

Plain numbered SQL in `migrations/NNNN_name.sql` (embedded in the binary), applied in number order,
forward-only, each file once, its checksum recorded in `schema_migrations`. An edited applied file or
an applied version the code does not know stops startup. Each lane numbers inside its range so two lanes
never collide:

| Range | Owner |
|---|---|
| 0001-0099 | foundation (0001_foundation.sql: the whole v0.1 schema) |
| 0100-0149 | A |
| 0150-0199 | B |
| 0200-0299 | C |
| 0300-0399 | D |
| 0400-0499 | E |
| 0500-0599 | F |
| 0600-0699 | G |
| 0700-0799 | J |
| 1000-1079 | v0.2 Inboxes: foundation 1000-1009, then lanes A-G in steps of ten (server/RUST-CONTRACTS.md 10.3) |
| 1100-1109 | v0.3 Insight (0.4.0), records: medication fields, decisions and labels |
| 1110-1119 | v0.3 Insight (0.4.0), family: relatives, links and sharing consent |
| 1120-1129 | v0.3 Insight (0.4.0), genome: ClinVar snapshots and genome events |
| 1130-1139 | v0.3 Insight (0.4.0), prevention: decisions, answers and calendar feeds |
| 1200-1209 | v1.0 Connected, foundation: every v1.0 kind, purpose and channel, connector clients and state (1200) |
| 1210-1219 | v1.0 Connected, records: SMART, Blue Button, C-CDA, SHL and SHC receive, GEDCOM |
| 1220-1229 | v1.0 Connected, wearables: Open Wearables, Dexcom, vendor scores, sync gaps |
| 1230-1239 | v1.0 Connected, imaging |
| 1240-1249 | v1.0 Connected, keys: per-profile data keys and crypto-shredding |
| 1250-1259 | v1.0 Connected, audit: hash chain and session-report columns |
| 1260-1269 | v1.0 Connected, break-glass: contacts, requests and the in-app outbox (1260) |
| 1270-1279 | v1.0 Connected, sharing: SMART Health Links and the ICE card |
| 1280-1289 | v1.0 Connected, ops: languages, partitions and other operations |
| 1290-1299 | v1.0 Connected, after 1280: per-profile and pending-item data keys (1290, 1291), CGM CSV exports as wearables documents (1292), the Open Wearables user bound to a profile (1298) |

H and I have no migrations. Every new phase numbers after the highest shipped file: the migrator applies
missing files in number order, so a lower number would run before files it depends on. Inside a phase,
a file depends only on files with lower numbers, and two files never share a number (the migrator
refuses to start). Prefer using the 0001 tables; add columns only when the design needs them.

Some CHECK constraints list allowed values: `source.kind`, `secret.purpose`, `auth_challenge.purpose`,
`document_source.channel`, `src.kind`, `review_item.kind` and `document.doc_type`. A migration re-creates such a CHECK with
the full union of every value shipped so far. A list with only one lane's values silently drops the
values of the other lanes. From 1200 on, each of these lists has a Rust constant, and
`server/crates/ownhealth/tests/check_mirror.rs` fails when a CHECK and its constant differ.
The migrator applies every missing file in number order. On a fresh database or a release upgrade
the highest-numbered re-creation runs last and wins. A dev database that already ran a higher file
applies a lower file that merged late last, so that file wins there. In v1.0 1200 changes the first
six lists, and 1221 adds `wearables` to `document.doc_type`. A later value goes into a new file numbered above every file that re-creates that CHECK,
and `check_mirror.rs` is the gate.

Lifecycle rule for every clinical table: only `status`, `status_reason` and `superseded_at` change after
insert (a trigger enforces it), and `audit_event` is append-only.

## 8. MCP tools

The server is `ownhealth_mcp::router(rt)` (rmcp), streamable HTTP at `/mcp`, stateless, JSON
responses; protocol 2026-07-28 with 2025-11-25 accepted. Full schemas and examples: `docs/design/mcp.md` section 5; the table below is the contract
summary every lane builds against.

| Tool | Scope | Input (beyond `profile`) | Output `data` | Budget | Backed by |
|---|---|---|---|---|---|
| `list_profiles` | `read:summary` on each returned profile | `limit?` (1 to 100, default 25), `cursor?`. No profile parameter. | `profiles[]` with `profile, relationship, label?, age_band?, deceased?, freshness?, src`. The label is wrapped text in full mode. | 4k | effective profile grants and profile identity citations |
| `get_health_status` | `read:summary` (+ domain scopes widen sections) | `as_of` | `rules_version`, `state_hash`, `flags[]`, `medications[]`, `supplements[]`, `active_conditions[]`, `never_measured[]`, `stale[]`, `pending[]`, `corrections[]`, `notes[]`, `data_freshness{}` | < 2 KB | E `build_state` + `render` |
| `search_observations` | `read:labs` / `read:vitals` / `read:wearables` by category | `query` or `loinc`, `category`, `from`, `to`, `flagged_only`, `group_by`, `detail`, `cursor`, `as_of` | `results[]` `{name, code, value, unit, canonical, range, flag, date, lab, draw_id, src}`, `resolved` | 4k, max 15k | core `list_observations`, A |
| `get_trend` | as above | `code`, `window` (`P\d+[DMY]`/`all`), `resolution`, `as_of` | `name, codes, canonical_unit, resolution, coverage_pct, points[], stats, annotations[]` | 2k, max 6k | A, C rollups |
| `get_genome_findings` | `read:genome` (+ `read:sensitive` and the agents switch for sensitive) | `category`, `gene`, `min_evidence`, `detail`, `cursor`, `as_of` | `assay`, `findings[]` (each with `call_state`, and `clinvar_now` `{class, stars, release}` once a ClinVar release on or before `as_of` was compared, behind the same gate as the record's event) ; `not_assessed[]` ; `db_versions` | 4k, max 15k | D `list_findings` |
| `lookup_variant` | `read:genome_raw` | one of `rsid`, `hgvs`, `region`; `cursor` | `query`, `variant`, `calls[]` (`call_state` always), `annotations`, `cited_by_findings`; `quota` | ~500 per position | D `lookup_variant` |
| `check_drug` | any of `read:genome`, `read:records`, `read:labs` (missing parts in `withheld.by_scope`) | `drug` | `drug`, `pgx[]`, `phenoconversion[]`, `current_medications_relevant[]`, `relevant_labs[]`, `guidance[]`, `not_assessed[]` | 2k, max 4k | E `check_drug`, D `pgx_for_drug` |
| `get_source` | scope of the underlying fact; text needs `read:documents_text` and the scope of the document itself (`read:records` for an untyped one) | `src_id`, `include_text` | `src_id, status, document, location, printed, derived, extraction, crop_url, text` | 800, 4k with text | core `resolve_src`, B `page_words` |
| `propose` | `write:propose` + read on the profile | `kind` (`observations`, `note`, `finding_status`, `medication`), `payload`, `based_on[]` | `proposal_id, status: queued_for_review, kind, rows[]/..., review_url` | 1k | core `create_item` (kind `agent_proposal`), A, B `ground_value` |
| `propose_change` | `write:propose`, the record category, and the role action on its own grant | `request_id, record_kind, op, target?, reason?, fields?, based_on?` | `status: queued_for_review, record_kind, op, checks, proposal_id, review_url` | 4k | typed review items and the domain writer |

Rules every tool follows (mcp.md 3, 9):

- Envelope fields: `profile, as_of, generated_at, lang, identity_mode, data, evidence, limitations,
  not_assessed, withheld{sensitive, by_scope, minor_rule, vendor_terms?}, db_versions, next_cursor,
  budget{tokens_est, truncated}, notice`, plus a compact markdown text block with the same facts.
  `withheld.vendor_terms` (`search_observations`, `get_trend`) counts the wearable days held by a
  provider that `data/connectors/providers.yaml` withholds. The field is absent when no days were
  withheld for vendor terms. An empty `search_observations` result means not measured in the requested
  window only if `withheld.vendor_terms` is absent.
- `tools/list` shows only tools whose scope the token holds. Every tool has `openWorldHint: false` and `idempotentHint: true`. Reads have
  `readOnlyHint: true`.
- Every fact carries `src`. Ids are stable and resolve through `get_source`.
- Free text is `{"trust": "untrusted_text", "origin": <pdf_text_layer|ocr|email_subject|fhir_note|
  agent_note|person_note>, "text": ...}` via `core::text::untrusted`.
- Tool errors are `isError: true` with `code`, `message`, `fix` (`profile_not_granted`, `scope_missing`,
  `rate_limited`, `egress_budget_exhausted`, `genome_lookup_cap`, `propose_cap`, `bad_input`).
- Limits per token (mcp.md 9.4): 60 calls/min burst 20; 2 000 facts and 2 MB per day; 200 lookups per
  day; 50 proposals per day, 200 rows per call. Counters live in Postgres.
- Every call writes one `audit_event` (`via = "mcp"`, `tool`, codes and ids only, free-text args
  hashed with `hash_arg`).
- `propose` never auto-accepts; failed rows are queued and marked, never dropped.

Resources (`cacheScope: private`, audited like tools): `ownhealth://profiles`,
`ownhealth://profile/{id}/status`, `ownhealth://profile/{id}/status.md`, `ownhealth://source/{src_id}`,
`ownhealth://rules/{version}`, `ownhealth://profile/{id}/access-log` (owner or guardian).
Prompts: `prepare-doctor-visit`, `check-before-new-drug`, `what-to-measure-next`.

## 9. UI

`docs/mockup/index.html` is the visual spec: the palette, type, cards, chips, sparklines, layout and
copy are ported into `ui/src/lib/styles/app.css` and the shared components. Pages use those classes and
components; a page that needs a new shared look adds it to a component, not a one-off style.

- Shared components (`#lib/components`): `Card`, `StatusChip` (status from the API, never computed),
  `PhaseChip`, `SourceChip` (every value shows its src id and opens `GET /sources/{id}`), `Sparkline`,
  `TrendChart` (hand-written SVG), `PageHeader`, `StubPage`.
- i18n: `t(key)` from `#lib/i18n/index.svelte`, es and en, every key in both (`_esComplete` check).
- State: `app.profile` (current slug) from `#lib/state/app.svelte`; pages read it and refetch.
- Imports use `#lib/...` (SvelteKit 3 subpath imports, `package.json` `imports`).
- `pnpm run check` (svelte-check, warnings fail) and `pnpm build` (into `server/static`)
  must pass.

### Profile and household capabilities

Profile summaries include `ordinary_scopes` (excluding emergency access), `can_import`, `can_manage_feeds` (ordinary records access),
`can_enable_sensitive` and `locks_exempt`. A household also supplies `can_set_majority`,
`majority_min`, `majority_max`, `founder`, `allowed_locks` and `role_defaults`.
Each household profile includes `handover_at_majority`. Each grant has `active` and
`effective_categories` as of the read. The original categories and expiry remain available for review.
Relative creation accepts only guardian. Identity changes can include a non-founder
`relationship`. Correcting the label preserves the existing handover decision.

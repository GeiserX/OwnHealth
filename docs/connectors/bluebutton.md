# CMS Blue Button 2.0

**MCP policy:** records. What the person accepts from the import joins their record, which MCP reads.

## What the connector does

The Blue Button connector reads a Medicare beneficiary's Part A, B and D claims from CMS's Blue
Button v3 API. The household registers its own app at CMS as a confidential client. The sandbox is
self-serve. Production needs CMS's review.

- **Registration.** The `bluebutton` entry of `data/connectors/connectors.yaml` gives the sandbox
  and production servers and the scopes to tick: `launch/patient` and read and search of Patient,
  Coverage and ExplanationOfBenefit. A refresh token is single-use: once sent, it is spent even when
  no answer comes back. No real Medicare account has connected with these steps yet
  (`verified_live: false`).
- **Sign-in and tokens** use the shared OAuth core (`server/crates/ownhealth-core/src/connector_oauth.rs`).
- **The pull.** The grant names one Patient, whose details must match the profile. Coverage and
  ExplanationOfBenefit are kept as FHIR in one sealed collection and go to the grouped import review,
  where the person accepts or rejects them (`server/crates/ownhealth-ingest-structured/src/bluebutton.rs`).
  The connector never writes to CMS.
- **Missing visit reports (optional).** A claim shows that a visit took place. A switch on the
  connection's card lists each visit that has a claim but no visit or report on file, on the Due list
  and among the document gaps. It is off until a person who manages the profile turns it on.

## Visits that only a claim shows

The rule is in `server/crates/ownhealth-rules/src/claims.rs`. It stores nothing and creates no record.
A prompt shows a day, the provider's name when the claim has one, and a link to the right to ask for a
copy. It never shows a diagnosis, a procedure or an amount.

- **What counts.** Active, processed institutional, professional, dental and vision claims. Pharmacy
  and equipment claims are not visits, and neither is a claim that only an independent laboratory
  billed. Denied, cancelled, replaced and reversed claims give no prompt.
- **One visit, one prompt.** Claims for one service are joined. All visits that start on one day share
  one prompt, so a new pull keeps a decision to snooze or dismiss it.
- **What clears it.** A visit on those days, or a document dated from then to 30 days later.
  Providers are compared when both sides name one. When the claim or the document names no provider,
  the document clears the prompt only when it is dated on the days of the visit. The prompt waits
  until those 30 days are over. A claim has the local day, and a record has an instant with no time
  zone. So a record counts on each day that the instant can have between UTC-12 and UTC+14.
- **Which pull counts.** The newest one that holds the whole answer of the claim search. When that
  search fails, the pull before it still counts. After at least one answered page, a pull that stops at
  the connector's byte limit for the whole run, or at its limit of pages, counts as the whole answer,
  because the next pull would stop there too. A single page that is over the limit for one page (16 MiB)
  counts as a failed search. When less than 16 MiB is left for the run, the connector reads a page only
  up to that rest. A page that does not fit then counts as the limit for the whole run, also when it is
  over the limit for one page. An answer without claims
  clears the prompts. A pull made before this version has no such mark, so the prompts start with
  the next pull.
- **Who sees it.** Only a reader who may open the file of the pull, which needs `read:records` and
  `read:sensitive`. Other readers get the same answer as without the switch. When the file cannot be
  read, the Due list and the gaps say that this check was not possible, and only to a reader who may
  open the file. The dashboard, the calendar feed, the summary and the MCP tools do not show these
  prompts.
- **What it costs.** The claims exist only in the sealed file, so each read of the Due list or the gaps
  decrypts and reads the newest pull again. The server reads one such file at a time and holds no
  database connection meanwhile. So one large file delays the document gaps and the Due list of the
  others who turned the prompts on. A profile with the switch off costs an access check and one query.

## The vendor's terms

The Blue Button API Terms of Service (current version v3, published 11/1/2022) let an app disclose a
beneficiary's data only with that person's consent:

> You further acknowledge that when records regarding an individual are obtained through a Blue Button API, you may not disclose any information or data regarding the individual to any other individuals or third parties without specific, explicit consent from the individual or his or her authorized representative.

Source: <https://bluebutton.cms.gov/terms/>

Fetched: 2026-11-25 (plain HTTP)

Credentials stay out of open source code. OwnHealth ships none: each household enters its own client
id and secret in the wizard.

> Developer credentials (such as passwords, keys, tokens, and client IDs) issued to you by CMS are intended to be used only by you and to identify any software which you are using with the Blue Button APIs. You agree to keep your developer credentials confidential and make reasonable efforts to prevent and discourage other persons or entities from accessing or using your developer credentials. Developer credentials may not be embedded in open source projects.

Source: <https://bluebutton.cms.gov/terms/>

Fetched: 2026-11-25 (plain HTTP)

Every app must show a notice:

> All services that utilize or access the Blue Button APIs or content, data, documentation, code, and related materials associated with the Blue Button APIs must display the following notice prominently within the application:
>
> “This product uses the Blue Button APIs but is not endorsed or certified by the Centers for Medicare & Medicaid Services or the U.S. Department of Health and Human Services.”

Source: <https://bluebutton.cms.gov/terms/>

Fetched: 2026-11-25 (plain HTTP)

OwnHealth does not show this notice in the app yet. It is an open item for the Blue Button
connection screens.

## AI and machine learning

The terms do not mention AI or machine learning. Our reading: an agent that the beneficiary connects
to their own instance gets the data with the beneficiary's explicit consent, which the first clause
allows.

# Shared ancestors from imported files

Status: design. Manual sharing is available today. Imported family history stays on the importing profile. This design lets a file contribute to a shared ancestor.

A shared ancestor is a deceased relative that several profiles in one household can see and edit, such as a grandmother that two siblings share. Files contribute through this flow.

- A FamilyMemberHistory resource arrives from a FHIR file, a SMART Health Card or Link, or a C-CDA document.
- After review, it feeds the shared ancestor that the family sees.
- People can move the file to another profile, retract it, upload it again and correct the facts by hand.

Files and people add immutable inputs. One pure function derives the current facts. A SQL view derives link visibility from the same eligible publications. A file event changes which inputs are eligible.

All names in this document are invented. Ana, Bruno and Carla are profiles in one household. Rosa Vidal is their deceased grandmother.

## 1. The problem

An earlier design that stored the current facts had these failure modes.

| Bug class | One concrete case |
|---|---|
| Duplicate current relatives | Card file B corrected Rosa through Ana's link, and a reviewer approved the correction. A replay of B's second card alone then created a second Rosa on Ana's profile, because the lookup did not find B's receipt. |
| Stale facts after retraction | File A created Ana's link to Rosa. File B changed Rosa's death year from 1987 to 1988, and a reviewer approved it. Ana retracted B. A still kept the link, which is correct, but the family view still showed 1988, because the current-revision pointer was never recomputed. |
| Wrong correction target | One signer issued two cards with no Patient identifier, and both reused the resource id `FamilyMemberHistory/1`. They became two versions of one relative. Approving the second card wrote its facts onto the first card's relative. |
| Lost manual edits | File A sat on Bruno's link to Rosa. Bruno edited Rosa's note while a move of A waited for review. Approving the move with no edits wrote A's full facts again and replaced Bruno's note. |
| Issuer confusion in one file | A file held two cards from two issuers. Each card overwrote the document's issuer flag. A held correction from the first card was approved after the second card ran, so it recorded the second issuer. A fresh card from the first issuer then opened a second correction. |
| Moves and retractions against links | File A created Ana's link and file B corrected Rosa through it. Retracting A withdrew the link, because A was the link's source, while B was still active. In another case, deleting Carla's profile after A had moved from Carla to Ana erased the receipt's source, and the next import of A created a second Rosa. |
| Access through a comparison | Approval compared a copy with a receipt from a sensitive file outside the approver's access. |

## 2. Invariants

Every operation must keep all of these true after it commits.

1. **One link.** A profile has at most one visible link to an ancestor. A source stream on a profile names at most one ancestor.
2. **Support.** Every imported value that a profile shows comes from an accepted observation on an open placement of an active file. The file must sit on the profile of that placement.
3. **Link visibility.** A current file endpoint is visible while an eligible publication on that profile names that ancestor. A manual endpoint stays visible until it is unlinked. Both require the caller's access.
4. **Authored values win.** A value that a person set or cleared on one field stays through every file event, until a person changes or releases it. A field that no person touched keeps the provenance of its file.
5. **Frozen provenance.** We capture the source identity, the received bytes and the entry locator when the file arrives. Nothing rewrites them later. No reader takes identity from a mutable place, such as a document flag or a link's source.
6. **Idempotence.** Replaying the same observation on the same placement adds no publication or review item. A new receipt of a known version keeps its first acceptance rank. A newly issued version can restore earlier content. Automatic publication to an existing ancestor requires the rules in section 5.7.
7. **File events change eligibility.** Move, retract, re-upload and profile deletion change placements and document rows. A new placement can receive publications. The resolver derives the facts and the views derive visibility.
8. **Approval against live state.** Approval checks the placement, binding, approver's rights and inputs in the write transaction. A stale placement closes the item without publishing. Other changes require a fresh decision. Approval for an existing target cannot create another ancestor.
9. **One access rule.** Access checks, exports and MCP reads use the same eligible inputs as the family view. A comparison or an approval reads only files that the actor can open. A visible shared fact gives no access to its file.
10. **Determinism.** The current facts depend only on the inputs. Row order, arrival order of equal inputs and the clock do not change them.

## 3. Stored snapshots

The earlier design pointed `family_ancestor.revision_id` at a JSONB copy of the facts. Import, approval, move settlement, manual edit and promotion all advanced that pointer. Each path had to decide which facts survived and where they came from.

- Provenance lived in places that change. The issuer came from `document.flags.fhir_issuer`, which each card overwrites. Matching followed the link's original source, which a move or a profile deletion changes. Receipt columns on revisions (`received_src_id`, `received_member_id`) were updated in place when a move settled.
- Two separate pieces of code decided link survival and fact selection. `retract_document_members` decided which links stay. The revision pointer decided which facts show. They disagreed after a retraction (invariants 2 and 3).
- Review items froze `supersedes` and `supersedes_ancestor_revision` ids at queue time. Approval mixed those ids with a live lookup (invariant 8).

Each fix added a special case to one path (`received_from_file`, `rehome_moved_receipts`, `merge_moved_facts`). Every other path could still break the same invariant.

## 4. Decisions

Each row gives the question, the choice and the reason.

| # | Question | Decision | Why |
|---|---|---|---|
| D1 | Primitive | Immutable observations, explicit authored changes, one pure resolver | It is the only option in which no code path writes current facts, so no code path can leave them stale. Master data management systems call it a golden record built by survivorship rules from source cross-references, with steward overrides. |
| D2 | How a file's location is recorded | A placement row for each stay of a file on a profile, with a generation number. Not a state column on observations. | A state column is a mutable row that move code must update across many rows, which is the bug class itself. A new generation also stops an old approval from coming back when a file returns to a profile. |
| D3 | Stored projection or resolve on read | Resolve on read. If measurements require it, add a cache keyed by an input digest. | A stored projection needs every write path to remember to rebuild it. A cache keyed by the digest of its inputs can never be served stale. |
| D4 | Source identity | A stream is a namespace (verified SMART signer, connector server, FHIR server base, C-CDA root OID), plus a Patient identity, plus the full resource type and id, in typed columns. If any part is missing, the observation stands alone. | Without a Patient identity, two relatives from one issuer can reuse a resource id. |
| D5 | Disagreement between sources | Inside one stream, the eligible version with the highest first acceptance rank wins. A person can choose a support at review. If that support disappears and the remaining sources disagree, the earliest accepted value shows with a conflict. | Sources can disagree. Accepting a file later does not settle a disagreement between sources. |
| D6 | Scope of a binding | One binding for each profile and stream | The Patient identity belongs to one descendant. A stream on Ana's profile must never route data onto Bruno's link. |
| D7 | Local or shared | Local by default, as in v1.0.4. Shared when the profile binds the stream to an ancestor, when the resource carries the OwnHealth shared-ancestor tag, or when a person adopts the relative. "Keep local" is a recorded decision. | A household that does not share sees no change. Sharing an existing relative is one explicit act. |
| D8 | The OwnHealth export tag | The tag code proposes a target. A tagged observation can publish automatically to an existing target if its facts match the target and publication preserves the resolved facts. An unmatched tag creates a new ancestor. | Anyone can write a tag. A tag alone cannot change the facts of an existing ancestor. |
| D9 | Sensitivity | SQL combines the sensitivity of eligible observations, their documents, and authored additions. | The file can contain sensitive material outside family history. The access view and resolver use the same inputs. |
| D10 | Review items | The payload holds the observation, the placement generation, a suggested ancestor and the digest seen. It holds no `supersedes` id. | Approval re-derives its target from live inputs, so a target that went stale cannot be written. |
| D11 | Concurrency check for edits | The input digest replaces the revision-id check. | The digest covers the inputs that can change the resolver's output. |
| D12 | C-CDA | Map the Family History Organizer to FamilyMemberHistory before intake. The namespace is the organizer id's root OID. | The converter reads no family history today. C-CDA is not signed, so it gets the same trust as an uploaded FHIR file. |
| D13 | Blue Button | No work | The CMS feed has Patient, Coverage and ExplanationOfBenefit and no FamilyMemberHistory. |
| D14 | SMART Health Card move guard | Allow moving an SHC only when its sole contribution is shared family data. Refuse any SHC that added local relatives, added clinical records (including cards with records and no relatives, which main moved and silently lost), or has relatives or other items still waiting for review (only shared-relative link, change, conflict and adopt items may be open): retract it and import it on the right profile. | Shared family observations are stored on the card and reroute without replay; `import.pdf` does not replay signed SHC bundles, so non-family records and open items would be lost. |
| D15 | Delivery | Six stages, about seven to eight weeks of one engineer, and each stage ships on its own | See section 12. |
| D16 | As-of reads | Use a household history version captured in a committed read snapshot. | An operation can start before a cutoff and commit after it. |

## 5. Design

### 5.1 Inputs and outputs

```mermaid
flowchart LR
  F[File arrives] --> O[(family_source_observation<br/>frozen at receipt)]
  O --> R{Route}
  R -->|local| L[v1.0.4 family_member path]
  R -->|shared| RV[Review or automatic accept]
  RV --> P[(family_publication<br/>observation x placement x ancestor)]
  M[Move / retract / re-upload / delete] --> PL[(family_document_placement)]
  H[Person edits] --> A[(family_authored_change)]
  P & PL --> E[[family_eligible_publication view]]
  E & A --> RES[resolve]
  RES --> V[Family view, export, MCP]
  E --> LV[[family_link_visible view]]
```

Observations, publications and authored changes freeze their content at write time. Section 5.2 allows specific foreign-key updates to attribution metadata. A placement records when a document enters and leaves an active assignment. The resolver and views derive the facts, provenance, conflicts and link visibility on read.

### 5.2 Schema

The SQL below shows the final schema. Section 8 gives the order for the numbered migration after the manual sharing tables.

```sql
-- Composite keys, so that child rows can prove they belong to one household.
alter table family_ancestor add unique (id, household_id);
alter table profile add unique (id, household_id);
alter table document add unique (id, household_id);

-- The last committed version of the household's retained family history.
create table family_history_head (
  household_id uuid primary key references household on delete cascade,
  version      bigint not null default 0 check (version >= 0)
);
alter table family_ancestor add column created_in bigint not null check (created_in >= 0);

-- When the manual revision writers stopped (section 8). A timestamp read before it reads the
-- retained revisions.
create table family_history_cutover (
  only_row boolean primary key default true check (only_row),
  at       timestamptz not null
);

-- 1. Each interval when a document was active on a profile.
create table family_document_placement (
  document_id  uuid not null,
  generation   int  not null check (generation > 0),
  household_id uuid not null,
  profile_id   uuid not null,
  opened_at    timestamptz not null,
  opened_in    bigint not null check (opened_in > 0),
  opened_by    uuid references app_user on delete set null,
  closed_at    timestamptz,
  closed_in    bigint,
  close_reason text check (close_reason in ('moved', 'retracted')),
  primary key (document_id, generation),
  unique (document_id, generation, profile_id),
  foreign key (document_id, household_id) references document (id, household_id) on delete cascade,
  foreign key (profile_id, household_id) references profile (id, household_id) on delete cascade,
  check ((closed_at is null) = (close_reason is null)),
  check ((closed_in is null) = (close_reason is null)),
  check (closed_in is null or opened_in <= closed_in)
);
create unique index family_document_placement_open
  on family_document_placement (document_id) where closed_in is null;
create index on family_document_placement (profile_id) where closed_in is null;

-- 2. What a file said, frozen at receipt. Every FamilyMemberHistory receipt is stored here,
--    on the local route too, so that adoption and moves never need a replay.
create table family_source_observation (
  id              uuid primary key default gen_random_uuid(),
  household_id    uuid not null,
  document_id     uuid not null,
  entry_locator   text not null,      -- 'card/0/entry/3', 'bundle/entry/7', 'ccda/organizer/2'
  received_at     timestamptz not null default now(),
  ns_kind         text check (ns_kind in ('shc_signer', 'connector', 'fhir_base', 'ccda_root')),
  ns              text,               -- verified iss, connector base URL, fullUrl base, root OID
  patient         text,               -- 'system|value' of the Patient identity in that namespace
  resource        text,               -- full 'FamilyMemberHistory/<id>', never split on '/'
  source_version  text check (source_version <> ''), -- FHIR meta.versionId for a stream
  standalone_id   uuid,                -- shared only by copies of this observation
  content_sha256  bytea not null,      -- canonical resource content
  version_key     bytea not null check (octet_length(version_key) = 32),
  received        jsonb not null,
  facts           jsonb not null,     -- typed AncestorFacts
  relationship    text not null,      -- the role code relative to the file's patient
  deceased        boolean not null,   -- only a deceased tagged relative takes the shared route
  tagged_ancestor text,               -- code of the urn:ownhealth:shared-ancestor tag, a proposal only
  file_patient    boolean not null default false, -- its Patient is the one the file is about: a
                                      -- person's placement of the file vouches for it, on a move too
  unique (document_id, entry_locator),
  unique (id, document_id),
  foreign key (document_id, household_id) references document (id, household_id) on delete cascade,
  check (num_nulls(ns_kind, ns, patient, resource) in (0, 4)),
  check ((standalone_id is null) = (ns is not null)),
  check (source_version is null or ns is not null)
);
create index family_source_observation_stream
  on family_source_observation (household_id, ns_kind, ns, patient, resource, version_key)
  where ns is not null;

-- 3. Which ancestor a stream means on one profile. ancestor_id null means "keep local".
create table family_source_binding (
  id           uuid primary key default gen_random_uuid(),
  household_id uuid not null,
  profile_id   uuid not null,
  ns_kind      text not null,
  ns           text not null,
  patient      text not null,
  resource     text not null,
  ancestor_id  uuid,
  bound_by     uuid references app_user on delete set null,
  bound_at     timestamptz not null default now(),
  retired_at   timestamptz,
  foreign key (profile_id, household_id) references profile (id, household_id) on delete cascade,
  foreign key (ancestor_id, household_id) references family_ancestor (id, household_id) on delete cascade
);
create unique index family_source_binding_open
  on family_source_binding (profile_id, ns_kind, ns, patient, resource) where retired_at is null;

-- 4. The first acceptance rank of a version in a household.
create table family_accepted_version (
  household_id uuid not null references household on delete cascade,
  version_key  bytea not null check (octet_length(version_key) = 32),
  version_rank bigint generated always as identity unique,
  primary key (household_id, version_key)
);

-- 5. An acceptance: this observation, on this stay of its file, feeds this ancestor.
create table family_publication (
  id             uuid primary key default gen_random_uuid(),
  seq            bigint generated always as identity unique,
  household_id   uuid not null,
  observation_id uuid not null,
  document_id    uuid not null,
  generation     int not null,
  profile_id     uuid not null,
  ancestor_id    uuid not null,
  version_key    bytea not null,
  src_id         text not null references src on delete cascade, -- the file citation of this acceptance
  accepted_by    uuid references app_user on delete set null,   -- account, if retained
  accepted_at    timestamptz not null,
  accepted_in    bigint not null check (accepted_in > 0),
  review_item_id uuid references review_item on delete set null,
  unique (observation_id, generation),
  foreign key (observation_id, document_id)
    references family_source_observation (id, document_id) on delete cascade,
  foreign key (document_id, generation, profile_id)
    references family_document_placement (document_id, generation, profile_id) on delete cascade,
  foreign key (document_id, household_id) references document (id, household_id) on delete cascade,
  foreign key (household_id, version_key) references family_accepted_version (household_id, version_key),
  foreign key (ancestor_id, household_id) references family_ancestor (id, household_id) on delete cascade
);
create index on family_publication (ancestor_id);
create index on family_publication (profile_id, ancestor_id);

-- 6. What a person said about one field of an ancestor. One row for each field operation.
create table family_authored_change (
  seq            bigint generated always as identity primary key,
  ancestor_id    uuid not null references family_ancestor on delete cascade,
  change_set     uuid not null,            -- one save or one approval
  actor_id       uuid references app_user on delete set null,
  recorded_at    timestamptz not null,
  recorded_in    bigint not null check (recorded_in >= 0),
  reason         text,
  src_id         text references src on delete set null,
  source_member_id uuid references family_member on delete set null,
  review_item_id uuid references review_item on delete set null,
  unit           text not null check (unit ~ '^(display_name|sex_at_birth|born|born_place|death|death_place|notes|sensitivity|condition:.+)$'),
  op             text not null check (op in ('set', 'clear', 'release', 'choose')),
  value          jsonb,
  chosen         jsonb,                    -- {"stream": [kind, ns, patient, resource]} or {"standalone": id}
  check ((op = 'set') = (value is not null)),
  check ((op = 'choose') = (chosen is not null)),
  check (unit <> 'sensitivity' or (op = 'set' and jsonb_array_length(value) > 0))
);
create index on family_authored_change (ancestor_id, seq);

-- 7. The profile's endpoint stays the existing family_member row.
alter table family_member
  add column link_kind text check (link_kind in ('manual', 'file')),
  add column unlinked_at timestamptz,
  add column linked_in bigint check (linked_in >= 0);
```

The write guards enforce these rules.

- Observations and acceptance ranks reject updates. Publications and authored changes allow only the declared foreign keys to set attribution columns from a value to null on deletion. Those columns are `accepted_by` and `review_item_id` on a publication. On an authored change, they are `actor_id`, `review_item_id`, `src_id`, and `source_member_id`. The trigger checks that the referenced row is being deleted and every other column is unchanged. These four tables allow deletion through their parent cascades.
- A placement closes once with `closed_in`, `closed_at`, and `close_reason`. Its `opened_by` foreign key can set that column to null on account deletion. All other columns stay fixed.
- A publication uses its observation's `version_key`. Insert it on an open placement with `accepted_in >= opened_in`. A deferred constraint trigger also requires a current `family_member` endpoint for its `(profile_id, ancestor_id)` when the publication is inserted. A foreign key cannot target the partial unique index on `family_member`.
- `linked_in` is the history version at which a link began: an insert of a new link advances the household head and takes its version, and a new version of the same link keeps the version of the row it supersedes. Links that exist at the migration get version 0. A link is set exactly when `ancestor_id` is.
- The migration extends the `family_member_lifecycle` guard (today `oh_clinical_lifecycle_guard()`) so an explicit unlink may set `unlinked_at` when it retracts the endpoint. The migration backfill uses the order in section 8.

At receipt, freeze both the source version and the content hash. For a FHIR stream, use a nonempty `meta.versionId` as the opaque `source_version`. Treat a missing version id as null. For FHIR, the content hash excludes `meta.versionId`, `meta.lastUpdated`, and `meta.source`. It includes `meta.tag` and `meta.security`.

Compute `version_key` as an HMAC-SHA-256 of a canonical encoding of `(Support, source_version, content_sha256)`. The deployment has one key-encryption key, not one per household, so derive the HMAC key from it with HKDF and the info `ownhealth family version rank v1` followed by the household id. A deployment without a key-encryption key (tests, plain blob layout) uses a fixed key with the same info, so keys stay stable but are not secret there. For standalone support, use `standalone_id` and a null source version.

Say a stream sends version 1 with content A, version 2 with B, and version 3 with A. Version 3 gets a new key at receipt and a new rank on approval. A replay of version 1 keeps its key and rank. An id reused with changed content has a new key and follows the rules for a new version. The resolver never sorts the source ids. With no source version, identical content has one key. A person can make a manual correction when the file gives no way to identify a reversion.

The first publication inserts the rank in the same transaction. The unique key makes concurrent acceptances of the same version use one rank. On conflict, reuse the existing rank. The rank row stores the fingerprint and rank for the life of the household. Profile deletion can remove observations and publications while the rank remains available to other profiles.

The `born` unit holds the date, its precision and the derived year as one value. The `death` unit holds the date, its precision and the age at death as one value. A date and its precision can then never mix from two sources. A condition's unit is `condition:<slot>`. The slot is `system|code` for a coded condition and `text:<normalised text>` otherwise. A relative can hold two conditions in one slot (two cancers under the catalog's one code): the later ones get the slots `<slot>#2`, `<slot>#3` in entry order. A rename of an uncoded condition sets a new display on the same slot, so the rename cannot create a second condition.

### 5.3 Eligibility

One view decides which publications count now. Every current reader uses it. Move the expression in `documents::sensitive_document_sql` into the SQL function `oh_document_is_sensitive(uuid)`. Include tags from the document's frozen family observations, including observations held for review. Document access calls the same function so the two checks use one rule.

```sql
create view family_eligible_publication as
select p.id, p.seq, p.household_id, p.ancestor_id, p.profile_id, p.document_id, p.generation,
       p.observation_id, p.accepted_at, p.version_key, v.version_rank,
       oh_document_is_sensitive(p.document_id) as document_sensitive,
       o.ns_kind, o.ns, o.patient, o.resource, o.standalone_id, o.content_sha256, o.facts
from family_publication p
join family_document_placement pl
  on pl.document_id = p.document_id
 and pl.generation = p.generation
 and pl.profile_id = p.profile_id
join document d on d.id = p.document_id
join family_source_observation o on o.id = p.observation_id
join family_accepted_version v
  on v.household_id = p.household_id and v.version_key = p.version_key
where pl.closed_in is null
  and d.status = 'active'
  and d.profile_id = p.profile_id;

create view family_link_visible as
select m.id as member_id, m.profile_id, m.ancestor_id, m.relationship
from family_member m
where m.ancestor_id is not null
  and m.status = 'current'
  and m.unlinked_at is null
  and (m.link_kind = 'manual'
       or exists (select 1 from family_eligible_publication e
                  where e.profile_id = m.profile_id and e.ancestor_id = m.ancestor_id));

create view family_ancestor_sensitive as
select a.id as ancestor_id,
       exists (select 1 from family_eligible_publication e
               where e.ancestor_id = a.id
                 and (e.document_sensitive or jsonb_array_length(e.facts->'sensitivity') > 0))
       or exists (select 1 from family_authored_change c
                  where c.ancestor_id = a.id and c.unit = 'sensitivity') as sensitive
from family_ancestor a;
```

The current view checks the open placement against the live `document` row. The placement and the document status and assignment change in one transaction under the document lock. Tracking starts when a document first takes the shared route. A move closes the old placement and opens the next at the same history version. Retraction closes the placement. Reactivation opens a new one. A deferred check requires the open placement of a tracked document to match its active assignment, if it has one.

A transaction that creates an ancestor, opens or closes placements, publishes, or writes authored changes locks its household's `family_history_head` row before other write locks. Create the row at version 0 if absent. Increment the version once when the transaction writes any of these changes and use it for all those rows. Keep the row lock until the outer transaction commits. A rollback leaves the head and the inputs unchanged. After taking the write locks, read `clock_timestamp()` once and pass it as the audit time for the operation. The history predicates use the history version.

A read captures the household head and loads the inputs in the same `REPEATABLE READ` snapshot. A household with no head reads as version 0. Every read that pairs links with resolved facts (the family list, the inputs of `shared::load`, a single relative's hydration and the MCP family readers) goes through one helper, `shared::Snapshot`. Outside a transaction it opens its own `REPEATABLE READ` transaction, and inside a `REPEATABLE READ` or `SERIALIZABLE` one it uses the caller's snapshot. Inside a `READ COMMITTED` transaction it reads the household heads before and after its statements and reads again when they moved, because every history write advances the head in its own transaction. It takes no lock, so it fits any lock order. Return the version in a server-issued token scoped to the household. An as-of read reuses that token. A transaction that has started but has yet to commit is absent from the captured state.

Current callers can keep reading the latest state. After cutover, callers pass the history token to read earlier shared facts, including on later MCP pages. An explicit post-cutover timestamp without a token reads no shared facts: the shared relative is left out of that read, never shown with facts from another time. The rules reports pass the end of a day as their cutoff, so a report for a past day after the cutover lists only local relatives; a report for today reads the current state. Existing time-based reads of local data and pre-cutover shared history still use their timestamp cutoff.

`family_eligible_publication_at(household, cutoff_version)` selects `pl.opened_in <= cutoff_version`, `pl.closed_in is null or cutoff_version < pl.closed_in`, and `p.accepted_in <= cutoff_version`. It uses the placement interval as the historical active assignment. It omits both current `document` status and profile predicates. The resolver includes ancestors with `created_in <= cutoff_version` and authored changes with `recorded_in <= cutoff_version`. History covers retained rows. A hard purge removes its data from as-of reads as well.

Shared reads require a visible link and the caller's own `read:records` grant, and `read:sensitive` for a sensitive ancestor. A shared relative's sensitivity is the ancestor's, from its inputs, so a relative is sensitive with no label of its own when a file behind it is sensitive. Emergency access still excludes shared relatives. For shared endpoints, `family_member_access` takes availability from `family_link_visible` and sensitivity from `family_ancestor_sensitive`.

Every reader outside the family module goes through one gate, `family::gate`: the HTTP family routes, note link validation and redaction, the review list, detail and preview, MCP, the rules reports and exports. Its checks read the full sensitivity (`Member::is_sensitive`), never the labels alone. A relative the caller may not see and a relative that does not exist give the same answer. A change needs the caller's own read access to the relative, so a caregiver without `read:sensitive` cannot change a relative a sensitive file made sensitive. A source scan, `ownhealth-core/tests/family_gate_scan.rs`, fails the build when other code reads relatives or shared facts directly. The editor and shared attachment checks also join through the visible link. Profile document citations still require the caller's own file access: an MCP row for a shared relative stays while its link is visible, and only a citation of a file the caller cannot open is withheld.

As-of reads require a link that is visible now and was visible at the captured version: `linked_in` at or before it, and for a file link an eligible publication at that version. They require sensitive access if either the current or the as-of inputs are sensitive. In both cases the document sensitivity rule evaluates the retained files at read time.

### 5.4 The resolver

```rust
/// A source of support: a stream, or a standalone observation and its copies.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Support {
    Stream { kind: NsKind, ns: String, patient: String, resource: String },
    Standalone(Uuid),
}

pub struct Inputs {
    /// Eligible publications for one ancestor, with version ranks and document sensitivity.
    pub publications: Vec<EligiblePublication>,
    /// Rows of family_authored_change for the ancestor, in any order.
    pub authored: Vec<AuthoredChange>,
}

pub struct Resolved {
    pub facts: AncestorFacts,
    pub provenance: BTreeMap<Unit, Provenance>, // Authored { seq } | Sources(Vec<PublicationId>)
    pub conflicts: Vec<Conflict>,               // unit, distinct values, the supports of each
    pub withheld: Vec<Withheld>,                // file values that validation dropped
    pub sensitive: bool,
    pub digest: InputDigest,                    // sha256 over sorted (publication id, document_sensitive) and max authored seq
}

/// Pure: no I/O, no clock, no dependence on input order.
pub fn resolve(inputs: &Inputs) -> Resolved;

/// Loads the inputs of many ancestors in one snapshot (REPEATABLE READ) and resolves each one.
pub async fn current(conn: &mut PgConnection, ancestors: &[Uuid]) -> Result<HashMap<Uuid, Resolved>>;
```

The resolver applies these rules in order:

1. Group publications by `Support`. Several eligible files with the same version of a support contribute separate citations.
2. Inside a support, take the eligible version with the highest `version_rank` from `family_accepted_version`. The rank survives deletion of the publication that first accepted it. A re-upload of an old version keeps its rank.
3. For each unit, collect the value of each support's chosen version. A resource that omits a field gives no value for that unit. An explicit absent or unknown value is a value. Equal values merge, and their provenance lists all supports.
4. Pick the value of each unit by precedence:
   1. Read the latest authored operation for the unit. `set` and `clear` supply the authored value or absence. `choose` supplies the selected support's current candidate when it has one. A standalone choice uses the shared `standalone_id`, so it can resolve through any eligible copy. `release` restores default selection.
   2. By default, use the only distinct candidate if there is one. If there are several, use the candidate with the lowest rank and report a `Conflict`. If there are none, leave the unit empty.
5. Validate the assembled facts (dates against precision, death after birth, age at death). If a file value breaks a rule against an authored value, drop the file value into `withheld` and keep the authored value. If two file values break a rule, keep the lower rank and record a conflict.
6. `sensitive` is true if any eligible publication carries a sensitivity tag or has `document_sensitive`, or any authored change carries a sensitivity tag. Include every eligible publication, even if the resolver uses a different version for the facts. For current reads, the result equals `family_ancestor_sensitive`.

The resolver and `family_link_visible` take eligible publications from the same view.

### 5.5 Source streams

A stream is the identity of one resource across files and versions.

| Intake | `ns_kind` and `ns` | `patient` | `resource` |
|---|---|---|---|
| SMART Health Card or Link | `shc_signer`: the `iss` of a card whose signature we verified against its key set | The Patient identifier in the card's bundle | Full type and id of the entry |
| Connector pull (FHIR API) | `connector`: the authenticated server base | The Patient id that the connection is authorized for | Full type and id |
| Uploaded FHIR bundle | `fhir_base`: the base of the entry's `fullUrl`, if it is an absolute URL | The bundle's Patient identifier | Full type and id |
| C-CDA | `ccda_root`: the organizer `id/@root` | The `recordTarget/patientRole/id` as `root\|extension` | `id/@extension` of the organizer |

If any of the four parts is missing, all four are null and the observation uses standalone support. An unverified namespace (`fhir_base`, `ccda_root`) can group versions. A new version of a bound stream requires review. A previously accepted version still needs the check in section 5.7. The importer computes each card's stream from that card alone. The shared path never reads `document.flags.fhir_issuer`.

### 5.6 Routing: local or shared

The importer stores the observation first, then routes it:

0. If the relative's patient is not this profile's person, the relative takes the v1.0.4 local path, where it waits for review. Each relative belongs to the Patient its own `patient.reference` names, and its stream uses that Patient's identifier. The bundle's identity check covers only a relative of the Patient it was read from; a relative of another Patient is checked on its own. A relative with no reference belongs to the bundle's Patient when it has only one. A reference that names no resource in the bundle may name a person the file left out, so that relative waits for review, in every file. An OwnHealth profile export never hits this: it writes every relative's `patient.reference` as the export's own Patient, never the reference of the file the relative came from. Several Patients alone hold nothing: a relative whose reference resolves to one Patient is checked against the profile as that Patient, and takes the shared route when that Patient matches. A reference that resolves to no Patient, to several, or to a resource that is not a Patient holds the relative for review. A version-specific reference (`Patient/p/_history/2`) names only the Patient entry whose `meta.versionId` is that version, as FHIR resolves it; a reference with no version to a Patient the file holds in two versions is ambiguous, and the relative waits for review. The identity check must say "matched"; a person who moves or copies a file to a profile stands in for that check (`document.flags.placed_on`), for the bundle's Patient only. Another person's export uploaded to the wrong profile never feeds a shared ancestor.
1. If the observation has a stream and the profile has an open binding for it, the binding selects an ancestor or keeps the relative local when `ancestor_id` is null.
2. Else, if the resource is deceased and carries the shared-ancestor tag, it goes to the shared path. An ancestor id in the current household proposes that ancestor. For an unknown code, look up this household's prior publications with the same `tagged_ancestor`. One matching ancestor is a proposal. Several matches require a target choice. If nothing matches, create an ancestor. Serialize lookup and creation for the same unknown code in the household.
3. Else, the v1.0.4 local path runs unchanged. If a shared ancestor of the household looks like the same person (deceased, same relationship class, a similar name), the importer adds an "adopt?" suggestion. It never adopts automatically.

Two cases keep a tagged relative on the local path. A file whose relative v1.0.4 already imported on this profile (the v1.0.4 match finds the local relative) keeps importing there, so its later versions correct that relative as before; the person can adopt it. A bundle an assistant supplied for review (a reviewed ingest) holds every relative on the v1.0.4 review path. Only a FamilyMemberHistory the mapper accepts becomes an observation; an unmapped one waits in review as before. A relative with a failed import check (an age at onset above the relative's age, which the mapper drops and flags) is never published without a person. An item about a shared ancestor waits with the failed checks in its payload (`checks`) and reasons. A tagged relative nobody holds yet takes the v1.0.4 local path, where it waits for review with the checks, as before. A held relative keeps the importer's rules beside it (`file_rules`: an age at death kept under 1.0.4's checks, a late onset dropped, the deceased flag as stated), so keeping it on the profile checks it as the import did.

A standalone observation can follow the tagged route or be adopted. The publication names the observation, placement and ancestor directly. Create or check a `family_source_binding` only when the observation has a stream. For a standalone observation, replays use the observation and placement keys. A new placement on another profile needs its own decision.

Give each original standalone observation a fresh `standalone_id` at receipt. OwnHealth can copy a known document within its household (`family::intake::copy_document`; no route or tool calls it yet). Check read access to the original and write access to the destination. Reuse the standalone id only for an unchanged copy of the same source entry. The copy receives its own observation, locator, and publication. A copy of a copy keeps the same standalone id. The id survives deletion of the original because it has no foreign key to that observation. An independent import gets a fresh id. Equal facts, a tag, and a claimed copy id from the file establish no copy lineage.

### 5.7 Operations

| Operation | Writes | Result |
|---|---|---|
| Import, bound stream, previously accepted version | Publication if it passes the comparison below. Otherwise a `family_change` item. | A known version can still change this ancestor. |
| Import, bound stream, new version | `family_change` item | Facts change only after approval. |
| Import, tagged, target exists | Publish if the observation's facts match the target and the comparison below passes. Add an endpoint if absent and a binding if the observation has a stream. Otherwise add a `family_link` item. | Automatic publication adds support to the link and keeps the current facts. |
| Import, tagged, no target found | Ancestor, endpoint, publication, and binding if the observation has a stream | A new shared ancestor. |
| Import, untagged, no binding | v1.0.4 local rows, observation, maybe a suggestion | Same as v1.0.4 |
| Replay of the same file | None | Reuse the observation and check for its publication or review decision on this placement under the document lock. |
| Copy of a file as a new document | Observations with the same version keys. Apply the routing and comparison for the new placement. | Each eligible copy has its own citation. Retracting one copy keeps the support and any choice while another copy is eligible. |
| Approve, with or without edits | see section 6 | |
| Reject | closes the item | Nothing is published and no binding is made. |
| Manual correction | authored `set` or `clear` for each changed unit, after a digest check | Holds through every file event |
| Release a field | authored `release` | The file value shows again. |
| Manual link or unlink | `family_member` endpoint. A link to a profile whose file endpoint no file supports supersedes that endpoint with a manual one. | Visible or hidden on that profile, independent of files |
| Move from Ana to Bruno | Close generation g and open g+1 on Bruno | Ana loses this placement's support. Bruno can publish automatically if his binding points to the same ancestor and the version passes the comparison. Otherwise a review item asks. |
| Move back to Ana | Close g+1 and open g+2 on Ana | A prior publication can resume on Ana under the restoration rule below. The rows of g stay closed. |
| Retract | `document.status = 'retracted'`, close the placement | The resolver falls back to the remaining support. A file-only link with no support disappears. |
| Re-upload after retraction | New placement generation, with observations reused or new | A prior publication can resume under the restoration rule. New observations follow the import rules. |
| Delete Carla's profile | Remove Carla's placements, publications, bindings and endpoints | Ana keeps her own publications and their ranks. The ancestor and its authored changes stay. |
| File with two cards from two signers | two observations with their own streams | Each card matches only its own stream. |
| Adopt a local relative | One transaction adds or selects the ancestor, adds the endpoint, and supersedes the local row. The local row's parent edges and profile documents move to the endpoint, as in a promotion. For a file, publish its observation and bind its stream if present. Adopting into an existing ancestor follows the link approval of section 6: a preview, its digest, and the approval check: the ancestor shows to the approver, and a file that would change it, or change who may read it, needs one of its editors. | The local history stays. A manual local relative becomes an authored baseline. |
| Keep local | Retire a binding to an ancestor, then a binding with `ancestor_id` null for a stream. A local decision on the review item for a standalone observation. | A stream stays local on this profile, its next file too. For a standalone observation, the decision applies to that placement. |
| Move with no re-import (a SMART Health Card) | Each observation that fed an ancestor or waits in a `family_link` or `family_change` item routes again on the new profile. One the new profile keeps local adds the local relative there. One the new profile has no binding for gets a `family_link` item naming the ancestors it fed or was offered. Each candidate carries every field of the frozen observation. | A pending decision is asked again on the new profile, never dropped. |

For writes that advance history, lock the household head first. Every write that changes what a read of the history sees advances the head: a link or unlink, a placement opened or closed, a publication, an authored change, and the delete of any of them, a profile delete included. A trigger on those tables advances it, so no writer can skip it, and a writer that locked a profile first fails the debug-build order check. A read inside a read committed transaction compares the heads before and after its statements and reads again when they moved. A document's sensitivity is not part of the history: each read that shows a relative reads it again after the facts and keeps the union. A move or a retraction takes it first when the file has placements. A file with none takes no head: a first import can add placements before the move holds the profile, so the move checks again under the document lock, and when the file has placements by then it rolls back and starts over with the head first. A file that never fed a relative never waits on the household's family writes. Then lock the affected profile rows in the strongest mode the write needs (a family approval and a move of a file that imports relatives take `FOR NO KEY UPDATE`, never a shared lock they upgrade later) and the document rows before the household's unknown tag keys and the `family_ancestor` rows. Lock rows of each type in id order. A move and an approval on the same file run in sequence. The second sees the first one's result. The outer entry points take the head before any other lock: the REST move, the PDF assignment, review acceptance, the SMART and Blue Button pulls, a manual link, and the FHIR import. Review acceptance checks the caller's right to the item before it takes the head, for every kind, so a caller without access gets the answer an unknown id gets with no wait. The lock takes the proof that check returns. The FHIR import reads and parses the file before it takes any lock, then checks under the locks that the document still holds the same bytes on the same profile.

Under those locks, resolve the existing ancestor before and after adding the proposed publication. Use the rank that the publication would commit with. A new rank commits only with its first publication. Publish automatically only if the field values, conflict values, withheld values and the ancestor's sensitivity stay the same. The importer writes the file's sensitivity before any of its relatives routes, so the comparison reads the whole file. Changes to citations are allowed. Check the proposed publications together when an operation publishes several to the same ancestor. If the check requires facts from a file the actor cannot open, send the item to review. Matching version keys can establish that a publication only adds a citation without opening another file.

Restoration reuses the same observation on the same profile and ancestor as a prior publication. An approval that restores an ancestor nobody holds any more (no profile sees it) needs no editor only when it publishes the same version this profile published to that ancestor before and writes no authored change, so every retained authored choice stays. For a stream, the profile must still bind it to that ancestor. For a standalone observation, use the prior accepted target. Restoration uses the existing rank and requires live file and profile access. A reviewer who no longer sees the ancestor, because a person wrote part of it and no link shows it, may still restore it: the preview says `restores` and shows no field, and the approval takes every field. An adopt suggestion follows the same rule: when its preview says `restores`, the approval restores the ancestor and the local relative becomes the shared one. The retained facts show again through the restored link to whoever it authorizes. It passes the same before/after check as automatic publication: if the resolved facts, conflicts or withheld values would change, it opens a review item instead of resuming. Any other target or profile follows the new placement rules.

An explicitly unlinked endpoint requires an explicit link before files can publish on it again. An approval previewed before the unlink is sent back; a fresh preview says the approval links the relative again (`relinks`), and approving it is that explicit link.

## 6. Review flow

There are four kinds of review item for this flow:

- `family_link`: a tagged resource that needs a target or fails the automatic check, or a moved file that needs a link decision.
- `family_change`: a new version of a bound stream, or a known version that fails the automatic publication check.
- `family_conflict`: the resolver reports a conflict that nobody resolved, for example after a chosen source was retracted. Every file event and every authored change brings the items in line with the resolver: an item closes ("the files no longer disagree") when the resolver reports no conflict, as after a correction in the family editor, and stays open while any field still needs a decision. A value chosen in a conflict is an authored change with no source: the relative's facts then cite no source, never the file that created the link.
- `family_adopt`: a suggestion to share a local relative.

For a publication, the payload holds `observation_id`, `generation`, `suggested_ancestor_id`, `candidates` and `digest_seen`. The review list and detail never show the target, the candidates or the digest: they name shared relatives the reader may not see. An item shows only to a reviewer whose own grant opens its file, with its sensitivity, on the placement the item was made for. Approval computes its own diff. The approval edits carry the reviewer's decision: `ancestor_id` (a target among the candidates), `digest_seen` (always required: the `digest` of the preview the reviewer saw, or its `keep_digest` with `keep_local: true`), and `choices` (`{field: "take" | "keep" | {"value": v}}`, "take" by default).

The digest covers everything the reviewer decided on: the item, the target, the stream's binding, the profile's endpoint for the target and whether the profile unlinked it, the target's resolved facts, whether the approval makes the relative sensitive, and for an adoption every parent link it would drop. The `keep_digest` covers only the item and the stream's binding: keeping the relative on the profile does not touch the shared ancestor, so a correction of its facts or a change to its link after the preview leaves a keep-local approval valid. The queue-time digest never stands in for either. A change to any input of the digest sent after the preview returns 409 and the client previews again. An adoption's preview and accept answer list (`dropped_edges`) only the dropped links whose two relatives the reviewer may see in the pedigree; the digest covers them all.

`GET /review/{id}/family-preview` returns that preview. For a link or change item it lists the fields on offer, each with its current, incoming and resulting value, plus `digest`, `keep_digest`, `relinks` and the candidates. For an adopt item it returns the same comparison without per-field choices (accepting confirms the resulting publication as a whole). `?ancestor_id=` previews another candidate. A candidate shows only when it shows to the reviewer: every file behind it opens to them, its sensitivity is within their own grant, and a relative a person wrote shows to them through a visible link. A hidden target, a missing one and an id the item does not offer all answer `{"unavailable": true, "candidates": [...], "keep_digest": ...}` with no id. For a conflict item the route returns the values the files disagree on and a `digest`, under the same rule. For link and change items, the review page offers **Take it** and **Keep the current value** for each field. A typed value goes through the API only. The page shows only the newest preview and enables approval only once the preview of the selected target has arrived.

Approval of a publication runs in one transaction.

1. Lock the history head, then the document and the suggested ancestor in the order in section 5.7.
2. Check that generation `g` is still open, the document is active and on the item's profile, and the observation belongs to that document. If not, close the item as "file moved or retracted".
3. Check that the approver can open the document.
4. Check the current binding if the observation has a stream. If the binding now points elsewhere, keeps the stream local, or the suggested ancestor is gone, leave the item open and show the current state.
5. Resolve the ancestor now and compute the decision digest with the current binding and endpoint. If it differs from `digest_seen`, return 409.
6. Resolve the ancestor with the proposed publication and no new authored changes, and compare that result with the current one. Offer these choices for each field whose resolved value or selected support would change, and for each field the file supplies with a different value. A new rank alone can change which support wins a field, even when the file supplies the field's current value. Sensitivity always follows section 5.3.
   - **Take it.** Write a `choose` for the incoming support. This replaces the previous operation for the unit, including a `set` or `clear`. Use a stream choice when the observation has a stream. Otherwise choose its standalone id.
   - **Keep the current value.** Write a `set` with the current value or a `clear` if the field is empty.
   - **Type a value.** Write a `set`. The value is decoded strictly, checked as part of the whole relative a person's correction would save, conditions included, and stored in that checked form.

   A `set` of a value that sensitive support states, or that an earlier sensitive `set` holds, is marked sensitive and keeps the ancestor sensitive while it stays, as a file's tag would.
7. Resolve with the proposed publication and authored changes. Check that each **Take it** shows the chosen value from that support. If a newer eligible version or validation prevents that, return the new diff and leave the item open. A typed or kept value must pass the date and field rules of a person's correction (a birth after an authored death is refused). Require ancestor editor access for a change to the resolved facts or for an authored operation. The one exception is the restoration of section 5.7. Steps 5 and 7 are one check, `precondition`, that every approval runs: link and change items, conflicts and adopt suggestions.

A conflict approval takes the history head and the ancestor, requires the preview's digest, and accepts only a value the preview offered for each field.
8. Write the binding if there is a stream and no binding. A binding another decision wrote meanwhile returns 409. Write a file endpoint if there is none, then the publication and authored changes. Close the item.

A comparison uses only facts from documents the approver can open. Apply the same rule to the review diff and the checks at approval. If the available inputs cannot establish the effect of a choice, leave the item open.

## 7. Coexistence with v1.0.4 local matching

The local path does not change. `resource_versions` keeps the v1.0.4 SQL for local relatives (`ancestor_id is null`) and for the seven other tables: `observation`, `condition`, `medication_statement`, `allergy`, `immunization`, `procedure` and `encounter`. The v1.0.4 parity suite stays and runs on every stage. The importer adds one write on the local path: it stores the observation. No local read uses it.

Two known v1.0.4 behaviours stay as they are, and each has its own issue. The first is the issuer collision of one signer with several Patient identifiers. The second is the Observation match on the last segment of a reference. The shared path does not inherit either one, because its streams use the full resource id and the Patient identity.

## 8. Migration from the manual sharing tables

The database already holds `family_ancestor`, `family_ancestor_revision`, `family_ancestor_editor`, `family_ancestor_document`, and endpoints in `family_member`. Stop old shared readers and writers for the S1 cutover.

1. Create the tables and add the endpoint columns in section 5.2. Add `family_ancestor.created_in` as nullable during the backfill.
2. Disable `family_member_lifecycle` for the backfill. Set `link_kind = 'manual'` on rows with an `ancestor_id`. Re-enable the trigger. Add and validate the link constraint.
3. Set existing ancestors to `created_in = 0` and make the column required. For each ancestor, write one baseline change set at `recorded_in = 0`, with a `set` for each non-empty unit in the current revision. Keep the revision's actor, audit time, source citation, and source member. Set the reason to `baseline`.
4. Switch the shared readers and writers in the same deployment. Rebuild `family_member_access` and `family_ancestor_revision_access` before dropping the pointer. Both take availability from `family_link_visible` and current sensitivity from `family_ancestor_sensitive`. Keep the historical revision's tag check. Switch the shared source lookup in `provenance.rs` to read retained revisions and authored changes. Use the same link, sensitivity, and profile source-access rules for both. Keep ancestor ids, editors, and attachments.
5. Replace `ancestors::write_revision` in all manual paths. Creation and promotion through `create_record` write initial authored values and a manual endpoint in one transaction. Promotion also supersedes the local row and repoints its edges in that transaction. Correction through `correct` or `correct_from` checks the current digest under the history head and ancestor locks (section 5.7), in that order, and writes `set` or `clear` for changed units. Keep the correction's actor, source citation, source member, and reason. Use the change set id where the writer returned a revision id. Switch HTTP and MCP proposal acceptance and version checks to the new writers and digest. Manual links use `link_kind = 'manual'`.
6. Drop `family_ancestor.revision_id` after the switch. Keep `family_ancestor_revision` as read-only history. Record the timestamp of the cutover while old writers are stopped. Earlier timestamp reads use the retained revisions and current access checks. As-of reads of the new history use the resolver and history token, starting at version 0. Extend the `review_item.kind` check as the new item kinds ship.

```sql
alter table family_member
  add constraint family_member_link_kind
  check ((ancestor_id is null) = (link_kind is null));
```

The migration test starts with existing shared endpoints and local relatives. It checks that the constraint validates and that resolved facts and citations match the old `hydrate` output. It exercises the normal manual write entry points after the pointer is dropped. The manual sharing schema has no imported shared publications to backfill.

## 9. Adapters

- **FHIR files, SMART Health Cards and Links** feed the same intake. Each card is parsed on its own, and its stream comes from that card's verified `iss` and bundle.
- **C-CDA** needs a new section reader: the Family History Section (templateId `2.16.840.1.113883.10.20.22.2.15`, LOINC `10157-6`). It maps each Family History Organizer (`2.16.840.1.113883.10.20.22.4.45`) to one FamilyMemberHistory. The organizer's `subject/relatedSubject/code` becomes the relationship, and its Family History Observations (`4.46`) become conditions. A Family History Death Observation (`4.47`) sets the relative as deceased. The entry locator keeps the XML position for citations. https://hl7.org/cda/us/ccda/StructureDefinition/FamilyHistoryOrganizer.html
- **Blue Button**: `ownhealth-ingest-structured/src/bluebutton.rs` fetches Patient, Coverage and ExplanationOfBenefit. No family history arrives from it, so it needs no work. A FamilyMemberHistory in any uploaded bundle uses the common FHIR intake.

## 10. Test plan

### 10.1 The reference model

The model is a separate Rust module of about 300 lines. It shares types with the production code and no logic. It holds plain maps:

```rust
struct Model {
    profiles: BTreeSet<ProfileId>,
    documents: BTreeMap<DocId, Doc>,           // profile, active, generation, cards, sensitive
    placements: Vec<Placement>,                // doc, generation, profile, opened_in, closed_in
    observations: BTreeMap<ObsId, Obs>,        // doc, locator, support, source version, content, facts
    bindings: BTreeMap<(ProfileId, Stream), Option<AncestorId>>,
    publications: Vec<Pub>,                    // obs, generation, profile, ancestor, accepted_in
    version_ranks: BTreeMap<(HouseholdId, Support, Option<SourceVersion>, ContentHash), Rank>,
    authored: Vec<Authored>,                   // ancestor, seq, recorded_in, unit, op
    created_in: BTreeMap<AncestorId, HistoryVersion>,
    head: BTreeMap<HouseholdId, HistoryVersion>,
    endpoints: BTreeMap<(ProfileId, AncestorId), Endpoint>,  // manual or file, unlinked
    open_items: BTreeMap<ItemId, Item>,
}
```

Its own naive `expected_facts` and `expected_links` functions implement sections 5.3 and 5.4 again. They do not call `resolve`.

### 10.2 Operation alphabet

`proptest` generates sequences of up to 30 steps over a small universe. The universe has three profiles (Ana, Bruno, Carla), two signers, two Patient identifiers, three resource ids, few distinct values and one foreign household's tag. The small universe forces collisions. The operations are:

- `Import { profile, cards: Vec<Card { signer, verified, patient, resources }>, tagged }`, including keyless cards and resources with opaque version ids, missing version ids, or repeated content
- `Replay { doc }` and `CopyAsNewDocument { doc, profile }`
- `Approve { item, choices, typed_values }`, `Reject { item }`
- `ManualCreate { profile, facts }`, `ManualPromote { local_member }`, `ManualEdit { ancestor, unit, op }`, `Release { ancestor, unit }`
- `Link { ancestor, profile }`, `Unlink { ancestor, profile }`
- `Move { doc, to }`, including chains and a move back
- `Retract { doc }`, `Reupload { doc }`
- `DeleteProfile { profile }`
- `SetSensitive { doc }`, including a sensitive resource outside family history
- `Adopt { local_member, ancestor }`, `KeepLocal { item }`

### 10.3 Assertions after every step

1. No two visible links share `(profile_id, ancestor_id)`. No open binding names two ancestors.
2. The visible links of each profile equal `model.expected_links`.
3. The resolved facts of each ancestor equal `model.expected_facts`, value and provenance.
4. Each provenance entry points at a row of `family_eligible_publication` or at an authored change.
5. A replay of every active file and of every active card on its own adds no row and no review item. A new copy follows the same comparison as an import.
6. Each open item either approves as the model predicts or reports stale. No approval writes to an ancestor other than the model's.
7. Each authored value is present exactly as in the model.
8. `family_ancestor_sensitive` equals `Resolved::sensitive`. A user without sensitive access sees no fact, note link, citation, or comparison from a sensitive file. An emergency-only grant sees no shared relative.
9. As-of facts and provenance at every captured history version match the model for retained rows. Test current link access and the current and historical sensitivity checks separately.
10. `resolve` with shuffled inputs gives the same output.
11. After S1 drops the pointer, the normal manual create, promote, and correction paths update the authored inputs and match the model. A stale digest leaves facts and citations unchanged.

Planned, not built yet (section 10.6): each CI run will check 256 sequences, and a nightly job will check 10,000. Failing seeds will be shrunk and saved in `proptest-regressions/`. The regression set will start with one hand-written seed for each case in section 1.

### 10.4 Targeted cases

- Delete the account and review item referenced by a publication and an authored change. Attribution becomes null and the resolved facts stay the same. Attempts to rewrite facts or choices fail.
- Add an eligible file whose family observation has no sensitivity tags and whose other resources include a sensitive fact. Check the family list, note links, exports, and MCP without `read:sensitive`. Check again after the file becomes ineligible.
- Capture the head before and after a move and a retraction. Verify eligibility at both versions, including after a move back or re-upload. Keep the old token and repeat the read after a late commit.
- Carla first accepts V1. Ana accepts V2 and then publishes a copy of V1. Delete Carla's profile. Ana still resolves V2 with the same digest and ranks. A later replay of V1 keeps its rank.
- Accept V2 on a different ancestor. Import V2 on a target where it would replace V1. The target keeps V1 until approval. An equivalent copy of the winning version publishes automatically.
- Import a tagged observation with no Patient identity. Create and link the ancestor with a standalone publication. Replay the observation, then move it to a new profile. Check there is no binding and the new placement requires its own decision.
- Apply **Take it** over a prior `set` and `clear`, for the same stream and for a different or standalone support. The chosen value keeps file provenance. If the support disappears, default selection resumes.
- Approve two versions of a stream with content A and B. Copy the first version and verify B still wins. Approve a third version with content A and verify **Take it** selects the third version with its own citation. Repeat without source version ids and verify the repeated content retains its first rank.
- Choose a standalone support over an older conflicting support. Publish a verified copy and a copy of that copy. Retract the original and check the choice resolves with the surviving citations. Retract both copies and check default selection resumes even if an independent import with equal facts remains eligible.
- After the S1 cutover, create a shared relative via HTTP and promote a manual relative through MCP proposal acceptance. Correct them, including clearing a field. Verify the new authored rows, digest checks, access, and citations. Check that the old revision history has no new rows.

### 10.5 Concurrency tests

These are separate from the model and use two connections:

- move against approval
- retract against approval
- two first imports of one stream on one profile
- two first acceptances of the same version on different profiles
- a manual edit against an approval with edits on the same unit
- a failure injected before commit
- a writer opens or closes a placement, publishes, or edits a unit, then pauses before commit. A reader captures the prior head while the writer is paused. The old token still resolves to the old inputs after the writer commits. A new token sees the complete change.

Each must end in a state that the model accepts for one of the two serial orders.

### 10.6 Positive controls

Each control proves that the model test can fail. A test-only switch, `OWNHEALTH_MUTANT`, swaps in a broken part: the resolver reads it, and the test harness replaces the view in the test database. A CI job, `family-model-mutants`, runs each mutant and passes only if each mutant fails. The plan is to run it with the regression seeds, 256 random sequences and the late-commit concurrency test of section 10.5; what it runs today is below. M8 fails only under that concurrency test, because sequential runs commit in timestamp order; from S1 on, M8 runs it against authored edits too.

What ships with #305: each mutant has a deterministic test that fails under it (`shared_family.rs` in ownhealth-ingest-structured and `deleting_the_first_accepter_keeps_each_versions_first_rank` in ownhealth-api's `family_fhir.rs`), and the `family-model-mutants` CI job runs those tests under every mutant through `scripts/family-mutants.sh`. Both test targets must pass with no mutant before and after the mutant runs. A mutant counts as caught only when both targets ran, the database canary `mutant_canary_database_answers` passed in both, and a test named for that mutant failed; a build, database or runner failure catches nothing and fails the job. The random-sequence model of sections 10.1 to 10.3 and its 256 sequences are not built yet; until they are, the job runs the deterministic tests only.

| Mutant | Broken part | Assertion that must fail |
|---|---|---|
| M1 placement join | `family_eligible_publication` joins on `document_id` only, with no generation and no `closed_in` | 2 and 3: a moved file still feeds Ana, or an old approval revives after a move back |
| M2 signer scope | The stream key drops `patient` | 1 and 3: two Patients' cards from one signer merge into one relative |
| M3 manual precedence | File values apply after authored values | 3 and 7: a retraction or a move undoes a person's edit |
| M4 replay rank | The version rank uses the newest acceptance | 3: a re-upload of an old version replaces a newer correction |
| M5 approval fallback | A stale target (the ancestor is gone, or the binding now keeps the stream local or points elsewhere) falls back to a new ancestor | 1 and 6: a second Rosa appears |
| M6 rank retention | Recompute the first rank from surviving publications | 3: deleting the first accepter lets an older version replace a newer correction |
| M7 source version | Drop the source version from the version key | 3 and 6: the third version with content A keeps the first rank and cannot resolve after approval |
| M8 commit visibility | Filter history by audit timestamps | 9: after a late commit the earlier token admits inputs the reader never saw |
| M9 standalone lineage | Give a copied entry a new standalone id | 3 and 7: retracting the original loses a choice with an eligible copy |
| M10 rank-only change | Offer choices only for fields the file supplies with a different value | 8: approving a new version with unchanged content changes another field's resolved value without a choice |

Run the S1 migration and manual writer checks at cutover. Run M8 for authored edits in S1. Run all nine controls against PostgreSQL in S3.

## 11. Costs

- Reads do more work. A family list resolves every visible ancestor. One household has tens of ancestors with a few inputs each, so one batched query per list is the plan. We measure the family list and the export on a household with 200 ancestors and 20 inputs each. If the p95 server time goes over 100 ms, we add `family_ancestor_resolved (ancestor_id, input_digest, resolved jsonb)`. A read computes the digest in SQL and uses the cache row only when the digests are equal, so it cannot serve a stale value.
- A household serializes writes that advance its history. Reads use MVCC snapshots and take no history row lock.
- Review gets more work. Disagreements between sources need a person, and the UI must show each unit with its sources side by side.
- Identity stays a human decision. The schema guarantees one link for each known identity. Two records with too few identifiers still need a person to say whether they are the same ancestor.

## 12. Staged delivery

Each stage merges on its own and keeps the product working.

| Stage | Scope | Estimate |
|---|---|---|
| S0 | The `resolve` crate module, the reference model and the `proptest` harness, run against the model only. The resolver's unit tests. | 1 week |
| S1 | Schema, ordered manual link backfill, authored baselines, history tokens, and access views. Switch the family view, notes, export, and MCP readers. Switch manual creation, promotion, links, and edits before dropping the revision pointer. Check read parity and manual writes. | 1.5 weeks |
| S2 | FHIR, SMART Health Card, and Link intake. Add bindings, standalone tagged publications, persistent version ranks, automatic publication checks, source version ids, replays, standalone copy lineage, and link and change review with field choices. Track initial assignments, retractions, and reactivations. Refuse moves of tracked documents until S3. | 1.5 to 2 weeks |
| S3 | Use placement generations for moves and moves back. Test retraction, re-upload, profile deletion, and as-of reads across the full lifecycle. Run the model against PostgreSQL with the operations shipped so far and mutants M1 to M9. Remove the shared move guard. | 1 to 1.5 weeks |
| S4 | Conflict review, adopt and keep-local in the UI and MCP. Add those operations to the PostgreSQL model suite. | 1 week |
| S5 | C-CDA Family History Organizer mapping | 3 to 4 days |

#305 ships S0 to S4 without the random-sequence model (section 10.6). S5 is not built: a C-CDA file still adds no relatives, as in 1.0.4, and its import only takes the household history lock.

The full plan takes about seven to eight weeks for one engineer.

## 13. Open questions

1. **Merging two ancestors.** Two profiles can create two ancestors for one person before any binding joins them. Do we need a merge operation (an authored "same as" that joins their inputs) in the first release?
2. **Removing sensitivity.** Can a person remove a sensitivity tag that a file set? D9 says no for now.
3. **Retention on profile deletion.** Publications vanish with the deleted profile's placements. Should their facts survive as authored baselines on ancestors that other profiles still see?
4. **Plain FHIR uploads.** Do `fhir_base` namespaces group versions, or do they stay one support per observation?
5. **A source that says the relative is alive.** A shared ancestor is deceased. A resource that says otherwise could raise a conflict, or it could go to the local path. Which one?
6. **Rights for restoration.** Should restoring a prior publication on the same profile and ancestor require editor access? For now it does, except when no profile sees the ancestor any more (section 6, step 7).
7. **The cache threshold.** Is 100 ms at p95 the right trigger?
8. **Trusting a SMART signer.** We verify the card's signature against the key set of its `iss`. Do we also require the `iss` to appear in a trust directory before we call it verified?

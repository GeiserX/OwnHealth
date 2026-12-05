# Shared ancestors from imported files

Status: design. Nothing here is built yet. It brings back the automatic flow from imported family history to shared ancestors, which we removed when we split [PR #298](https://github.com/GeiserX/OwnHealth/pull/298). Manual sharing ships without it.

A shared ancestor is a deceased relative that several profiles in one household can see and edit, such as a grandmother that two siblings share. The flow we want back works like this:

- A FamilyMemberHistory resource arrives from a FHIR file, a SMART Health Card or Link, or a C-CDA document.
- After review, it feeds the shared ancestor that the family sees.
- People can move the file to another profile, retract it, upload it again and correct the facts by hand.

Files and people add inputs that never change after they are written. One pure function derives the current facts and the visible links from the inputs that are eligible now. A file event (move, retract, re-upload, profile deletion) changes only which inputs are eligible. It never writes a fact or a link.

All names in this document are invented. Ana, Bruno and Carla are profiles in one household. Rosa Vidal is their deceased grandmother.

## 1. The problem

We built the flow in PR #298 and reviewed it in 13 rounds. Each round fixed the cases it found, and the next round found new cases of the same seven classes.

| Bug class | One concrete case |
|---|---|
| Duplicate current relatives | Card file B corrected Rosa through Ana's link, and a reviewer approved the correction. A replay of B's second card alone then created a second Rosa on Ana's profile, because the lookup did not find B's receipt. |
| Stale facts after retraction | File A created Ana's link to Rosa. File B changed Rosa's death year from 1987 to 1988, and a reviewer approved it. Ana retracted B. A still kept the link, which is correct, but the family view still showed 1988, because the current-revision pointer was never recomputed. |
| Wrong correction target | One signer issued two cards with no Patient identifier, and both reused the resource id `FamilyMemberHistory/1`. They became two versions of one relative. Approving the second card wrote its facts onto the first card's relative. |
| Lost manual edits | File A sat on Bruno's link to Rosa. Bruno edited Rosa's note while a move of A waited for review. Approving the move with no edits wrote A's full facts again and replaced Bruno's note. |
| Issuer confusion in one file | A file held two cards from two issuers. Each card overwrote the document's issuer flag. A held correction from the first card was approved after the second card ran, so it recorded the second issuer. A fresh card from the first issuer then opened a second correction. |
| Moves and retractions against links | File A created Ana's link and file B corrected Rosa through it. Retracting A withdrew the link, because A was the link's source, while B was still active. In another case, deleting Carla's profile after A had moved from Carla to Ana erased the receipt's source, and the next import of A created a second Rosa. |
| Access through a comparison | A reviewer without access to sensitive files approved a copy. The approval compared it with a receipt from a sensitive file that the reviewer cannot open, and failed. |

## 2. Invariants

Every operation must keep all of these true after it commits.

1. **One link.** A profile has at most one visible link to an ancestor. A source stream on a profile names at most one ancestor.
2. **Support.** Every imported value that a profile shows comes from an accepted observation on an open placement of an active file. The file must sit on the profile of that placement.
3. **Link visibility.** A link that only files created is visible if and only if at least one eligible publication on that profile names that ancestor. A link that a person created stays until a person removes it.
4. **Authored values win.** A value that a person set or cleared on one field stays through every file event, until a person changes or releases it. A field that no person touched keeps the provenance of its file.
5. **Frozen provenance.** We capture the source identity, the received bytes and the entry locator when the file arrives. Nothing rewrites them later. No reader takes identity from a mutable place, such as a document flag or a link's source.
6. **Idempotence.** An identical version of a known stream adds no fact and no review item. A replay of a known version keeps the rank of its first acceptance.
7. **File events change eligibility only.** Move, retract, re-upload and profile deletion change placements and document rows. They write no fact and no link.
8. **Approval against live state.** Approval checks the placement, the binding, the approver's rights and the inputs in the same transaction that writes. If any of them changed, the item stays open. Approval never creates an ancestor when the item's ancestor still exists.
9. **One access rule.** Access checks, exports and MCP reads use the same eligible inputs as the family view. A comparison or an approval reads only files that the actor can open. A visible shared fact gives no access to its file.
10. **Determinism.** The current facts depend only on the inputs. Row order, arrival order of equal inputs and the clock do not change them.

## 3. Why the PR's mechanism broke them

The PR stored one current snapshot for each ancestor: `family_ancestor.revision_id` pointed at a full JSONB copy of the facts. Six write paths advanced that pointer: import, approval, move review, manual edit, promotion and duplicate-move settlement. Each path had to decide again which facts survive and where they came from. That caused these failures:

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
| D4 | Source identity | A stream is a namespace (verified SMART signer, connector server, FHIR server base, C-CDA root OID), plus a Patient identity, plus the full resource type and id, in typed columns. If any part is missing, the observation stands alone. | The PR's hashed issuer key merged two relatives when the Patient part was empty, and it was read from a mutable flag. An all-or-nothing check makes "unknown" explicit. |
| D5 | Disagreement between sources | Inside one stream, the newest accepted version wins. Between streams, a person chooses at review. If a choice later disappears, the earliest accepted value shows and the field is marked as a conflict. | Two clinics send in an arbitrary order, so last-accepted-wins would show whichever one arrived last. A retraction would also flip the value silently. |
| D6 | Scope of a binding | One binding for each profile and stream | The Patient identity belongs to one descendant. A stream on Ana's profile must never route data onto Bruno's link. |
| D7 | Local or shared | Local by default, as in v1.0.4. Shared when the profile binds the stream to an ancestor, when the resource carries the OwnHealth shared-ancestor tag, or when a person adopts the relative. "Keep local" is a recorded decision. | A household that does not share sees no change. Sharing an existing relative is one explicit act. |
| D8 | The OwnHealth export tag | The tag code (an ancestor id) proposes a target and decides nothing. Content identical to the target's current facts publishes automatically. Different content goes to review. An unknown id creates a new ancestor, as the PR did. | Anyone can write a tag into a file, so a tag must not change facts without a person. |
| D9 | Sensitivity | The union of the sensitivity of the eligible inputs and of authored additions, computed in SQL | Access checks run in SQL and must not depend on Rust code. A test asserts that SQL and the resolver agree. |
| D10 | Review items | The payload holds the observation, the placement generation, a suggested ancestor and the digest seen. It holds no `supersedes` id. | Approval re-derives its target from live inputs, so a target that went stale cannot be written. |
| D11 | Concurrency check for edits | The input digest replaces the revision-id check | The digest changes exactly when the resolver's output can change. |
| D12 | C-CDA | Map the Family History Organizer to FamilyMemberHistory before intake. The namespace is the organizer id's root OID. | The converter reads no family history today. C-CDA is not signed, so it gets the same trust as an uploaded FHIR file. |
| D13 | Blue Button | No work | The CMS feed has Patient, Coverage and ExplanationOfBenefit and no FamilyMemberHistory. |
| D14 | SMART Health Card move guard | Remove it for shared publications. Keep it for local relatives. | Observations store the card, so a moved card needs no replay. The local path still replays. |
| D15 | Delivery | Six stages, about seven to eight weeks of one engineer, and each stage ships on its own | See section 12. |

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

Observations, publications and authored changes never change after they are written. A placement changes once, when it closes. The current facts, the provenance of each field, the conflicts and the link visibility are outputs, and we never store them.

### 5.2 Schema

The SQL below goes into one numbered migration after the split's tables.

```sql
-- Composite keys, so that child rows can prove they belong to one household.
alter table family_ancestor add unique (id, household_id);
alter table profile add unique (id, household_id);
alter table document add unique (id, household_id);

-- 1. Each stay of a document on a profile. Only closed_at and close_reason ever change, once.
create table family_document_placement (
  document_id  uuid not null,
  generation   int  not null check (generation > 0),
  household_id uuid not null,
  profile_id   uuid not null,
  opened_at    timestamptz not null default now(),
  opened_by    uuid references app_user on delete set null,
  closed_at    timestamptz,
  close_reason text check (close_reason in ('moved', 'retracted')),
  primary key (document_id, generation),
  unique (document_id, generation, profile_id),
  foreign key (document_id, household_id) references document (id, household_id) on delete cascade,
  foreign key (profile_id, household_id) references profile (id, household_id) on delete cascade,
  check ((closed_at is null) = (close_reason is null))
);
create unique index family_document_placement_open
  on family_document_placement (document_id) where closed_at is null;
create index on family_document_placement (profile_id) where closed_at is null;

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
  content_sha256  bytea not null,     -- canonical JSON of the resource without meta
  received        jsonb not null,
  facts           jsonb not null,     -- typed AncestorFacts
  tagged_ancestor text,               -- code of the urn:ownhealth:shared-ancestor tag, a proposal only
  unique (document_id, entry_locator),
  unique (id, document_id),
  foreign key (document_id, household_id) references document (id, household_id) on delete cascade,
  check (num_nulls(ns_kind, ns, patient, resource) in (0, 4))
);
create index family_source_observation_stream
  on family_source_observation (household_id, ns_kind, ns, patient, resource, content_sha256)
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

-- 4. An acceptance: this observation, on this stay of its file, feeds this ancestor.
create table family_publication (
  id             uuid primary key default gen_random_uuid(),
  seq            bigint generated always as identity unique,
  household_id   uuid not null,
  observation_id uuid not null,
  document_id    uuid not null,
  generation     int not null,
  profile_id     uuid not null,
  ancestor_id    uuid not null,
  accepted_by    uuid references app_user on delete set null,   -- null: accepted automatically
  accepted_at    timestamptz not null default now(),
  review_item_id uuid references review_item on delete set null,
  unique (observation_id, generation),
  foreign key (observation_id, document_id)
    references family_source_observation (id, document_id) on delete cascade,
  foreign key (document_id, generation, profile_id)
    references family_document_placement (document_id, generation, profile_id) on delete cascade,
  foreign key (document_id, household_id) references document (id, household_id) on delete cascade,
  foreign key (ancestor_id, household_id) references family_ancestor (id, household_id) on delete cascade
);
create index on family_publication (ancestor_id);
create index on family_publication (profile_id, ancestor_id);

-- 5. What a person said about one field of an ancestor. One row for each field operation.
create table family_authored_change (
  seq            bigint generated always as identity primary key,
  ancestor_id    uuid not null references family_ancestor on delete cascade,
  change_set     uuid not null,            -- one save or one approval
  actor_id       uuid references app_user on delete set null,
  recorded_at    timestamptz not null default now(),
  reason         text,
  review_item_id uuid references review_item on delete set null,
  unit           text not null check (unit ~ '^(display_name|sex_at_birth|born|born_place|death|death_place|notes|sensitivity|condition:.+)$'),
  op             text not null check (op in ('set', 'clear', 'release', 'choose')),
  value          jsonb,
  chosen         jsonb,                    -- {"stream": [kind, ns, patient, resource]} or {"observation": id}
  check ((op = 'set') = (value is not null)),
  check ((op = 'choose') = (chosen is not null)),
  check (unit <> 'sensitivity' or (op = 'set' and jsonb_array_length(value) > 0))
);
create index on family_authored_change (ancestor_id, seq);

-- 6. The profile's endpoint stays the existing family_member row. File events never write it.
alter table family_member
  add column link_kind text check (link_kind in ('manual', 'file')),
  add column unlinked_at timestamptz,
  add constraint family_member_link_kind check ((ancestor_id is null) = (link_kind is null));
```

Three rules need triggers, because PostgreSQL cannot express them as declarative constraints:

- Observations, publications and authored changes reject `update`. They reject `delete` too, except a cascade from a document, profile or ancestor.
- On a placement, only `closed_at` and `close_reason` can change, and only from null.
- A publication needs a `family_member` endpoint for its `(profile_id, ancestor_id)`. A deferred constraint trigger checks this, because a foreign key cannot target the partial unique index on `family_member`.

The `born` and `death` units each hold the date, its precision and the derived year as one value. A date and its precision can then never mix from two sources. A condition's unit is `condition:<slot>`. The slot is `system|code` for a coded condition and `text:<normalised text>` otherwise. A rename of an uncoded condition sets a new display on the same slot, so the rename cannot create a second condition.

### 5.3 Eligibility

One view decides which publications count. Every reader uses it.

```sql
create view family_eligible_publication as
select p.id, p.seq, p.household_id, p.ancestor_id, p.profile_id, p.document_id, p.generation,
       p.observation_id, p.accepted_at,
       o.ns_kind, o.ns, o.patient, o.resource, o.content_sha256, o.facts
from family_publication p
join family_document_placement pl
  on pl.document_id = p.document_id
 and pl.generation = p.generation
 and pl.profile_id = p.profile_id
join document d on d.id = p.document_id
join family_source_observation o on o.id = p.observation_id
where pl.closed_at is null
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
               where e.ancestor_id = a.id and jsonb_array_length(e.facts->'sensitivity') > 0)
       or exists (select 1 from family_authored_change c
                  where c.ancestor_id = a.id and c.unit = 'sensitivity') as sensitive
from family_ancestor a;
```

The eligibility condition has three parts: the placement is open, the document is active, and the document sits on the placement's profile. Two of them come from the `document` row, which is the record of truth. If a code path forgets to close a placement on retraction, the document status still excludes it. If a code path forgets to open a placement on a move, the destination gets nothing, which is the safe failure.

An as-of read uses `family_eligible_publication_at(at timestamptz)`, the same join with `pl.opened_at <= at and (pl.closed_at is null or pl.closed_at > at) and p.accepted_at <= at`, plus authored changes with `recorded_at <= at`. Retraction closes the placement with a timestamp, so the history of eligibility needs no other table.

### 5.4 The resolver

```rust
/// A source of support: a stream, or one observation when the stream is unknown.
#[derive(Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Support {
    Stream { kind: NsKind, ns: String, patient: String, resource: String },
    Observation(Uuid),
}

pub struct Inputs {
    /// Rows of family_eligible_publication for one ancestor, in any order.
    pub publications: Vec<EligiblePublication>,
    /// The first acceptance seq of each (support, content), eligible or not, in the household.
    pub version_rank: HashMap<(Support, [u8; 32]), i64>,
    /// Rows of family_authored_change for the ancestor, in any order.
    pub authored: Vec<AuthoredChange>,
}

pub struct Resolved {
    pub facts: AncestorFacts,
    pub provenance: BTreeMap<Unit, Provenance>, // Authored { seq } | Sources(Vec<PublicationId>)
    pub conflicts: Vec<Conflict>,               // unit, distinct values, the supports of each
    pub withheld: Vec<Withheld>,                // file values that validation dropped
    pub sensitive: bool,
    pub digest: InputDigest,                    // sha256 of sorted publication ids and max authored seq
}

/// Pure: no I/O, no clock, no dependence on input order.
pub fn resolve(inputs: &Inputs) -> Resolved;

/// Loads the inputs of many ancestors in one snapshot (REPEATABLE READ) and resolves each one.
pub async fn current(conn: &mut PgConnection, ancestors: &[Uuid]) -> Result<HashMap<Uuid, Resolved>>;
```

The resolver applies these rules in order:

1. Group publications by `Support`. Several files with the same version of one stream are one support with several citations.
2. Inside a support, take the version with the highest `version_rank`. The rank is the first acceptance of that content anywhere in the household. A re-upload of an old version keeps its old rank, so it never replaces a newer correction.
3. For each unit, collect the value of each support's chosen version. A resource that omits a field gives no value for that unit. An explicit absent or unknown value is a value. Equal values merge, and their provenance lists all supports.
4. Pick the value of each unit by precedence:
   1. The latest authored `set` or `clear` that no later `release` follows.
   2. Else, the latest authored `choose` whose chosen support has a value now.
   3. Else, the one distinct candidate.
   4. Else, the candidate with the lowest rank, and a `Conflict` for the unit.
5. Validate the assembled facts (dates against precision, death after birth, age at death). If a file value breaks a rule against an authored value, drop the file value into `withheld` and keep the authored value. If two file values break a rule, keep the lower rank and record a conflict.
6. `sensitive` is true if any eligible version or any authored change carries a sensitivity tag. It must equal `family_ancestor_sensitive`.

Link visibility is not part of `resolve`. It is the SQL view above, because access checks run in SQL. The model test checks that both use the same eligible inputs.

### 5.5 Source streams

A stream is the identity of one resource across files and versions.

| Intake | `ns_kind` and `ns` | `patient` | `resource` |
|---|---|---|---|
| SMART Health Card or Link | `shc_signer`: the `iss` of a card whose signature we verified against its key set | The Patient identifier in the card's bundle | Full type and id of the entry |
| Connector pull (FHIR API) | `connector`: the authenticated server base | The Patient id that the connection is authorized for | Full type and id |
| Uploaded FHIR bundle | `fhir_base`: the base of the entry's `fullUrl`, if it is an absolute URL | The bundle's Patient identifier | Full type and id |
| C-CDA | `ccda_root`: the organizer `id/@root` | The `recordTarget/patientRole/id` as `root|extension` | `id/@extension` of the organizer |

If any of the four parts is missing, all four are null and the observation is its own support. An unverified namespace (`fhir_base`, `ccda_root`) can only group versions. A changed version always goes to review. A false namespace can make a file look like a known source, but it cannot change a fact without a person. The importer computes each card's stream from that card alone. The shared path never reads `document.flags.fhir_issuer`.

### 5.6 Routing: local or shared

The importer stores the observation first, then routes it:

1. If the profile has an open binding for the stream, the binding decides: the ancestor, or local when `ancestor_id` is null.
2. Else, if the resource is deceased and carries the shared-ancestor tag, it goes to the shared path. The tag code proposes the target. An ancestor id of this household is the proposal. An unknown code is looked up among this household's observations with the same `tagged_ancestor`. If nothing matches, the import creates a new ancestor.
3. Else, the v1.0.4 local path runs unchanged. If a shared ancestor of the household looks like the same person (deceased, same relationship class, a similar name), the importer adds an "adopt?" suggestion. It never adopts automatically.

### 5.7 Operations

| Operation | Writes | Result |
|---|---|---|
| Import, bound stream, content equal to an accepted version | publication (automatic) | One more citation. No change in facts. No review item. |
| Import, bound stream, changed content | observation, review item | Nothing changes until a person approves. |
| Import, tagged, target exists, content equal to current facts | binding, endpoint if absent, publication | Link visible on the importer's profile. Facts unchanged. |
| Import, tagged, target exists, content differs | review item | A person decides. |
| Import, tagged, no target found | ancestor, binding, endpoint, publication | A new shared ancestor, as in the PR |
| Import, untagged, no binding | v1.0.4 local rows, observation, maybe a suggestion | Same as v1.0.4 |
| Replay of the same file | none | `unique (document_id, entry_locator)` and `unique (observation_id, generation)` make it a no-op. |
| Copy of a file as a new document | observations, automatic publications for accepted versions | A second citation. Retracting either copy keeps the facts. |
| Approve, with or without edits | see section 6 | |
| Reject | closes the item | Nothing is published and no binding is made. |
| Manual correction | authored `set` or `clear` for each changed unit, after a digest check | Holds through every file event |
| Release a field | authored `release` | The file value shows again. |
| Manual link or unlink | `family_member` endpoint | Visible or hidden on that profile, independent of files |
| Move from Ana to Bruno | close generation g, open g+1 on Bruno | Ana loses the file's support. Bruno gets publications automatically only for accepted versions of a stream that Bruno already binds to the same ancestor. Otherwise a review item asks. Until then, the file feeds nothing. |
| Move back to Ana | close g+1, open g+2 on Ana | Ana's binding republishes the accepted versions automatically. The rows of g stay closed. |
| Retract | `document.status = 'retracted'`, close the placement | The resolver falls back to the remaining support. A file-only link with no support disappears. |
| Re-upload after retraction | new placement generation, observations reused or new | Accepted versions of bound streams publish automatically again. |
| Delete Carla's profile | cascade: Carla's placements, publications, bindings, endpoints | Publications on Ana's placements do not depend on Carla, so Ana keeps everything. The ancestor and its authored changes stay. |
| File with two cards from two signers | two observations with their own streams | Each card matches only its own stream. |
| Adopt a local relative | one transaction: ancestor (or the chosen one), binding, endpoint, publication from the local row's stored observation, local row superseded | The local history stays. A manual local relative becomes an authored baseline. |
| Keep local | binding with `ancestor_id` null | The stream never asks again on this profile. |

Lock order for every writer: the `document` row first (`for no key update`), then `family_ancestor` rows in id order. A move and an approval on the same file then run one after the other, and the second one sees the first one's result.

## 6. Review flow

There are four kinds of review item for this flow:

- `family_link`: first contact of a tagged resource, or a moved file whose destination has no binding.
- `family_change`: a changed version of a bound stream.
- `family_conflict`: the resolver reports a conflict that nobody resolved, for example after a chosen source was retracted.
- `family_adopt`: a suggestion to share a local relative.

The payload holds `observation_id`, `generation`, `suggested_ancestor_id` and `digest_seen`. It also holds a diff for display, which approval never reads.

Approval runs in one transaction:

1. Lock the document, then the suggested ancestor.
2. Check that generation `g` is still open, the document is active and on the item's profile, and the observation belongs to that document. If not, close the item as "file moved or retracted".
3. Check that the approver can open the document. If the approval changes facts, also check that the approver can edit the ancestor. Accepting with no change in facts needs no editor right. The message `MOVE_EDITOR_REQUIRED_MESSAGE` keeps this rule.
4. Check the binding. If the profile now binds the stream to a different ancestor, or the suggested ancestor is gone, the item stays open and shows the new state. Approval never falls back to creating an ancestor.
5. Resolve the ancestor now. If its digest differs from `digest_seen` on a unit that the item touches, return 409 with the new diff.
6. For each unit where the observation differs from the current value, the approver picks one of three options:
   - Take it. For the same stream, nothing more is written, because the newest version wins. For another stream, write a `choose`.
   - Keep the current value. Write a `set` with the current value.
   - Type a value. Write a `set`.
7. Write the binding if there is none, the endpoint if there is none (`link_kind = 'file'`), the publication and the authored changes. Close the item.

A comparison reads only observations from documents that the approver can open (invariant 9).

## 7. Coexistence with v1.0.4 local matching

The local path does not change. `resource_versions` keeps the v1.0.4 SQL for local relatives (`ancestor_id is null`) and for the seven other tables: `observation`, `condition`, `medication_statement`, `allergy`, `immunization`, `procedure` and `encounter`. The split's parity suite stays and runs on every stage. The importer adds one write on the local path: it stores the observation. No local read uses it.

Two known v1.0.4 behaviours stay as they are, and each has its own issue. The first is the issuer collision of one signer with several Patient identifiers. The second is the Observation match on the last segment of a reference. The shared path does not inherit either one, because its streams use the full resource id and the Patient identity.

## 8. Migration from the split's manual sharing tables

After the split, the database holds `family_ancestor`, `family_ancestor_revision`, `family_ancestor_editor`, `family_ancestor_document` and endpoint rows in `family_member`. One migration does this:

1. It creates the tables and views in section 5.
2. It sets `link_kind = 'manual'` on every endpoint, because every existing link was made by a person.
3. For each ancestor, it turns the current revision's facts into one change set of authored `set` operations, one for each non-empty unit. Each operation keeps the revision's `changed_by` and `recorded_at`, and the reason is `baseline`.
4. It keeps `family_ancestor_revision` as read-only history: a trigger refuses new rows after the switch. Readers move to the resolver in stage 1. The `revision_id` column is dropped at the end of that stage.
5. It keeps ancestor ids, editor lists, attachments and citations.

The migration test resolves every ancestor in the fixture databases and compares the result with the old `hydrate` output. They must be equal.

PR #298 never shipped, so only development databases hold its receipt columns. For those, the migration rebuilds an observation only from a receipt whose file still exists and is active. Every other revision becomes an authored baseline.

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
    documents: BTreeMap<DocId, Doc>,           // profile, active, generation, cards
    placements: Vec<Placement>,                // doc, generation, profile, open
    observations: BTreeMap<ObsId, Obs>,        // doc, locator, stream or none, content, facts
    bindings: BTreeMap<(ProfileId, Stream), Option<AncestorId>>,
    publications: Vec<Pub>,                    // obs, generation, profile, ancestor, seq
    authored: Vec<Authored>,                   // ancestor, seq, unit, op
    endpoints: BTreeMap<(ProfileId, AncestorId), Endpoint>,  // manual or file, unlinked
    open_items: BTreeMap<ItemId, Item>,
}
```

Its own naive `expected_facts` and `expected_links` functions implement sections 5.3 and 5.4 again. They do not call `resolve`.

### 10.2 Operation alphabet

`proptest` generates sequences of up to 30 steps over a small universe. The universe has three profiles (Ana, Bruno, Carla), two signers, two Patient identifiers, three resource ids, few distinct values and one foreign household's tag. The small universe forces collisions. The operations are:

- `Import { profile, cards: Vec<Card { signer, verified, patient, resources }>, tagged }`, which includes multi-card files, keyless cards and reused ids
- `Replay { doc }` and `CopyAsNewDocument { doc, profile }`
- `Approve { item, choices, typed_values }`, `Reject { item }`
- `ManualEdit { ancestor, unit, op }`, `Release { ancestor, unit }`
- `Link { ancestor, profile }`, `Unlink { ancestor, profile }`
- `Move { doc, to }`, including chains and a move back
- `Retract { doc }`, `Reupload { doc }`
- `DeleteProfile { profile }`
- `SetSensitive { doc }`
- `Adopt { local_member, ancestor }`, `KeepLocal { item }`

### 10.3 Assertions after every step

1. No two visible links share `(profile_id, ancestor_id)`. No open binding names two ancestors.
2. The visible links of each profile equal `model.expected_links`.
3. The resolved facts of each ancestor equal `model.expected_facts`, value and provenance.
4. Each provenance entry points at a row of `family_eligible_publication` or at an authored change.
5. A replay of every active file and of every active card on its own adds no row and no review item.
6. Each open item either approves as the model predicts or reports stale. No approval writes to an ancestor other than the model's.
7. Each authored value is present exactly as in the model.
8. `family_ancestor_sensitive` equals `Resolved::sensitive`. A user without sensitive access reads no fact, citation or comparison from a sensitive file.
9. An as-of read at the time of each earlier step equals the model's snapshot at that step.
10. `resolve` with shuffled inputs gives the same output.

Each CI run checks 256 sequences, and a nightly job checks 10,000. Failing seeds are shrunk and saved in `proptest-regressions/`. The regression set starts with one hand-written seed for each case in section 1.

### 10.4 Concurrency tests

These are separate from the model and use two connections:

- move against approval
- retract against approval
- two first imports of one stream on one profile
- a manual edit against an approval with edits on the same unit
- a failure injected before commit

Each must end in a state that the model accepts for one of the two serial orders.

### 10.5 Positive controls

Each control proves that the model test can fail. A test-only switch, `OWNHEALTH_MUTANT`, swaps in a broken part: the resolver reads it, and the test harness replaces the view in the test database. A CI job, `family-model-mutants`, runs each mutant with the regression seeds and 256 random sequences. It passes only if each mutant fails.

| Mutant | Broken part | Assertion that must fail |
|---|---|---|
| M1 placement join | `family_eligible_publication` joins on `document_id` only, with no generation and no `closed_at` | 2 and 3: a moved file still feeds Ana, or an old approval revives after a move back |
| M2 signer scope | The stream key drops `patient` | 1 and 3: two Patients' cards from one signer merge into one relative |
| M3 manual precedence | File values apply after authored values | 3 and 7: a retraction or a move undoes a person's edit |
| M4 replay rank | The version rank uses the newest acceptance | 3: a re-upload of an old version replaces a newer correction |
| M5 approval fallback | A stale target falls back to a new ancestor | 1 and 6: a second Rosa appears |

M1, M2 and M3 are required before stage 3 merges. M4 and M5 are added in the stages that build those parts.

## 11. Costs

- Reads do more work. A family list resolves every visible ancestor. One household has tens of ancestors with a few inputs each, so one batched query per list is the plan. We measure the family list and the export on a household with 200 ancestors and 20 inputs each. If the p95 server time goes over 100 ms, we add `family_ancestor_resolved (ancestor_id, input_digest, resolved jsonb)`. A read computes the digest in SQL and uses the cache row only when the digests are equal, so it cannot serve a stale value.
- Review gets more work. Disagreements between sources need a person, and the UI must show each unit with its sources side by side.
- Identity stays a human decision. The schema guarantees one link for each known identity. Two records with too few identifiers still need a person to say whether they are the same ancestor.

## 12. Staged delivery

Each stage merges on its own and keeps the product working.

| Stage | Scope | Estimate |
|---|---|---|
| S0 | The `resolve` crate module, the reference model and the `proptest` harness, run against the model only. The resolver's unit tests. | 1 week |
| S1 | Schema, views, the migration of manual sharing to authored baselines and manual links. Every reader of shared facts moves to `current`: family view, export, MCP and access views. Parity of old and new reads. No change that users see. | 1.5 weeks |
| S2 | FHIR, SMART Health Card and Link intake into observations, streams, routing, bindings, tagged imports, the `family_link` and `family_change` reviews, replays and copies. A document with publications cannot move yet, as the split's card guard already refuses today. | 1.5 to 2 weeks |
| S3 | Placement generations for move, move back, retract, re-upload and profile deletion. The model test against PostgreSQL with the full alphabet. Mutants M1 to M3 in CI. The move guard goes for shared publications. | 1 to 1.5 weeks |
| S4 | Conflict review, source choices, adopt and keep-local in the UI and MCP | 1 week |
| S5 | C-CDA Family History Organizer mapping | 3 to 4 days |

The total is about seven to eight weeks for one engineer. A seven-day estimate covers only the wiring of S1 to S3. It leaves out the reader migration, the database-backed model suite, the review UI and C-CDA. In PR #298, each lifecycle path also cost at least one review round, and we expect the same here, although each round should be shorter.

## 13. Open questions

1. **Merging two ancestors.** Two profiles can create two ancestors for one person before any binding joins them. Do we need a merge operation (an authored "same as" that joins their inputs) in the first release?
2. **Removing sensitivity.** Can a person remove a sensitivity tag that a file set? D9 says no for now.
3. **Retention on profile deletion.** Publications vanish with the deleted profile's placements. Should their facts survive as authored baselines on ancestors that other profiles still see?
4. **Plain FHIR uploads.** Do `fhir_base` namespaces group versions, or do they stay one support per observation?
5. **A source that says the relative is alive.** A shared ancestor is deceased. A resource that says otherwise could raise a conflict, or it could go to the local path. Which one?
6. **Rights for automatic republication on a move.** Section 5.7 lets a mover who is not an editor republish identical versions onto a binding that already exists. Is that acceptable?
7. **The cache threshold.** Is 100 ms at p95, measured on the MacMini build box, the right trigger?
8. **Trusting a SMART signer.** We verify the card's signature against the key set of its `iss`. Do we also require the `iss` to appear in a trust directory before we call it verified?

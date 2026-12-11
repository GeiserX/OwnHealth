### Added

- A shared relative can now be built and kept in the browser alone. In the Family History drawer you can share a deceased relative with the household, give a birth or death date as a year, a month or a whole day, and add places and notes. A shared relative opens a panel with five parts: who may edit it, which profiles show it, where each fact comes from, the relative's files, and its change history.
- The creator of a shared relative can show it on another household profile and let that person edit it. Each fact can carry claims: reported, documented by one of the relative's files, or disputed. When files disagree on a fact, the panel lists every value and you pick one.
- When someone else saved the same relative first, the drawer keeps both sets of changes. It asks only about the fields you both changed.
- Agents can read the same evidence (`get_family_history` views `evidence` and `revisions`) and propose claims through review (`propose_change` with `family_claim`).
- Profile exports include the claims in `ownhealth/family_claim.ndjson`.

### Fixed

- **Genome: the answers about a child no longer show that a result is hidden (#561).** `withheld.minor_rule` was the number of findings that the minor rule keeps back, counted after the filters. Asking about one gene could show that the child has a hidden result in it. The field is now 1 for every minor and 0 for everyone else. The Genome page shows one fixed note without a number. The list of ClinVar changes, the list of withdrawn findings and the gene boxes no longer give a hidden result away. A hidden finding asked for by its id gets the answer of an id that does not exist. An agent reads the reason `none_or_withheld` for a gene without a call that it may see: no call, or one that the rule keeps back.
- **Inbox: a ClinVar alert about a result that the minor rule hides no longer shows (#561).** The guardian could not act on it, and it said that the child has a hidden result. It is left out of the inbox, of every count and of the health status. This includes alerts that are already in the inbox. Nothing is deleted: the alert shows when the person comes of age. An adult's alerts do not change.
- **Imports: the result of a child's genome import and the answer to a retraction no longer count hidden results (#561).** The import job named how many facts the file holds, and the retraction listed the ids of hidden findings. For a minor the job now names the document only, and the retraction names only the findings that show. The hidden findings are still retracted.

### Changed

- **The `state_hash` of a minor's health status changes once with this version (#561).** The number of hidden findings is no longer part of the status. An agent that watches the hash sees one change for each minor, without new data behind it.

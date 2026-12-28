### Fixed

- **A denied claim gives no visit prompt in more cases.** A claim that says "Claim denied. Do not bill the patient." counts as denied now, and so does one whose denial is only in its payment status. A claim that was denied only in part still counts as a visit, also when it says "Denied in part". When the payment status says that the claim was paid in full or in part, the visit counts. A denied line in the text or a denial reason no longer hides it.
- **A claims file that cannot be read is no longer silent.** The Due list and the document gaps say that the check for visits was not possible. Only a person who may open the claims sees this.
- **The notice on a doctor summary looks only at the records on that summary.** A correction of another record from the same imported file no longer raises it. A flag, a calculated value or a rule on the summary does not name its record, so there any correction from the same file still counts.
- **A closed passkey prompt is no error on the questions sheet and the doctor summary page.** The page stays as it was.
- **The switch for visit prompts shows its saved state while a first import runs.** The connection list is read again after the change. When that fails, the list stays and says so until it can be read.

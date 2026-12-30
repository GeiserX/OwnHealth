### Fixed

- **A DICOM disc, a Gadgetbridge export, the inbox folder, Paperless, the mailbox, the US provider directory and the ClinVar check wait for disk space too.** Until now each of them turned a full disk into another error: the disc import gave up after a few tries, a Gadgetbridge export counted as unreadable, a file of the inbox folder could be put aside as failed, and a mailbox or directory run ended as done with some of its items missing.

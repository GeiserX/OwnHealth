### Fixed

- **A file that OwnHealth cannot read no longer stays on your disk.** This happened in two cases. A mail from an allowed sender could bring an attachment that no import reads. Health Auto Export could send something that is not its JSON. In both cases OwnHealth kept a copy that no screen showed. It now removes that copy. A mail is still kept whole, with its attachments. A file that one of your documents or a waiting import uses stays. Copies that earlier versions left behind are not removed.

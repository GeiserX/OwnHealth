### Fixed

- **A result is no longer stored twice when it is corrected while a new version of it is being approved.** When one person approved a result from a reviewed file while another was correcting the stored one, both could stay as current results of the same day. The approval now looks again until nothing changes any more: it keeps the correction when the file brings the same result, and replaces it when the file brings an update. If the result keeps changing, the approval stores nothing and says so, and the row waits in review as before.

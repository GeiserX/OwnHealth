### Fixed

- **A restore works on a server whose new folders are writable by a group.** With a umask of 002, OwnHealth made its blob folder writable by the user's group. A restore then refused that folder: "the blob store folder is group-writable". OwnHealth now makes the folder so that only its own user may write it, whatever the umask. The Docker image has a umask of 022 and was not affected.
- **An existing folder keeps its mode.** If a restore still names your blob folder as group-writable or world-writable, run `chmod go-w` on it once.
- **The couple view names only the way to a figure that exists.** When one of two carrier results was unconfirmed, the row said that a clinical carrier test could confirm it. OwnHealth cannot record such a test, so the figure would never have come. The row now names sequencing alone, in all seven languages. The advice to do a clinical carrier test first stays beside the result.

### Fixed

- **A page read again leaves no old file behind.** When OwnHealth reads a page again and finds other words, for example with OCR after an empty text layer, it now removes the file with the earlier words. The file stays while another record still names it.
- **A record that a connection brings again leaves no old file behind.** When you move a connection's file to another profile and the connection brings the same records again, OwnHealth now removes the first profile's copy of the old file. The moved file stays with its new profile.

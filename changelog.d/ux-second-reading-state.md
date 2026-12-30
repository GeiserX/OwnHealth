### Fixed

- **A device export whose readings could not be read again no longer shows as imported (#686).** When you withdraw or move an export, OwnHealth reads the other exports of that kind again, or the moved one. If that reading failed, the Documents page still said "Imported" while readings were missing. It now says "Queued" until the reading is done and "Failed" when it could not be done, and tells you to upload the same file again.

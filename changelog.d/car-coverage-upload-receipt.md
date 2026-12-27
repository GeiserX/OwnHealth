### Added

- **An upload now gives a receipt.** Each file says what happened: imported, waiting for review, already imported, nothing imported, failed, still running, or result not shown here. A file is called imported only when its import saved at least one entry. It also says what to do next, with a link to the document where you may open it. The totals say how many entries the import counted, with the rows it left out beside them where the result names them, and a repeated file counts once. When an import gives no count, or leaves scanned pages out of it, the receipt says so. A FHIR, C-CDA or Apple Health file that was imported before is still shown as imported, with the counts of its first import.
- **A failed file can be sent again from its row.** If the file is already stored as a document, such as a PDF or a photo, the row links to the reason instead. The next document to review is one click away.
- **A file sent again while its first import runs** shows what that import does.
- **An upload that still runs, or has a failed file, stays below a newer one** with its own totals until it is settled. After you send its file again, the answer stays there until the next upload.
- **Files that were left out are listed with the reason**, both the ones a folder upload leaves out and the ones of a refused upload.

### Fixed

- **The upload panel no longer reads its whole table aloud each time it checks the imports.** A screen reader hears when the files are sent and the totals at the end.
- **The same file picked twice in one upload** no longer breaks the list of files.

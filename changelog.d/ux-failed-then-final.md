### Fixed

- **A failed import that was saved after all.** The server first says that an import failed, and shortly after gives its final answer. Import & review, the Overview and Imaging stopped at the first answer. So a file could stay "failed", with an offer to send it again, although its entries were saved. Now these pages show the failure at once, keep asking, and then show the final answer. The review total is read again at that point, so it counts the item that explains the failure.
- **First steps after a failed import.** While the reason was not filed yet, the Overview could say that the file was stored. Now it says that the import failed.

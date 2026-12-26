### Changed

- **OCR opens a scanned PDF once.** The `-ocr` image read, decrypted and opened the whole file again for every page of a scan. It now does that once per reading and still renders one page at a time. Page images and results stay the same.

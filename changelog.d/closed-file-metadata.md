### Security

- **A file that you may not open shows no size and no digest (#599).** The document details, the genome file list, the access log, the list of released mail, the agent tool `get_source` and the ZIP export gave them to a reader who may see that a genome file exists but may not open it. A reader who may open the file still gets them. Known limit: the list of released mail still shows the size of an attachment that was already stored as a file before the release.

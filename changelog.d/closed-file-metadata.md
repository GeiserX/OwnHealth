### Security

- **A file that you may not open shows no size and no digest (#599).** The document details, the genome file list, the access log, the list of released mail, the agent tool `get_source` and the ZIP export gave them to a reader who may see that a genome file exists but may not open it. A reader who may open the file still gets them. The list of released mail shows the size of an attachment only when the release made a file of it that you may open. An attachment that was already stored, or that became no file, shows no size there. The document details still show it.

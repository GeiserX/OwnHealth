### Security

- **A correction no longer removes a sensitive label by leaving it out.** When a program corrected a medicine, a condition or another clinical record through the API and did not send `sensitivity`, the new version was stored without the label, and a reader without access to sensitive data could read it. The new version now keeps the label. A program that wants to take the label off must send an empty list, `"sensitivity": []`. The app always sent the field, so nothing changes there (#638).

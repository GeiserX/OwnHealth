### Security

- **A sensitive result stays sensitive when a new version replaces it.** Accepting an amended report or an update from the source stored the new value without the sensitive label of the old one, so the result and the file that prints it opened to people and agents without access to sensitive data. Every new version now keeps the labels of the one it replaces, also when that one was withdrawn before the update was accepted. Results replaced before this update are not changed (#618).

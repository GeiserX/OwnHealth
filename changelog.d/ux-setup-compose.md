### Fixed

- **The setup script reads the port and project name the way Compose does.** It parsed `.env` by hand, so a value written as `OWNHEALTH_HTTP_PORT=${PORT:-8080}` made it wait on a port that does not exist and create the keyring folder under the wrong name. It now asks `docker compose config` for the project name and base URL, and `docker compose port` for the port the app really published. (#451)

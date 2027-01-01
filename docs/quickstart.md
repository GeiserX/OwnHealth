# Quick start

From nothing to your first lab report in OwnHealth, on one machine, in about ten minutes. For a homelab with HTTPS, a real name and backups, follow [deploy/README.md](https://github.com/GeiserX/OwnHealth/blob/main/deploy/README.md) afterwards.

## What you need

- Docker with Compose v2.
- About 1 GB of free RAM for the app and Postgres, and disk for your documents.
- A browser on the same machine. Passkeys need `localhost` or HTTPS.

## 1. Start it

```sh
git clone https://github.com/GeiserX/OwnHealth.git
cd OwnHealth
bash scripts/setup.sh
```

`scripts/setup.sh` does every step below and then waits until the app answers. It never replaces a secret that is already set, so it is safe to run again. `bash scripts/setup.sh --no-start` prepares without starting. On a Mac, clone under your home folder: Docker Desktop and colima share only that folder by default, and a folder elsewhere fails with "bind source path does not exist".

The same steps by hand:

```sh
git clone https://github.com/GeiserX/OwnHealth.git
cd OwnHealth
cp .env.example .env
openssl rand -hex 32     # paste as OWNHEALTH_DB_PASSWORD in .env
openssl rand -hex 32     # paste as OWNHEALTH_APP_DB_PASSWORD in .env
openssl rand -hex 48     # paste as OWNHEALTH_SECRET_KEY in .env
mkdir -m 700 secrets && openssl rand -base64 32 | tr -d '\n' > secrets/secrets_key && chmod 644 secrets/secrets_key
                         # seals every profile's files and inbox secrets: keep a copy with your backups
mkdir -p inbox keyring/ownhealth   # the watched folder, and the profile keys: never version keyring/
docker compose run --rm --no-deps --user 0 --cap-add CHOWN --cap-add FOWNER --cap-add DAC_OVERRIDE --entrypoint sh app -c 'chown 10001:10001 /inbox && chown -R 10001:10001 /keyring && chmod 700 /keyring'
                         # the app runs as user 10001: this gives it both folders. It works on Linux,
                         # Docker Desktop and colima, where `sudo chown` on the Mac never reaches the VM
docker compose up -d
```

`keyring/ownhealth/keyring.json` holds every profile's key, and backups do not hold them. Keep exactly one copy of it off the machine, never versioned, and overwrite it after each backup that succeeds. After a profile delete, overwrite the copy only after the next backup succeeds, so the copy never holds the deleted key. Without it, you can restore the records, and files encrypted with missing profile keys stay unreadable. [deploy/README.md](https://github.com/GeiserX/OwnHealth/blob/main/deploy/README.md) explains why under "The keyring".

The app moves each file it imports from `inbox/` to `inbox/.done/`. If it cannot write there, the folder inbox shows as failing.

Compose pulls `drumsergio/ownhealth` and `postgres:17.11`. Before the first release there is no image to pull, so Compose builds it from the source tree; that takes a few minutes.

Check that it runs:

```sh
docker compose ps -a                     # app and db: healthy; admin: exited (0)
curl -s http://localhost:8080/readyz     # {"status":"ready"}
```

When the app cannot keep the profile keys, for example because another user owns the `keyring/ownhealth` folder or others may write it, `/readyz` answers 503 `keyring_unusable` and `docker compose ps` shows the app as unhealthy. `docker compose logs app` names the folder and the cause. Run the `chown` command above again, then `docker compose restart app`. Until then, the app still shows your records, and uploads fail with a message that the administrator must act. When the database has migrations newer than the app binary, `/readyz` answers 503 `schema_newer` and the older app refuses to start.

`admin` is a one-shot container: it runs the migrations as the database owner `ownhealth`, gives the app its own role `ownhealth_app`, and exits. The app connects as `ownhealth_app`, which can add to the audit log but not change or delete it.

`ownhealth migrate` runs only as the owner of the database and stops with an error for any other role, a superuser included. The owner can replace anything in schema `public`, so migrations run by another role would leave the audit chain trusting objects the owner can swap.

The app listens on `127.0.0.1:8080` only. Nothing on your network can reach it until you put a reverse proxy in front.

## 2. Create your account

Open http://localhost:8080. The first visit asks for your name and language and creates the household, your login and your own profile, with you as owner. Register a passkey, then print or save the recovery codes it shows. They are the only way back in if you lose the passkey.

## 3. Import a lab report

1. Open **Import & review** and drop a lab report PDF on it, or pick the file.
2. Values the importer is sure of are saved at once, each linked to its page and position on the page. A value is sure only when every check passes and the lab layout or code is known.
3. Everything else waits in the review queue. The page is on the left with each value boxed, the extracted rows on the right. Accept, fix or reject each row. "Accept all" takes only the rows that passed every check.
4. Open **Health at a glance**. Each body system shows OK, Watch, Out, Stale or No data, with the date of the newest value.

Other sources work the same way: a FHIR or IPS bundle, the Apple Health export (a ZIP), and the `genome-facts.json` that [OwnGenome](https://github.com/GeiserX/OwnGenome) writes.

To have reports arrive without an upload, open **Inbox** and add a mailbox, the watched folder, Paperless-ngx or a phone. The [recipes](recipes/README.md) walk through each one. Mail from a sender you have not allowed waits in quarantine, unread, until you release it.

## 4. Connect an agent

Open **MCP & access**, create a token, choose the profiles and scopes, and copy it. It is shown once. Then:

```sh
export OWNHEALTH_PAT=oh_pat_...
claude mcp add --transport http ownhealth http://localhost:8080/mcp \
  --header "Authorization: Bearer ${OWNHEALTH_PAT}"
```

Ask Claude Code "how is my health right now?". It calls `get_health_status` and cites a `src` id for every value. The tools, scopes and limits are in [mcp-tools.md](mcp-tools.md).

## 5. Look around with the demo family first

To see every screen with data before you import your own, start a throwaway copy with the synthetic Rivera family:

```sh
mkdir -p keyring/ownhealth-demo
docker compose -p ownhealth-demo run --rm --no-deps --user 0 --cap-add CHOWN --cap-add FOWNER --cap-add DAC_OVERRIDE --entrypoint sh app -c 'chown 10001:10001 /inbox && chown -R 10001:10001 /keyring && chmod 700 /keyring'
OWNHEALTH_DEMO=1 OWNHEALTH_DEV_AUTH=1 OWNHEALTH_HTTP_PORT=8081 docker compose -p ownhealth-demo up -d
```

Open http://localhost:8081. It needs the same `.env` as step 1 and runs beside your real install, with its own volumes and keyring folder.

`OWNHEALTH_DEV_AUTH=1` logs every visitor in as the first owner. Never set it, or `OWNHEALTH_DEMO`, on an install that holds real data. Remove the demo with `docker compose -p ownhealth-demo down -v`.

## Optional features

These are off in a new install. A page whose feature is off says so before you fill in a form or pick a file, and names the settings below. Set them in `.env` (`.env.example` explains each), then run `docker compose up -d`.

| Feature | Settings in `.env` | More |
|---|---|---|
| Share links to a doctor, and the online emergency card | `OWNHEALTH_SHARE_URL`: the public https address of a tunnel that serves only the link routes | [Sharing a summary](https://github.com/GeiserX/OwnHealth/blob/main/deploy/README.md#sharing-a-summary) |
| Reading scans and photos (OCR) | `COMPOSE_PROFILES=ocr` and `OWNHEALTH_OCR=1` | [Inboxes and OCR](https://github.com/GeiserX/OwnHealth/blob/main/deploy/README.md#inboxes-and-ocr) |
| Medical imaging: CDs and zips of DICOM images, with a viewer | `imaging` in `COMPOSE_PROFILES`, `OWNHEALTH_ORTHANC_URL=http://orthanc:8042` and `OWNHEALTH_ORTHANC_PASSWORD` (the output of `openssl rand -hex 32`) | the comment above the `orthanc` service in `compose.yaml` |
| Oura, Whoop, Polar and Withings | `wearables` in `COMPOSE_PROFILES`, and the three secrets in `openwearables.env` | [Wearables](https://github.com/GeiserX/OwnHealth/blob/main/deploy/README.md#wearables) |
| Login with your own OpenID Connect provider | `OWNHEALTH_OIDC_ISSUER`, `OWNHEALTH_OIDC_CLIENT_ID`, `OWNHEALTH_OIDC_CLIENT_SECRET` | `.env.example` |

Several profiles go on one line, such as `COMPOSE_PROFILES=ocr,imaging`: a second `COMPOSE_PROFILES` line replaces the first. The watched folder needs no setting: `compose.yaml` mounts `./inbox`.

## Day to day

| Task | Command |
|---|---|
| Logs | `docker compose logs -f app` |
| Stop | `docker compose down` (your data stays in the volumes) |
| Update | set the new version in `compose.yaml`, then `docker compose stop && docker compose pull && docker compose up -d`. Read [UPGRADING.md](https://github.com/GeiserX/OwnHealth/blob/main/UPGRADING.md) first |
| Back up | [deploy/README.md](https://github.com/GeiserX/OwnHealth/blob/main/deploy/README.md#backups) |
| Delete everything | `docker compose down -v` (removes the volumes: all records and documents) |

For an off-site copy of your encrypted restic backups, longitudinal health exports and lab PDFs, **[pCloud](https://partner.pcloud.com/r/159820)** offers encrypted cloud storage with lifetime and annual plans (encrypt files locally first, or use restic's built-in encryption).

<sub>Some links above may be affiliate links — if you use them, the author may earn a small commission at no extra cost to you, which helps keep OwnHealth maintained.</sub>

## Good to know

- OwnHealth keeps records and shows values with the formulas and sources they come from. It is information, not diagnosis.
- Only synthetic data belongs in bug reports and pull requests. See [CONTRIBUTING.md](https://github.com/GeiserX/OwnHealth/blob/main/CONTRIBUTING.md).
- What we protect, and from whom: [design/security-privacy.md](design/security-privacy.md#3-threat-model).

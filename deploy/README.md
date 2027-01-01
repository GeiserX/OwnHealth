# Deploy, back up, restore

This folder holds the homelab setup and the backup recipe. For a first look on one machine, use the plain [compose.yaml](../compose.yaml) and the [quick start](../docs/quickstart.md) instead.

| File | What it is |
|---|---|
| [compose.homelab.yaml](compose.homelab.yaml) | The app, Postgres 17 and Caddy with HTTPS, and the `ocr` worker and the Open Wearables sidecar when those profiles are on. Secrets are files, the containers are read-only |
| [db/app-role.sh](db/app-role.sh) | Gives the app its own database role, which owns no table and cannot rewrite the audit log |
| [db/ow-role.sql](db/ow-role.sql) | Gives the Open Wearables sidecar (`wearables` profile) its own database, and a role that cannot open the health database |
| [Caddyfile](Caddyfile) | HTTPS for `OWNHEALTH_DOMAIN`, open to the LAN and a Tailscale tailnet only, and the share listener that answers only the SMART Health Link routes |
| [env.homelab.example](env.homelab.example) | The `.env` for the homelab compose |
| [restic.env.example](restic.env.example) | The `restic.env`: the backup repository and its keys, read by the `admin` service only |
| [restic/backup.sh](restic/backup.sh) | Nightly backup into a restic repository, with retention |
| [restic/restore-test.sh](restic/restore-test.sh) | Restores a snapshot into a scratch database, checks it and reports how old it is |
| [restic/restore.sh](restic/restore.sh) | Restores a snapshot into a fresh stack |

## Homelab setup

You need Docker with Compose v2 and a name for OwnHealth that your devices resolve, such as `health.example.lan`.

```sh
mkdir -p /opt/ownhealth && cd /opt/ownhealth
git clone --depth 1 https://github.com/GeiserX/OwnHealth.git src
cp src/deploy/compose.homelab.yaml compose.yaml
cp src/deploy/Caddyfile Caddyfile
cp src/deploy/env.homelab.example .env        # set OWNHEALTH_DOMAIN
cp src/deploy/restic.env.example restic.env   # set RESTIC_REPOSITORY, and the S3 keys if it needs them
mkdir -p deploy && cp -r src/deploy/restic src/deploy/db deploy/

mkdir -p inbox && sudo chown 10001:10001 inbox   # the watched folder (docs/recipes/scanner-to-folder.md)
mkdir -p -m 700 keyring/ownhealth && sudo chown 10001:10001 keyring/ownhealth   # the profile keys, outside every backup (see Backups)
mkdir -m 700 secrets
openssl rand -base64 32 | tr -d '\n' > secrets/db_password
openssl rand -base64 32 | tr -d '\n' > secrets/app_db_password
openssl rand -base64 48 | tr -d '\n' > secrets/secret_key
openssl rand -base64 32 | tr -d '\n' > secrets/restic_password
openssl rand -base64 32 | tr -d '\n' > secrets/secrets_key     # seals the profiles' files and inbox secrets
chmod 644 secrets/*                           # the containers run as their own users; the folder stays 700
mkdir -m 755 secrets/imaging                  # the app mounts it; the imaging profile's password goes here

docker compose up -d
docker compose run --rm admin restic init     # once, creates the backup repository
```

Open `https://<OWNHEALTH_DOMAIN>` and create the first account with a passkey. Write down the recovery codes.

**Two database roles.** `ownhealth` owns the tables. The one-shot `admin` service connects as it, runs the migrations, then runs `db/app-role.sh`, which creates `ownhealth_app` and grants it SELECT, INSERT, UPDATE and DELETE on every table except UPDATE, DELETE and TRUNCATE on the audit log. The app connects as `ownhealth_app` and waits for `admin` to finish. It owns nothing, so it cannot disable the audit log's trigger or alter a table. The backup scripts run in `admin` too, because a restore needs the owner. Only `admin` reads `restic.env`, so the app, the process that faces the network, never holds the keys to the backups. An older install has `RESTIC_REPOSITORY` and the S3 keys in `.env`; it keeps working, and moving those lines into `restic.env` takes them away from the app.

**Store the restic password in your password manager now.** The backup is encrypted with it and it is not inside the backup. Without it, the backup cannot be read.

**Store `secrets/secrets_key` there too.** Each profile's documents and genome files are encrypted under that profile's own key, and those keys are encrypted under this one. It also encrypts the passwords and tokens OwnHealth keeps for its inboxes (an IMAP password, a Paperless or Nightscout token, PDF passwords). The backup holds all of them only in encrypted form, so without this key the backup cannot be read. OwnHealth refuses to start without it. This key is the only one you keep in the password manager. The profile keys stay in `keyring/ownhealth/keyring.json`, never in the password manager and never in a backup (see "The keyring" under Backups).

**HTTPS.** Caddy gets a certificate on its own when `OWNHEALTH_DOMAIN` is a public DNS name. For a name only your LAN knows, put `tls internal` in the site block of the Caddyfile and trust Caddy's root certificate on your devices, or use a Caddy build with your DNS provider's challenge plugin. Passkeys need HTTPS on a real name, so plain HTTP on an IP address does not work past the first look.

**Who can connect.** The Caddyfile answers 403 to every address outside the private ranges and the Tailscale range `100.64.0.0/10`. Keep it that way unless you mean to put health data on the public internet. The check works only if Caddy sees the real client address. Rootless Docker, and Docker's userland proxy for IPv6 clients when the compose network has no IPv6, hand Caddy a private gateway address instead, so every client passes. On such a host, or one with a public address, also close ports 80 and 443 (TCP and UDP) to the internet in the host firewall or the router, and check from outside that the name does not answer. The claude.ai connector is the one case that needs a public endpoint: [its recipe](../docs/recipes/claude-connector.md) opens only the four paths it uses and keeps the rest behind a login.

**Your own reverse proxy.** If one already runs on the host, drop the `caddy` service, give `app` a port such as `127.0.0.1:8080:8080`, and point your proxy at it. Set `OWNHEALTH_BASE_URL` to the HTTPS address people open.

## Sharing a summary

A person can share a scoped summary with a doctor through a SMART Health Link: a link, or its QR code, plus an optional PIN. The doctor's viewer fetches the summary from your instance, so the link routes must answer from the internet while the rest of OwnHealth stays on your network. Sharing is off until you set it up.

1. Caddy listens for the links on port 8090 inside its container. Compose publishes it on `127.0.0.1:8090` of the host, never on the network. Set `OWNHEALTH_SHARE_PORT` in `.env` if 8090 is taken on the host.
2. Point a tunnel on the same host at the share port: 8090, or the `OWNHEALTH_SHARE_PORT` you set in `.env`. Compose reads `.env`, but your shell does not, so if you changed the port, run `export OWNHEALTH_SHARE_PORT=<port>` first. With Tailscale Funnel: `tailscale funnel --bg ${OWNHEALTH_SHARE_PORT:-8090}`. With Cloudflare Tunnel: a public hostname whose service is `http://localhost:<port>`, with that same port. Never point it at the app or at port 443. The tunnel must add its own hop to `X-Forwarded-For`, so the connecting address comes after any value the client sent. A tunnel that passes the client's header through unchanged lets a recipient write any address into the access log. Tailscale Funnel and Cloudflare Tunnel are safe. An ssh `-R` forward or a raw TCP tunnel is not.
3. Set `OWNHEALTH_SHARE_URL` in `.env` to the https address the tunnel gives, such as `https://share.example.org`. The app refuses to start with an http address, except one on localhost, with a user name or password in it, and with anything after the host and port.
4. `docker compose up -d`.

What goes public: `POST /api/shl/<id>` (and its CORS preflight) and `GET /api/shl/<id>/file/<ticket>`, each rewritten to its canonical path. Caddy also serves Open Wearables OAuth when you turn on the [public callback](#wearables). The tunnel answers 404 for other app routes, including `/`, `/login`, `/api`, `/mcp` and `/dicom-web`. A link answers only while it is live and its creator may still share what it carries, and at most 60 times an hour. Locking a category, or narrowing a grant below it, revokes every link that carries it for good: lifting the lock brings none back. The access log the person reads names each recipient's address: Caddy keeps the address the tunnel forwards, and the app trusts that header only from the proxies in `OWNHEALTH_TRUSTED_PROXIES`. The homelab stack sets it to Caddy's own address on the `front` network (`OWNHEALTH_CADDY_IP`).

Check it from outside: `curl -i https://share.example.org/login` answers 404, and a link the app makes opens in a SMART Health Links viewer. To turn sharing off again, remove `OWNHEALTH_SHARE_URL` and run `docker compose up -d`: every link and every file address already handed out then answers 404.

## Inboxes and OCR

Since 0.3.0, documents and device data can arrive without an upload: a mailbox, a watched folder, Paperless-ngx, an iOS Shortcut, Health Auto Export, Nightscout. You add each one in the app, under **Inbox**. The setup for each is in [docs/recipes](../docs/recipes/README.md).

**The watched folder** is `./inbox` next to `compose.yaml`, mounted as `/inbox`. A subfolder per profile slug (`inbox/alex/`) sends files to that person. The app runs as user 10001 and moves imported files to `inbox/.done/`, so the folder must be writable by that user.

**When the disk is full,** a watched folder, Paperless or mailbox source stops at the first item that does not fit. That item and the items behind it wait, also smaller ones. Nothing is lost: they stay in the source, and OwnHealth tries again every 30 to 60 minutes. To end the wait, free space on the server or take that item out of the source: move the file out of the folder, remove the health tag in Paperless, or move the mail to another mail folder.

**OCR for scans and photos** is the `ocr` profile. Add two lines to `.env`:

```sh
COMPOSE_PROFILES=ocr   # starts the `ocr` worker, from drumsergio/ownhealth:<version>-ocr
OWNHEALTH_OCR=1        # the app sends pages without a text layer to it
```

then `docker compose up -d`. The worker is the same program from the image variant that carries the OCR engine (PaddleOCR PP-OCRv5 on ONNX Runtime) and its models, about 75 MB more than the default image (the OCR engine and 13 MB of models). It serves no HTTP and only runs jobs on the `ocr` queue, on the CPU. Turn both lines on together. With only `OWNHEALTH_OCR=1`, scans queue for a worker that never starts. Without the profile, scans wait as pending documents for your own agent ([agent-assisted extraction](../docs/agent-extraction.md)) or for you.

Scans that arrived while OCR was off are not lost: each time the `ocr` worker starts with `OWNHEALTH_OCR=1`, it queues every scan and photo still waiting as a pending document for pages without text, and takes it off the pending list. Pages OCR then cannot read go back on it.

## Wearables

The `wearables` profile runs the Open Wearables sidecar (OW 0.11.0, pinned by digest), which holds the Oura, Whoop, Polar and Withings logins. It publishes no port and sends no usage data. Its own database lives on the same Postgres, and its role cannot open the health database.

**Turn it on.** On an install made before 1.0, get the new files first: `git -C src pull && cp -r src/deploy/db deploy/`, then copy the new `src/deploy/compose.homelab.yaml` over `compose.yaml` and carry over any edits of your own. Then put OW's three secrets in `openwearables.env`, next to `.env`. Never put them in `.env`: every OwnHealth container reads that file.

```sh
for k in DB_PASSWORD SECRET_KEY ADMIN_PASSWORD; do echo "OPENWEARABLES_$k=$(openssl rand -hex 32)"; done > openwearables.env
chmod 600 openwearables.env   # compose reads it, not the containers
```

Then add `wearables` to the `COMPOSE_PROFILES` line in `.env`: `COMPOSE_PROFILES=ocr,wearables` with OCR on, otherwise `COMPOSE_PROFILES=wearables`. A second `COMPOSE_PROFILES` line replaces the first, so OCR would stop. With `wearables` in this line, OwnHealth refuses to start when the callback origin has a form Open Wearables would write differently, and names the setting to correct. Start the stack with `docker compose up -d`.

If you select the profile on the command line, use `OWNHEALTH_OW_ENABLED=1 docker compose --profile wearables up -d`. The flag tells OwnHealth to report wearables as on and check the callback origin at startup. Compose does not pass the CLI profile to the app. The flag alone does not start the sidecar. The profile lasts for that one command only, so repeat the same command, flag and `--profile wearables` included, wherever these steps say `docker compose up -d`; otherwise Compose leaves the sidecar out and it never gets new vendor credentials.

Outside Compose, set `OWNHEALTH_OW_URL` to the private origin of your Open Wearables service, such as `http://ow-app:8000`.

The one-shot `ow-db-init` creates the `openwearables` database and role, then OW migrates its tables. It starts only once the app is healthy. So if `openwearables.env` is missing, or a line in it is empty, only the sidecar stops: OwnHealth keeps running, and `docker compose logs ow-db-init ow-app` names the missing variable. Fix the file and run `docker compose up -d` again.

**Register the vendors.** In OwnHealth, open **Connections → Set up a wearable**. Each provider's guide gives you the redirect URI, the default OAuth scopes and the developer portal. The Compose files set Open Wearables' `API_BASE_URL` to your OwnHealth origin followed by `/ow`. For Oura and Withings, set up the public listener below first. Enter the redirect URI from the guide in the vendor portal. Put the vendor's client ID and secret in `openwearables.env`, then run `docker compose up -d`. If you registered a `localhost:8000` redirect on an earlier install, update it to the new URI in the portal before authorizing again.

**Public callbacks for Oura and Withings.** These vendors require a public HTTPS redirect URI. With the homelab stack, point a tunnel at Caddy's share listener as described in [Sharing a summary](#sharing-a-summary). In `.env`, set `OWNHEALTH_OW_CALLBACK=true` and set `OWNHEALTH_OW_PUBLIC_URL` to the tunnel's HTTPS origin, such as `https://share.example.org`. Use a lowercase host and omit the default port and trailing slash. If the callback origin has another form, the app names the setting to correct: at start with `wearables` in `COMPOSE_PROFILES` or `OWNHEALTH_OW_ENABLED=1`, otherwise in the provider guide. If you are upgrading, update the `src` checkout first (`git -C src pull`), then update the deployed Caddyfile from `src/deploy/Caddyfile` and keep your local access restrictions. Run `docker compose up -d`, then `docker compose up -d --force-recreate caddy` to load the updated file. Copy the new redirect URI from the provider guide and register it. With this switch, the public listener accepts GET on the four vendor callbacks and their result pages. It also answers the HEAD request that Withings sends to the callback when you register it. WHOOP and Polar can use a localhost callback on the OwnHealth port for local setup.

**Create the user and the API key.** The Open Wearables API stays off the network, so this one-off script runs inside `ow-app`. It signs in as the admin account (`admin@admin.com`, or `ADMIN_EMAIL` if you set it in `openwearables.env`, with `OPENWEARABLES_ADMIN_PASSWORD`). It creates an API key and a user, prints the user id, and writes `ow-credentials.json`, readable by you only:

```sh
(umask 077; docker compose exec -T ow-app python - new-user > ow-credentials.json) <<'EOF'
import json, os, sys, urllib.parse, urllib.request
API = "http://127.0.0.1:8000/api/v1"
def post(path, body, token=None, form=False):
    data = urllib.parse.urlencode(body).encode() if form else json.dumps(body).encode()
    headers = {"Content-Type": "application/x-www-form-urlencoded" if form else "application/json"}
    if token:
        headers["Authorization"] = "Bearer " + token
    return json.load(urllib.request.urlopen(urllib.request.Request(API + path, data, headers)))
email, password = os.environ.get("ADMIN_EMAIL", "admin@admin.com"), os.environ["OPENWEARABLES_ADMIN_PASSWORD"]
token = post("/auth/login", {"username": email, "password": password}, form=True)["access_token"]
out = {"admin_password": password, "api_key": post("/developer/api-keys", {"name": "OwnHealth"}, token)["key"]}
if sys.argv[1:] == ["new-user"]:
    out["user_id"] = post("/users", {}, token)["id"]
    print("Open Wearables user:", out["user_id"], file=sys.stderr)
print(json.dumps(out))
EOF
```

Without `new-user`, the script creates only a new API key.

**Connect the vendors.** Print the sign-in link and open it in a browser that can reach the registered redirect URI. Replace `oura` with the provider's ID and use the Open Wearables user ID from the preceding step.

```sh
docker compose exec -T ow-app python -c 'import json, sys, urllib.request; print(json.load(urllib.request.urlopen(f"http://127.0.0.1:8000/api/v1/oauth/{sys.argv[1]}/authorize?user_id={sys.argv[2]}"))["authorization_url"])' oura "OPEN_WEARABLES_USER_UUID"
```

**Link a profile.** Pass `ow-credentials.json` on standard input:

```sh
docker compose exec -T app ownhealth openwearables-connect \
  --profile alex --user "OPEN_WEARABLES_USER_UUID" \
  --admin-email admin@admin.com < ow-credentials.json
```

`--profile` takes the profile's short name, the one its inbox folders use (`alex`), or its id. On success the command prints the user, the profile and the new source. If a step fails, the error names it: the user check with the API key, or the developer sign-in.

Setup turns off providers outside OwnHealth's allowlist. OwnHealth pulls each allowed vendor on its own, one day at a time. The first pull asks for 30 days. Later pulls re-read the seven days before that vendor's last stored day for late uploads and corrections. OwnHealth updates stored readings when they change and archives each distinct payload once. If one vendor's connection ends in Open Wearables, the other vendors keep syncing. The Connections screen names that vendor; reconnect it in Open Wearables. If one vendor's answers cannot be read, that vendor stops at its last stored day and the run names it, while the other vendors keep syncing. If only the re-read of those seven days fails, the run names the vendor, and the vendor still syncs its newer days. The next pull tries those seven days again. A single row that cannot be read is skipped and counted. If you delete the profile, OwnHealth removes its linked Open Wearables user on the next scheduler cycle. It retries if the sidecar is down.

**Sync-gap alerts.** OwnHealth puts a sync-gap alert in the review queue of the profile when a vendor's connection ends in Open Wearables, or when its last sync is older than 20 hours for Polar or 36 hours for Oura, WHOOP and Withings. A vendor that has never synced counts from the first time OwnHealth saw its connection. OwnHealth also puts one there when it cannot read a vendor's new days from Open Wearables for that vendor's window, even while Open Wearables reports a recent sync, and when its own pulls from Open Wearables fail for longer than the poll interval, the retry included. While Open Wearables does not answer, the alert asks you to check that service, not to reconnect a vendor. Only the people who manage the profile see the alert. It closes by itself when sync comes back, or when you switch off or delete the connection. If you remove a vendor's connection in Open Wearables while that vendor is in a gap, its alert stays open until you dismiss it. A vendor you remove while it syncs raises no alert.

Health Auto Export gets the same kind of alert only when you set an interval on it, and it then brings no new readings for longer than that: [When readings stop](https://github.com/GeiserX/OwnHealth/blob/main/docs/recipes/health-auto-export.md#when-readings-stop). A push that arrives without new readings does not count.

**A cleanup Open Wearables refuses.** If Open Wearables refuses the stored key when OwnHealth deletes the user of a deleted profile, OwnHealth stops trying. This happens when the key was revoked, or after a restore. A failed-job item names the user. Make a new key with the script above, without `new-user`, and delete the user with it:

```sh
docker compose exec -T app ownhealth openwearables-delete --user "OPEN_WEARABLES_USER_UUID" < ow-credentials.json
```

If you already deleted that user in Open Wearables, the same command clears it: Open Wearables answers that the user does not exist.

**Registrar los proveedores.** En OwnHealth, abre **Conexiones → Configurar un dispositivo**. La guía de cada proveedor muestra la URI de redirección, los permisos OAuth predeterminados y el portal de desarrolladores. Los archivos de Compose añaden `/ow` al origen de OwnHealth para configurar `API_BASE_URL` en Open Wearables. Para Oura y Withings, configura primero el puerto público como se indica abajo. Registra la URI de la guía en el portal. Añade el id y el secreto del cliente a `openwearables.env` y ejecuta `docker compose up -d`. Si registraste una URI en `localhost:8000` en una instalación anterior, actualízala en el portal antes de volver a autorizar.

**Redirección pública para Oura y Withings.** Estos proveedores requieren una URI de redirección HTTPS pública. Con la instalación homelab, dirige un túnel al puerto de enlaces de Caddy siguiendo [Sharing a summary](#sharing-a-summary). En `.env`, pon `OWNHEALTH_OW_CALLBACK=true` y asigna a `OWNHEALTH_OW_PUBLIC_URL` el origen HTTPS del túnel, por ejemplo `https://share.example.org`. Escribe el nombre del servidor en minúsculas y omite el puerto por defecto y la barra final. Si el origen de la redirección tiene otro formato, la aplicación indica qué variable corregir: al arrancar con `wearables` en `COMPOSE_PROFILES` o `OWNHEALTH_OW_ENABLED=1`, y en la guía del proveedor en otro caso. Si estás actualizando, actualiza primero la copia `src` (`git -C src pull`) e incorpora los cambios de `src/deploy/Caddyfile` al Caddyfile instalado y conserva tus restricciones de acceso. Ejecuta `docker compose up -d` y luego `docker compose up -d --force-recreate caddy` para cargar el archivo actualizado. Copia y registra la URI nueva de la guía del proveedor. Con este interruptor, el puerto público acepta peticiones GET para la redirección de los cuatro proveedores y sus páginas de resultado. También responde a la petición HEAD que Withings envía a la redirección cuando la registras. WHOOP y Polar admiten localhost en el puerto de OwnHealth para la configuración local.

**Crear el usuario y la clave de API.** La API de Open Wearables no está en la red, así que el script de arriba se ejecuta una vez dentro de `ow-app`. Inicia sesión con la cuenta de administración (`admin@admin.com`, o `ADMIN_EMAIL` si lo pusiste en `openwearables.env`, con `OPENWEARABLES_ADMIN_PASSWORD`). Crea una clave de API y un usuario, muestra el id del usuario y escribe `ow-credentials.json`, que solo tú puedes leer. Sin `new-user`, el script solo crea una clave de API nueva.

**Conectar los proveedores.** Muestra el enlace de inicio de sesión con el comando `python -c` de arriba y ábrelo en un navegador que pueda acceder a la URI registrada. Sustituye `oura` por el id del proveedor y usa el id del usuario de Open Wearables creado en el paso anterior.

**Vincular un perfil.** Pasa `ow-credentials.json` por la entrada estándar del comando `openwearables-connect` de arriba.

`--profile` acepta el nombre corto del perfil, el que usan sus carpetas de entrada (`alex`), o su id. Al terminar, el comando muestra el usuario, el perfil y la fuente nueva. Si un paso falla, el error lo nombra: la comprobación del usuario con la clave de API o el inicio de sesión de desarrollador.

La configuración desactiva los proveedores que no admite OwnHealth. OwnHealth sincroniza cada proveedor permitido por separado, día a día. La primera sincronización solicita 30 días. Las siguientes vuelven a leer los siete días anteriores al último día guardado de ese proveedor y solo guardan las filas nuevas. Si la conexión de un proveedor termina en Open Wearables, los demás se siguen sincronizando. La pantalla Conexiones nombra ese proveedor; vuelve a conectarlo en Open Wearables. Si las respuestas de un proveedor no se pueden leer, ese proveedor se queda en su último día guardado y la sincronización lo nombra, mientras los demás se siguen sincronizando. Si solo falla la nueva lectura de esos siete días, la sincronización nombra el proveedor y este sigue sincronizando sus días más nuevos. La siguiente sincronización vuelve a intentar esos siete días. Si borras el perfil, OwnHealth elimina su usuario de Open Wearables en el siguiente ciclo. Si el servicio no responde, vuelve a intentarlo.

**Avisos de hueco de sincronización.** OwnHealth pone un aviso de hueco de sincronización en la cola de revisión del perfil cuando la conexión de un proveedor termina en Open Wearables, o cuando su última sincronización tiene más de 20 horas en Polar o más de 36 horas en Oura, WHOOP y Withings. Un proveedor que nunca se ha sincronizado cuenta desde la primera vez que OwnHealth vio su conexión. OwnHealth también lo pone cuando no puede leer los días nuevos de un proveedor en Open Wearables durante el plazo de ese proveedor, aunque Open Wearables indique una sincronización reciente, y cuando sus propias sincronizaciones con Open Wearables fallan durante más tiempo que el intervalo de sincronización, incluido el reintento. Mientras Open Wearables no responde, el aviso pide revisar ese servicio, no volver a conectar un proveedor. Solo ven el aviso las personas que gestionan el perfil. El aviso se cierra solo cuando la sincronización vuelve, o cuando desactivas o borras la conexión. Si quitas la conexión de un proveedor en Open Wearables mientras tiene un hueco, su aviso sigue abierto hasta que lo descartes. Un proveedor que quitas mientras se sincroniza no genera ningún aviso.

**Una limpieza que Open Wearables rechaza.** Si Open Wearables rechaza la clave guardada cuando OwnHealth borra el usuario de un perfil borrado, OwnHealth deja de intentarlo. Pasa cuando la clave se revocó, o tras una restauración. Un elemento de tarea fallida nombra el usuario. Crea una clave nueva con el script de arriba, sin `new-user`, y borra el usuario con el comando `openwearables-delete` de arriba. Si ya borraste ese usuario en Open Wearables, el mismo comando lo resuelve: Open Wearables responde que el usuario no existe.

The homelab stack trusts forwarded addresses from Caddy's IP on the `front` network. Docker gives the other containers addresses from `OWNHEALTH_CADDY_RANGE` only, so Caddy's fixed address stays free. If that network overlaps with another network, set all three in `.env`: `OWNHEALTH_CADDY_SUBNET` to a free subnet, `OWNHEALTH_CADDY_RANGE` to a part of it (its upper half, for example), and `OWNHEALTH_CADDY_IP` to an address of the subnet outside that range. That address must not be the network address, the broadcast address or the first usable address.

Si la red `front` coincide con otra red, configura las tres variables en `.env`: `OWNHEALTH_CADDY_SUBNET` con una subred libre, `OWNHEALTH_CADDY_RANGE` con una parte de ella (por ejemplo, su mitad superior) y `OWNHEALTH_CADDY_IP` con una dirección de la subred fuera de ese rango. Docker da a los demás contenedores direcciones de `OWNHEALTH_CADDY_RANGE` solamente, así que la dirección fija de Caddy queda libre. Esa dirección no puede ser la dirección de red, la de difusión ni la primera dirección utilizable. La aplicación solo confía en las direcciones que reenvía Caddy desde esa IP.

**Change its database password.** Write the new `OPENWEARABLES_DB_PASSWORD` in `openwearables.env` and run `docker compose up -d`. It sets the new password on the role and recreates the sidecar with it.

**Turn it off.** Take `wearables` out of `COMPOSE_PROFILES`, then `docker compose stop ow-app ow-worker ow-beat ow-redis`. An `up -d` without the profile leaves the running sidecar alone. Its database stays in the `ownhealth-pg` volume, so turning the profile on again keeps the vendor connections.

**Time zone of CGM exports.** A LibreView or Dexcom Clarity CSV export prints local times without an offset. Set `OWNHEALTH_TIMEZONE` in `.env` to the household's IANA zone, such as `OWNHEALTH_TIMEZONE=Europe/Madrid`, and every export is read in it. Unset, each export is read in the zone of the browser it was uploaded from, and the upload result names that zone. An old zone name that some browsers still send, such as `Asia/Calcutta`, is read as its current name, `Asia/Kolkata`, when the server does not know the old name. A zone the server knows keeps its name, such as `Europe/Oslo`. A zone the server does not know never stops an upload. An unknown `OWNHEALTH_TIMEZONE` is left out, so the browser's zone reads the export. Only when neither zone is known is an export read as UTC on its first import, and the upload result says so. The upload result, with its zone and this notice, shows only to members who may read wearables (`read:wearables`) on that profile. Each export keeps the zone it was read in, so changing or unsetting `OWNHEALTH_TIMEZONE` changes no export already stored, and the same file uploaded again with no known zone keeps its zone. Importing it again, for example after another export is retracted or after it moves to another profile, uses that zone. Uploading the same file in another zone replaces its readings, so they are never stored twice. Two names of one zone, such as `Asia/Calcutta` and `Asia/Kolkata`, are the same zone, and nothing is replaced.

**Restore.** `ownhealth backup` leaves OW's database out, because it is a cache of vendor data. After a restore onto new volumes, `docker compose up -d` with the profile on creates an empty one, and every vendor has to be connected again: the logins were only in that database. The restored links still name the old users and keys, so their syncs fail. First note the old user ids, with the first command below. For each linked profile, create a new user and key, connect the vendors, and link the profile again, as above. Then retire each old link with the new key, with the second command. The new Open Wearables does not know the old user, so the command removes the old source from OwnHealth. The readings it brought stay.

```sh
docker compose exec -T db psql -U ownhealth -d ownhealth -Atc 'select user_id from openwearables_user'
docker compose exec -T app ownhealth openwearables-delete --user "OLD_USER_UUID" < ow-credentials.json
```

**Restaurar.** `ownhealth backup` no copia la base de datos de Open Wearables, porque es una caché de los datos de los proveedores. Tras restaurar en volúmenes nuevos, `docker compose up -d` con el perfil activo crea una vacía, y hay que volver a conectar cada proveedor. Los vínculos restaurados siguen nombrando los usuarios y las claves antiguos, así que sus sincronizaciones fallan. Primero anota los ids de los usuarios antiguos, con el primer comando de arriba. Para cada perfil vinculado, crea un usuario y una clave nuevos, conecta los proveedores y vuelve a vincular el perfil, como arriba. Después retira cada vínculo antiguo con la clave nueva, con el segundo comando. El Open Wearables nuevo no conoce el usuario antiguo, así que el comando quita de OwnHealth la fuente antigua. Las lecturas que trajo se quedan.

## Large wearable histories

A watch that records every heartbeat adds millions of samples a year. Once the samples table holds more than `OWNHEALTH_PARTITION_ROWS` rows (default 50,000,000), a job splits it. All samples dated before a cutoff stay together in one historical partition, and one partition a month follows from the cutoff on. A query over a few days after the cutoff then reads only the months it needs. A query before the cutoff reads the historical partition through its indexes.

The job changes tables, so it runs as the database owner, in the `admin` service. The app's own role cannot run it. The app checks every hour. When the table is past the threshold, it logs a warning that the job is due, and repeats it once a day until the job runs. If the app connects as the database owner (an install with one database role), it runs the job itself every hour. Run the job from cron once a day:

```cron
30 3 * * *  cd /opt/ownhealth && docker compose run --rm -T admin ownhealth partition >> partition.log 2>&1
```

Before a cutoff exists, a run below the threshold reads the table's row estimate and stops. The first run past the threshold has three steps.

1. It builds two indexes on the table. The app keeps reading and writing.
2. It checks every sample once against a cutoff date. The app keeps reading and writing.
3. It attaches the old table as the historical partition without copying or scanning its rows. The switch takes an exclusive lock while it attaches the table and restores any samples set aside. If another session holds a lock the switch needs, the switch waits up to 2 seconds per lock attempt. After several attempts it leaves the switch to the next run.

The cutoff is the first day of a month, at least 7 days ahead. Between steps 2 and 3, a new sample dated on or after the cutoff is refused. A device with a correct clock sends none. An import that holds such a sample waits: it runs again every hour, and it does not use up its retries, so it lands after step 3. When step 3 is left to the next run, that wait lasts until the next run, so keep the daily cron. Samples that a device with a wrong clock dated after the cutoff are set aside during that time. They come back in step 3, unless their file was retracted or moved to another person meanwhile.

Every later run makes next month's partition ahead of time. A sample dated after every month lands in a default partition. It moves into its month when a run makes that month.

You can stop the job at any time and run it again. It prints a JSON report and exits 1 when work remains.

- **`busy`** means another session held a lock the job needed.
- **`needs_owner`** means the app's role cannot continue or clear a cutoff. Run the command as the database owner.
- **`needs_maintenance`** means a device with a wrong clock dated too many samples in the future. The job would have to move them under its exclusive lock, and the limit is 50,000. The note gives the count and the date. The limit is fixed, so every run stops here until those samples are gone. The app logs this warning once a day while it lasts. To fix it:
  1. Find the files or pushes that hold the samples. Put the date from the note in this query. The query reads it as a day in UTC, as the note means it:

     ```sh
     docker compose exec db psql -U ownhealth -d ownhealth -c "select d.id, d.filename, p.display_name, count(*), min(s.t), max(s.t) from wearable_sample s join profile p on p.id = s.profile_id left join document d on d.id = s.document_id where s.t >= timestamptz 'YYYY-MM-DD 00:00+00' group by d.id, d.filename, p.display_name order by count(*) desc"
     ```

     If the report also has a `cutoff`, the samples are already set aside. Query `wearable_sample_ahead` instead of `wearable_sample`.
  2. Retract each file on its profile's Documents page. This removes its samples from the table, the set-aside samples and the rollups. To keep the data, set the device clock right, export again, upload the new file, and then retract the old one.

     A row with an empty `id` and `filename` holds samples that an inbox pushed without a file, such as Health Auto Export. There is no file to retract. Set the phone's clock right first, or the next push brings the samples back. Then delete those samples. Put the date from the note in the command:

     ```sh
     docker compose run --rm -T admin ownhealth partition --drop-pushed-from YYYY-MM-DD
     ```

     It deletes the samples that inboxes pushed without a file, dated on or after the start of that day in UTC, also those set aside. Then it rebuilds the rollups of those inboxes from the samples that stay. Files and devices with no inbox keep their samples. It prints what it removed. It refuses a date that is not ahead of now, because a correct clock has samples from today on. Run it before you delete that inbox. Once the inbox is deleted, the command can no longer tell its samples from a device's, and leaves them.
  3. Run `ownhealth partition` again.

  While the report has a `cutoff`, imports of samples dated on or after it wait. They go on after step 3.

When the report includes a `cutoff`, new samples on or after it wait until the owner completes the switch or clears the cutoff. Backups, restores, export, and profile deletion work on the split table. Set `OWNHEALTH_PARTITION_ROWS` in `.env` to change the threshold.

## Monitoring the inboxes

`GET /api/inboxes/health` lists every inbox you can see with its last run, its last successful sync, its last error, the failed runs in a row, and `stale`: switched on, polled, and no success for three poll intervals. `last_run_status` is `ok`, `partial` (some items were skipped or failed) or `error`, with `last_run_problems` and the first problem as `last_run_problem` (a code and a short message, never the content of a mail or document). A run in which every item failed counts as an error: the failed-runs count goes up and the last successful sync stays where it was. For a person, each row says `can_manage`: the Connections screen (v1.0) lists and reconnects only those rows. Only those rows also carry `created_at`, `poll_seconds`, `reconsent_needed_at` (the vendor refused the token, so someone must sign in again), `grant_expires_at`, `access_expires_at`, the connection's `server`, `open_gaps`, the open sync-gap alerts filed on the source's profile, and for a Medicare (Blue Button) connection `claim_count`, the distinct claims its latest pull read (absent when that pull failed or its claim search did not answer). A viewer and a source token get none of them. Add `?format=prometheus` for the Prometheus text format. Labels carry the source id and kind only, never names or error text:

```text
ownhealth_source_enabled{source="…",kind="email"} 1
ownhealth_source_stale{source="…",kind="email"} 0
ownhealth_source_consecutive_failures{source="…",kind="email"} 0
ownhealth_source_last_success_timestamp_seconds{source="…",kind="email"} 1762700112.5
ownhealth_source_last_run_timestamp_seconds{source="…",kind="email"} 1762700112.5
ownhealth_source_last_run_ok{source="…",kind="email"} 1
```

`ownhealth_source_last_run_ok` is 1 when the newest finished run brought everything in (or no run has finished yet) and 0 when it was partial or failed.

A monitor has no browser session, so it reads one inbox at a time with that inbox's own push token (`oh_ing_...`, created in **Inbox**): `GET /api/inboxes/<id>/health?format=prometheus` with `Authorization: Bearer oh_ing_...`. The token sees its own inbox and nothing else. For a push inbox (Paperless, Shortcut, Health Auto Export) it is the token the sender already uses. For a polled one (mailbox, folder, Nightscout), create a token just for the monitor with **Monitor token** on the inbox's card. The card then shows the health address to scrape.

A Prometheus job per inbox:

```yaml
scrape_configs:
  - job_name: ownhealth-mailbox
    scheme: https
    metrics_path: /api/inboxes/<source id>/health
    params: { format: [prometheus] }
    authorization: { credentials_file: /etc/prometheus/ownhealth-mailbox.token }
    static_configs: [{ targets: ["health.example.lan"] }]
```

Alert rules that cover both kinds of inbox:

```yaml
groups:
  - name: ownhealth-inboxes
    rules:
      - alert: OwnHealthInboxStale        # a polled inbox stopped syncing
        expr: ownhealth_source_stale == 1
        for: 30m
      - alert: OwnHealthPushSilent        # nothing pushed for 6 hours
        expr: ownhealth_source_enabled == 1 and time() - ownhealth_source_last_success_timestamp_seconds{kind=~"health_auto_export|paperless|shortcut"} > 6 * 3600
      - alert: OwnHealthInboxPartial      # runs finish but skip items
        expr: ownhealth_source_last_run_ok == 0
        for: 3m                           # three runs of a mailbox polled every minute
```

A push inbox has no schedule, so OwnHealth never marks it stale; the second rule alerts on silence instead. Pick the hours to match how often the sender pushes. The rule reads the last successful push, with or without readings; the review queue also tells you when Health Auto Export keeps pushing and brings nothing new.

## Checking the job queue

Imports, OCR, connector polls and re-derivations run as jobs in the background. `/readyz` says that the app is up, not that its jobs get done. This command does:

```sh
docker compose exec -T app ownhealth queue-health          # a table
docker compose exec -T app ownhealth queue-health --json   # the same as JSON
```

It reads the job table once, changes nothing and sends nothing. It prints one row per queue and job kind. A row holds counts, ages and a state, never a person, a file or an error text. A kind this version does not know counts as `other`. The first line is the most urgent state of all rows. It exits 1 when that is `failed` or `stalled`, or when the check itself fails, so cron or a monitor can use it. Every few minutes is often enough: finished jobs stay in the table, so the check takes longer as the history grows.

When several states apply to a kind, the one highest in this table wins.

| State | What it means | What to do |
|---|---|---|
| `stalled` | A worker stopped renewing its job's lease (`expired`), or a job has been due for over 5 minutes while its queue runs nothing | Run the check again after 2 minutes: a free worker takes an expired job back within about a minute, and a busy one does it after its job. If it stays, look at the logs of `app`, or of the `ocr` worker for the queue `ocr`. Check that the container runs, that `OWNHEALTH_RUN_JOBS` is not off, and that every container has the version that last migrated the database. Then restart that container. A job that was running starts again |
| `failed` | A job gave up, and its review item is still open, that item could not be saved yet, or its uploaded files are not queued for removal yet (`dead open`) | Open the review queue. The item "Import failed" gives the error. Fix the cause and import again if needed, then dismiss the item: the state clears. A job of the server itself, such as a cleanup, has no item there: it counts for one day, and the log of the worker has the error. If no item is open, the server is still trying, every minute, to save the item or to queue the removal of the job's files: the log of the worker says why it cannot |
| `delayed` | A job has been due for over 5 minutes, and its queue is busy with others | Wait. The queue is slow, not stuck. Large imports can run one after the other, so the second one waits for hours behind the first, even when a worker is free. Check again later: `oldest due` falls once the long jobs end. If it happens often, raise `OWNHEALTH_JOB_WORKERS` |
| `retrying` | A job failed and runs again by itself after 1 minute, then 2, 4 and so on | Wait. If it does not recover it becomes `failed`. The log of the worker has the error |
| `waiting` | A job needs something that is not ready, such as the [split of the samples table](#large-wearable-histories), free disk space, a backup that is copying files, or the previous poll of the same source. It has not failed and spends no attempt | It tries again within the hour. If it still waits after two hours, look for `StorageFullError` in the log of the worker: the line says which storage is full. Free some space there, and the job goes on by itself. If imports of wearable data wait for more than a day, run `ownhealth partition` |
| `working` | Jobs run, or became due a moment ago. A long import stays here for as long as its worker renews the lease | Nothing |
| `idle` | Nothing is due. This is healthy however long ago the last job ran. Jobs planned for later (`scheduled`) do not change it | Nothing |

Three things the table cannot show. It does not record when a running job started, so a job that hangs while its worker lives looks like a long one: if `running` stays the same for hours and `done 1h` stays 0, look at the log. It does not count the failed attempts of a period. And a job that failed before and now waits, for anything but the samples table or disk space, shows as `retrying`.

## Backups

The ZIP from "Export everything" in Settings does not replace this backup. It holds one profile, and it leaves out sensitive genome findings and original genome files while "Show in the app" is off under "Sensitive genome findings". That switch is off by default. A minor's ZIP never holds them, and a guardian's ZIP holds only what their access opens.

`ownhealth backup` writes three parts into one directory.

- `db.dump`: `pg_dump -Fc` of the database, without the profile keys (`--exclude-table-data=profile_key`). Each held mail's key is still in it, encrypted under `secrets/secrets_key`: a backup taken while a mail was held still opens that mail, until retention removes the snapshot.
- `blobs/`: the original documents and genome files, hard-linked from the data volume, so the staging copy costs no space. A profile's files stay encrypted under its key, in `blobs/enc/`.
- `manifest.json`: app version, migrations, the hash of the dump (`dump_sha256`), row count per table, the list of blob hashes, the hash of each encrypted file's bytes, the fingerprint of the secrets key (never the key), the profiles whose key the backup needs (`keys.keyring`) and the identifiers of those keys (`keys.key_ids`), the profiles of the dump whose key a delete shredded (`keys.closed`), the `state_hash` of every profile, and the head of the audit log (`audit_chain`: the number and hash of its newest entry, and how far the hash chain holds).

The dump, the row counts, the state hashes and the audit head come from one database snapshot. A backup taken while someone imports a lab report is still consistent. Files that the snapshot names stay on disk until the backup has copied them, also when someone releases a held mail, moves a document or deletes a profile while the backup runs. The removal of those files waits until the copy is done.

**The keyring.** Each profile's key lives in the database for the app, and in `keyring/ownhealth/keyring.json` for the backups. The keys in that file are encrypted under `secrets/secrets_key`, so the file alone opens nothing. The dump leaves the keys out, and every backup rewrites `keyring.json` after the dump and before it copies the files. The folder is a bind mount of its own (`./keyring/ownhealth` for the default Compose project, `OWNHEALTH_KEYRING_DIR=/keyring` in the `admin` and `app` containers), outside the data volume, so it is never in the staging folder or in restic. A backup refuses a keyring folder inside the blob folder or the backup folder. Without `OWNHEALTH_KEYRING_DIR` (an older compose file), the keyring sits in `/data/keyring` on the data volume, and each backup says so in `backup.log`: take the new compose files. Each install needs a keyring folder of its own: two installs never share one. Compose gives each project its own folder (`keyring/<project>`). When the manifest includes keys, restore and the restore test read the current keyring and check each key against the archive's identifier. A tombstone closes the key that was deleted. When a backup that holds no key for a profile (a keyless backup, or one taken before the profile's first encrypted file) brings it back and the tombstone names its deleted key, the profile can create a new key. If the keyring never held the deleted key, the tombstone has no key ID and the profile cannot store new sealed files. A profile the backup holds no key for (a backup taken before its first encrypted file, or before 1.0) gets the keyring's key, at restore or with its next file, so that file never replaces the key.

Keyless backups from v0.4.0 and earlier need no keyring to restore. Restore a backup from 0.3.0 or earlier with the version that wrote it, then upgrade (see the end of Restore). Untagged builds between the introduction of profile keys and the keyring wrote keyed dumps with a different format. If you have one of those backups, restore it with the build that wrote it. Then take a new backup with this version.

When you delete a profile, OwnHealth removes its key from the database and rewrites `keyring.json` at once, before it deletes the files. If that write fails, the delete still completes, the delete screen says that the key is still in `keyring.json`, and OwnHealth retries the rewrite. Once the rewrite succeeds, no backup opens that profile's files again, as long as no older copy of `keyring.json` exists. So:

- Never back up or version the `keyring/` folder. Tell host-level backup tools (Time Machine, Duplicacy, a NAS snapshot, a volume backup) to skip it.
- Keep exactly one extra copy off the box, never versioned, and overwrite it after every backup that succeeds. Without it, files encrypted with missing profile keys stay unreadable (see Restore). Do not put the file in your password manager: only `secrets/secrets_key` goes there.
- After a profile delete, refresh the off-box copy only after the next backup succeeds. A backup rewrites `keyring.json`, and stops with an error when it cannot, so a copy taken after it never holds the deleted key. A copy taken straight after the delete may still hold it: the delete screen says so only until the page reloads, and later only the log line `could not rewrite the keyring after a profile delete` shows it. If you see either, make the keyring folder writable and run `./deploy/restic/backup.sh`.
- After a profile delete, destroy every older copy of `keyring.json` you know of. The delete screen says so too.

A backup still holds the deleted profile's rows (its records, without the files) until retention removes the snapshot: 7 daily, 5 weekly and 12 monthly snapshots by default, so about a year at most. One more exception has the same limit: a held mail, or a document that had no profile yet when the backup ran, has its own key in the dump. If it went to the deleted profile later, that backup still opens it until retention removes the snapshot.

**The audit anchor.** Each backup also writes the audit head to `audit-head.json`, outside the database: in `OWNHEALTH_ANCHOR_DIR`, or `/data/anchor` on the data volume by default. The file is replaced atomically and only its owner can read it. The backup refuses a folder or file that is a symlink, or that another user or group may write. The next backup first checks that this entry of the live log still has the same hash. Someone with the database owner's rights can edit an entry and hash the whole log again, so that the log checks out on its own; the anchor catches that. When the check fails, the backup stops before it writes anything and exits 1 with the entry it expected, and the audit page on MCP & access shows the mismatch. Find out what changed first. If the database was restored from an older backup by hand (`ownhealth restore` resets the anchor itself, see Restore), that explains it. Then move `audit-head.json` aside and keep it as evidence: the next backup anchors the log as it is now. The first backup finds no anchor, checks nothing, and writes one. Two backups never move the anchor at once, and a backup only moves it forward. A log the page shows as broken, or that cannot be checked at all, does not stop the backups: the manifest records it, and the anchor stays where it was. A broken log is never anchored again, so the anchor stays at the last head that held. It moves on only once the whole log holds again, for example after the changed entry is put back as it was. Moving `audit-head.json` aside does not change that: the next backup then acts as a first backup, and a first backup anchors only a log that holds.

`restic/backup.sh` writes that directory, takes one restic snapshot of it, deletes the staging copy and applies retention (7 daily, 5 weekly, 12 monthly; set `OWNHEALTH_RESTIC_KEEP` to change it). restic encrypts and deduplicates, so a nightly run only uploads what changed.

```sh
cd /opt/ownhealth
./deploy/restic/backup.sh
```

Run it from cron or a systemd timer:

```cron
15 3 * * *  cd /opt/ownhealth && ./deploy/restic/backup.sh >> backup.log 2>&1
45 4 * * 0  cd /opt/ownhealth && OWNHEALTH_BACKUP_MAX_AGE_HOURS=26 ./deploy/restic/restore-test.sh >> backup.log 2>&1
```

`OWNHEALTH_BACKUP_MAX_AGE_HOURS` is the oldest a backup may be when the restore test runs. 26 fits a nightly backup: one day, and two hours for a slow night.

If you want an external off-site copy of your encrypted backup archives, longitudinal health exports and lab PDFs outside the built-in restic job (the default OwnHealth image ships `restic` without `rclone`, so sync encrypted archives from the host or use an `rclone`-enabled custom image if targeting `rclone:pcloud:<path>`), **[pCloud](https://partner.pcloud.com/r/159820)** provides cloud storage with lifetime and annual plans.

<sub>Some links above may be affiliate links — if you use them, the author may earn a small commission at no extra cost to you, which helps keep OwnHealth maintained.</sub>

## Restore test

A backup that was never restored counts as missing. `restic/restore-test.sh` proves the latest snapshot works:

1. restic restores the snapshot into a folder of its own under `/data/backups/restore`, so a second run never deletes the files a running check reads. Each run removes its folder when it ends. The first run a day later removes a folder that a stopped run left. Each run also removes anything else in `/data/backups/restore`, such as the files a stopped check of a version before 1.0 left there.
2. `ownhealth verify-restore` runs one check at a time per live database. It creates the scratch database `<live_db>_restore_check`, marks it with a comment, and loads the dump there. It first drops a database an earlier check left at that name, which carries the mark. Any other database at that name stops the check and stays as it is: rename it, or drop it once you know it holds nothing else. A check from before 1.0 left no mark, and neither does a check stopped between creating the database and marking it.
3. For a backup with a keyring, it loads the profile keys from `keyring.json`. It compares the row count of every table with the manifest, hashes every blob again, rebuilds the state of every profile and compares each `state_hash` with the manifest. An encrypted file the manifest does not list counts as corrupt. It also opens every referenced encrypted file it has the key for and reads it in full: a file damaged on disk before the backup counts as corrupt, although its bytes match the manifest. It opens every profile's key with the configured secrets key (`keys` in the report). A profile deleted since the backup is listed under `keys.shredded`: its files stay closed, and that is not a failure. A key the keyring lacks without listing the profile as deleted is listed under `keys.missing`, and fails the check. It checks the restored audit log too: it must end at the head the manifest recorded, and hold as far as it held then.
4. It drops the scratch database and the restored files.

It prints a JSON report and exits 1 on any difference.

```json
{
  "ok": true,
  "as_of": "2026-11-07",
  "tables": {},
  "profiles": {
    "2f42707f-20c9-406c-b04a-d17c398b68a6": {"expected": "sha256:5c61…", "actual": "sha256:5c61…", "ok": true}
  },
  "blobs": {"checked": 27, "missing": [], "corrupt": []},
  "keys": {"checked": 4, "failed": [], "shredded": [], "missing": [], "ok": true}
}
```

`tables` lists only the tables whose counts differ. Pass a snapshot id to test an older one: `./deploy/restic/restore-test.sh 4be1a2c3`. The script only reads the live database and blobs.

### When only a `state_hash` differs

Treat every failed check as damage until you know the reason. One harmless reason exists: a newer version judges the same records by a changed rule. That can be the reason only when all of this is true:

- An older version made the backup (`app_version` in its manifest).
- `tables` is empty, `missing` and `corrupt` under `blobs` are empty, and there is no `left_out` under `blobs`.
- `ok` is `true` under `keys` and under `audit_chain`, or that part is `null`.
- The only entries with `"ok": false` are under `profiles`, and each has a hash in both `expected` and `actual`.
- The notes of the upgrade name a changed rule that fits each of these people.

Any other report is never this case: a table with another count, a missing or corrupt file, a failed key, a broken audit log, a person without one of the two hashes, or a check that stops with an error. The same goes for a backup that the running version made itself.

The report cannot prove the harmless reason. A `state_hash` does not say what differs, and a damaged value in a record can give the same report. To be sure, restore the backup with the version that made it, into an empty install and never over the live one. If its check is clean, the difference comes from the newer rules. If its check fails too, the backup is damaged: use another one. Keep the old backup until you know.

A restore that works does not show how much you would lose: the snapshot can be weeks old. So the script reads the time of the snapshot from restic and reports its age, in whole seconds, apart from the time the restore took. It looks up which snapshot is the latest once, at the start, so a backup that lands meanwhile changes nothing. Set `OWNHEALTH_BACKUP_MAX_AGE_HOURS` to a whole number of hours (1 to 999999, without leading zeros) in the shell or the cron line, not in `.env`:

| `state` | Exit code | What it means |
|---|---|---|
| `current` | 0 | The restore works, and the snapshot is within the maximum age. Only this state says that your backup is current |
| `no_schedule` | 0 | The restore works. No maximum age is set, so the script reports the age and does not judge it |
| `overdue` | 3 | The restore works, but the snapshot is older than the maximum age. An older snapshot that you name yourself counts too |
| `future` | 3, or 0 with no maximum age set | The restore works, but the time of the snapshot is in the future, so its age is unknown. Check the clock of the machine that makes the backups |
| `missing` | 1 | There is no snapshot with host `ownhealth` and tag `ownhealth`, or the id you gave is not one. restic also answers this way when it opens the repository but cannot read the list: its warning is in the log |
| `failed` | 1, or the exit code of restic or docker (their 3 becomes 1) | restic could not list or restore the snapshot, the check found a difference, the clock was set back during the check, or the maximum age is not a whole number of hours |

The log says `restore test passed` with exit code 0, `restore test NOT CURRENT` with exit code 3, and `restore test FAILED` when the run stops at an error it can name.

The last run also writes its result to `/data/backups/restore-test.json` on the data volume. Read it with `docker compose run --rm -T admin cat /data/backups/restore-test.json`:

```json
{
  "run": "run-1794113109-4242",
  "state": "current",
  "verified": true,
  "checked_at": "2026-11-08T04:45:09Z",
  "snapshot_id": "4be1a2c3…",
  "snapshot_time": "2026-11-08T03:15:21Z",
  "snapshot_age_seconds": 5388,
  "max_age_hours": 26,
  "restore_finished_at": "2026-11-08T04:46:31Z",
  "restore_seconds": 82
}
```

`verified` is true only when the restore works. `state` and `snapshot_age_seconds` were true at `checked_at`: to know the age now, count from `snapshot_time`. `restore_seconds` covers the download, the load into the scratch database and the check. A value that a run did not reach is `null`: a run that verified nothing has no `restore_finished_at`. Each run first replaces the file with `"state": "running"` and `"verified": false`, so a run that fails, or that something stops, never leaves the good result of an older run. When two runs overlap, the file belongs to the one that started last, also when that one fails or is stopped; the other one says so in its log. The start time in `run` decides, and in the same second the higher process number. So the machine needs a clock that is not set back while a check runs. After such a change, run the check again when the clock is right. On a machine without `flock` (`OWNHEALTH_RUN=""` on macOS), do not run two checks at the same time. The script cannot replace the file when the containers do not start, the folder cannot be written, or another run keeps it locked for a minute: it then stops with an error, and the old file stays. So after a run that failed, trust the file only if `checked_at` is not older than that run. A run that finds no older file goes on without one, and a run that cannot write its result at the end leaves `running`.

## Restore

Use this to restore onto a new machine, or after losing the volumes.

An older compose file keeps the keyring in `/data/keyring` on the data volume. Before you remove that volume, move `keyring.json` into the keyring folder of the current compose files (`keyring/<project>`).

```sh
cd /opt/ownhealth                 # same compose.yaml, .env and secrets/ as before; keyring/ from the box or its one off-box copy
export COMPOSE_PROJECT_NAME="$(docker compose config --no-interpolate | sed -n 's/^name: //p')"   # or the name you pass to -p
echo "$COMPOSE_PROJECT_NAME"      # check it before you remove anything
docker compose down               # if anything still runs
docker volume ls --filter "name=${COMPOSE_PROJECT_NAME}_"   # check the two names below
docker volume rm "${COMPOSE_PROJECT_NAME}_ownhealth-data" "${COMPOSE_PROJECT_NAME}_ownhealth-pg"   # only when you mean to replace them
docker compose up -d db
./deploy/restic/restore.sh        # or: ./deploy/restic/restore.sh <snapshot id>
docker compose up -d
```

The first line takes the project name that Compose uses in this folder: `COMPOSE_PROJECT_NAME` from `.env`, or else `name:` in `compose.yaml`. If you started this install with `-p`, export that name instead. Every `docker compose` command and `restore.sh` then use that project, and the two volumes carry its name. Its keyring folder is `keyring/<project>`. `restore.sh` prints the snapshot it loads (`restoring snapshot <id>`). Keep that id: a retry of a stopped restore must load the same snapshot.

`restore.sh` runs in a one-off admin container before the app starts. Start a new restore with an empty target database and an empty blob store. If the backup names a secrets key fingerprint, use the secrets key that matches it. The restore reports the expected fingerprint before loading data if the key is missing or differs.

If the manifest includes `keys.keyring`, put the newest `keyring.json` in the Compose project's keyring folder when the backup needs profile keys. Use the copy on the box or its one copy off the box. The restore stops before loading data if a required key is missing and the keyring has no tombstone for it. Keyless backups from v0.4.0 and earlier restore without `keyring.json`.

When no newer copy exists (the disk died, or the copy is older than the backup), run it again with `OWNHEALTH_ALLOW_MISSING_KEYS=1 ./deploy/restic/restore.sh` (`ownhealth restore --allow-missing-keys`): the restore loads every record and copies the archived files. Files encrypted with unavailable profile keys stay unreadable, and the report lists those profiles under `keys.missing`. When the keyring holds another key for a profile than the one the backup needs, the profile keeps the keyring's key, because newer backups need it. The restore records files known to be sealed under unavailable profile keys in `.restore-losses.json` in the restored blob store. A new backup lists the accepted omissions in its manifest. Restoring that backup applies its omissions to the target blob store, even if a later backup recorded a repair. The restore test reports every other missing file, including missing plain files that belong to a deleted profile. Older manifests without this information can still be restored with matching key IDs. Later backups report any missing file that the restore could not identify as an accepted loss. When the restore says that `keyring.json` holds a damaged key for one profile and you have no undamaged copy, remove that profile's entry from `profiles` in the file and run the restore with `OWNHEALTH_ALLOW_MISSING_KEYS=1`: that profile's files stay unreadable, and everything else loads. Pending items can still open with the keys in the dump. A profile deleted since the backup comes back with its records, but its encrypted files stay closed (`keys.shredded` in the report). If the keyring holds a newer usable key for the profile, the profile keeps it and can accept new files. Otherwise, the restored profile with a shredded key cannot accept new files. It stays closed through any number of later backups and restores: each backup lists it under `keys.closed`, and a restore of that backup gives it the shredded key again. Delete it again in Settings to remove those records. After loading the dump and the blobs it rebuilds every profile's state and compares the `state_hash` with the manifest; the same hash means the restored data is the data you backed up. It exits 1 if anything differs. When everything matches and the backup's audit log held, it sets the audit anchor to the head of that backup (`audit_anchor` in its report), so the audit page and the next backup compare against the log as restored. It checks the anchor folder as a backup does: when the folder or file is a symlink, or another user or group may write it, the restore still succeeds but sets no anchor, and `audit_anchor_error` in its report says why.

The restore checks every file of the backup before it loads anything. When a file is missing or damaged, it stops, loads nothing, and lists every such file, not only the first. Look for the files in another snapshot first. When no snapshot has them, run it again with `OWNHEALTH_ALLOW_MISSING_FILES=1 ./deploy/restic/restore.sh` (`ownhealth restore --allow-missing-files`): the restore then loads every record and every other file. It never puts a file in place whose bytes are not those that the backup recorded, nor an encrypted file that a record names and that does not open with its restored key. The restored install is incomplete because you chose so, and the end of the output says so. It names each file by its key in the manifest, with `missing` or `damaged` and the ids of the documents it belongs to. The report has the same list under `blobs.left_out`. `ok` is true only when nothing else differs. In the app, those documents keep their records, and opening the file says that a stored file is missing. A file whose other copy is in the backup still opens. A file that was damaged before the backup was made shows its damage only when its restored key opens it. The option leaves such a file out too, but the restore finds it after the records are loaded, so the list before the load does not have it. When no record names the file, or its key is missing, the restore cannot find the damage: it puts the file in place and does not list it. A new backup of the restored install lists the lost files as accepted omissions and does not ask for them. When you store the same file again for the same owner, the next backup includes it. An accepted omission belongs to its owner. If you file a document whose file is lost to a profile, or move it to another one, later backups still succeed, but their restore test and a restore ask for the file again. To restore such a backup, use the option again. A backup that holds an encrypted file its manifest does not list is refused with the option too.

The option also covers a damaged restic repository. When restic cannot read a file of the snapshot, it restores the others and exits with code 1. Without the option, `restore.sh` stops there and loads nothing. With it, `restore.sh` runs restic a second time, because a short network failure gives the same exit code. When restic exits with 1 again, `restore.sh` fetches `db.dump` and `manifest.json` once more by themselves, and stops when restic cannot read one of them. Otherwise the restore goes on with the files that restic could read, and names the others as above. A full disk gives this exit code too, so read restic's errors before you keep an incomplete restore. Any other exit code stops the restore. The option never goes on without the database dump: when `db.dump` is missing or its bytes are not those that the manifest recorded, or `manifest.json` cannot be read, the restore stops and loads nothing. A backup from an earlier version does not record the hash of the dump. When its dump was already damaged before restic saved it, only `pg_restore` can find that, and when it does, it loads nothing.

A restore that records missing files saves a checkpoint with the profile keys, right after it loads the database. If it fails after that point, while recording the missing files or placing blobs, resolve the reported error and keep the app stopped. Rerun the same restore on the same target with the same snapshot (the id the first run printed), keyring contents, and restore options. The retry records the losses and places the files without loading the database again. A rerun with another snapshot, keyring or options stops before it loads anything. It stops with "holds no key for ... profile(s) of this backup" when the keyring lacks a key and `OWNHEALTH_ALLOW_MISSING_KEYS=1` is not set. Otherwise it finds no matching checkpoint and stops with "the target database is not empty". Run it again with the same snapshot, keyring and options.

Every other stopped restore has no checkpoint. When `pg_restore` itself failed, it loaded nothing (it runs as one transaction) and placed no files, so the target is still empty: resolve the error and run the same restore again. Any other stopped restore starts over: a restore that records no missing files (a keyless backup without `OWNHEALTH_ALLOW_MISSING_FILES=1` too), or one that stopped between loading the database and saving the checkpoint. A rerun on the same target stops with "the target database is not empty" and loads nothing. Only then, empty the target and run the same restore again; the snapshot is not changed. With the Compose install:

```sh
export COMPOSE_PROJECT_NAME="$(docker compose config --no-interpolate | sed -n 's/^name: //p')"   # or the name you pass to -p
echo "$COMPOSE_PROJECT_NAME"      # check it before you remove anything
docker compose down               # if anything still runs
docker volume ls --filter "name=${COMPOSE_PROJECT_NAME}_"   # check the two names below
docker volume rm "${COMPOSE_PROJECT_NAME}_ownhealth-data" "${COMPOSE_PROJECT_NAME}_ownhealth-pg"   # the stopped restore's database and blob store
docker compose up -d db
./deploy/restic/restore.sh <snapshot id>   # the id the first run printed: "restoring snapshot <id>"
docker compose up -d
```

Repeat the first run's options too. If the first run set `OWNHEALTH_ALLOW_MISSING_KEYS=1`, use this line for the restore instead (the same goes for `OWNHEALTH_ALLOW_MISSING_FILES=1`):

```sh
OWNHEALTH_ALLOW_MISSING_KEYS=1 ./deploy/restic/restore.sh <snapshot id>
```

With an older compose file, move `keyring.json` out of `/data/keyring` before you remove the data volume (see the start of this section).

Elsewhere, drop and recreate the database, and empty the blob folder (`OWNHEALTH_BLOB_DIR`, or `blobs` in the data folder).

Some untagged builds wrote keyed backups before the keyring or listed profile UUIDs without key IDs. Restore these backups with the build that wrote them, then take a new backup with this version.

**Images.** Orthanc's storage is not in the backup. With the `imaging` profile on, the app finds the recorded studies Orthanc lacks when it starts and sends them back from the stored uploads (the `imaging.rebuild` job). Until that job ends, opening such a study answers that its images are coming back. A study of a profile deleted since the backup stays closed, even when Orthanc's volume was kept: the viewer refuses it, the rebuild leaves it out, and the sweep deletes it from Orthanc. Delete that profile again to remove its records. Point `OWNHEALTH_ORTHANC_URL` only at OwnHealth's own Orthanc service: the app deletes every study in it that its record does not name, at every start and every hour.

Restore with the OwnHealth version that made the backup (`app_version` in the manifest), then upgrade. A newer rule pack or a changed rule can change a `state_hash` on purpose, and the check would report it as a difference. [When only a `state_hash` differs](#when-only-a-state_hash-differs) says how to check whether that is the reason.

From the version that includes migration `1929_clinvar_finding_baseline`, OwnHealth reads "metaboliser" and "metabolizer" as one word. A backup from before it can report a different `state_hash` for a person who takes a medicine that this result matters for, when the genome file or a rule of your own writes "metaboliser". A medicine warning, or a reminder of a blood test that goes with it, can be new.

## Upgrades

The steps for every upgrade, and what each release needs on top of them, are in [UPGRADING.md](../UPGRADING.md). While `admin` applies newer migrations, an older `app` answers `503` `schema_newer` on `/readyz`, and rolling back to an older image refuses to start against the newer schema.

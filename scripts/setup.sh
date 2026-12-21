#!/usr/bin/env bash
# One-command first install: writes .env with fresh secrets, the secrets key file, the inbox and keyring
# folders with the owner the app runs as, then starts OwnHealth and waits until it answers.
# Run it from the folder that holds compose.yaml. It never overwrites a secret that is already set, so
# running it again on an existing install only starts what is missing.
#   bash scripts/setup.sh              prepare and start
#   bash scripts/setup.sh --no-start   prepare only
set -euo pipefail

start=1
for arg in "$@"; do
  case "$arg" in
    --no-start) start="" ;;
    -h|--help) sed -n '2,8p' "$0" | sed 's/^# \{0,1\}//'; exit 0 ;;
    *) echo "unknown option: $arg (try --help)" >&2; exit 2 ;;
  esac
done

cd "$(dirname "$0")/.."
[ -f compose.yaml ] && [ -f .env.example ] || { echo "run this from an OwnHealth checkout (compose.yaml not found)" >&2; exit 1; }
for tool in docker openssl curl; do
  command -v "$tool" >/dev/null || { echo "$tool is not installed" >&2; exit 1; }
done
docker compose version >/dev/null 2>&1 || { echo "Docker Compose v2 is needed: 'docker compose version' failed" >&2; exit 1; }

say() { printf '\033[1m%s\033[0m\n' "$*"; }

# A temporary file holds secrets until it is moved into place: remove it on any exit, also an
# interrupted one (.gitignore covers the names too, for a kill that skips this).
pending=""
trap 'rm -f "$pending"' EXIT

# .env: a copy of .env.example, with each empty secret filled. A value already there is kept.
if [ ! -f .env ]; then
  (umask 077 && cp .env.example .env)
  say "Wrote .env from .env.example"
fi
# The secrets go into .env, so only its owner may read it, also when it was copied by hand.
chmod 600 .env
fill() { # fill KEY BYTES: set KEY to BYTES random bytes in hex, only when the line is there and empty
  local key=$1 value
  if grep -q "^${key}=$" .env; then
    value=$(openssl rand -hex "$2") && [ -n "$value" ] || { echo "openssl could not make $key" >&2; exit 1; }
    # write the new file beside .env and move it over only once it is complete, so a failed write
    # never leaves a truncated .env behind
    pending=$(umask 077 && mktemp .env.XXXXXX)
    if ! awk -v k="$key" -v v="$value" 'BEGIN { FS = OFS = "=" } $1 == k && $2 == "" { print k "=" v; next } { print }' .env >"$pending"; then
      echo "could not write $key into .env; .env is unchanged" >&2
      exit 1
    fi
    mv -f "$pending" .env
    pending=""
    say "Set $key in .env"
  fi
}
fill OWNHEALTH_DB_PASSWORD 32
fill OWNHEALTH_APP_DB_PASSWORD 32
fill OWNHEALTH_SECRET_KEY 48

# The secrets key seals every profile's files: written once, never replaced. It is written beside its
# place and moved there whole, so a failed write never leaves a short key behind.
key_bytes() { openssl base64 -d -A <secrets/secrets_key 2>/dev/null | wc -c | tr -d ' '; }
if [ ! -s secrets/secrets_key ]; then
  mkdir -p secrets && chmod 700 secrets
  pending=$(umask 077 && mktemp secrets/.secrets_key.XXXXXX)
  openssl rand -base64 32 | tr -d '\n' >"$pending"
  chmod 644 "$pending"
  mv -f "$pending" secrets/secrets_key
  pending=""
  say "Wrote secrets/secrets_key"
fi
# A key that does not read as 32 bytes is never replaced here: it may already seal files.
if [ "$(key_bytes)" != 32 ]; then
  echo "secrets/secrets_key does not hold a 32-byte base64 key. If no profile has used it yet, delete it and run this again; otherwise restore it from your backup." >&2
  exit 1
fi

# Every value below is read as Compose resolves it, so interpolation (OWNHEALTH_HTTP_PORT=${PORT:-8080}),
# quotes, an exported variable and -p all count the way they do for `docker compose up`.
if ! config=$(docker compose config 2>&1); then
  echo "$config" >&2
  echo "docker compose config failed: fix .env or compose.yaml, then run this again" >&2
  exit 1
fi
# The keyring folder is named after the Compose project (compose.yaml mounts ./keyring/<project>).
project=$(printf '%s\n' "$config" | sed -n 's/^name: //p' | head -1)
[ -n "$project" ] || { echo "could not read the Compose project name from 'docker compose config'" >&2; exit 1; }
# The address people open: the app's OWNHEALTH_BASE_URL as Compose passes it, if set.
base_url=$(printf '%s\n' "$config" | awk '
  /^  [^ ]/ { app = ($0 == "  app:") }
  app && /^      OWNHEALTH_BASE_URL: / { sub(/^      OWNHEALTH_BASE_URL: /, ""); gsub(/^"|"$/, ""); print; exit }')
mkdir -p inbox "keyring/$project"

# The app runs as user 10001: give it both folders from inside a container, which also works where the
# folders live in a VM (Docker Desktop, colima), where a chown on the host never reaches.
say "Giving the app its inbox and keyring folders"
if ! out=$(docker compose run --rm --no-deps --user 0 --cap-add CHOWN --cap-add FOWNER --cap-add DAC_OVERRIDE \
  --entrypoint sh app -c 'chown 10001:10001 /inbox && chown -R 10001:10001 /keyring && chmod 700 /keyring' 2>&1); then
  echo "$out" >&2
  echo "Could not give the app its folders. On a Mac, Docker shares only your home folder by default: keep OwnHealth under it." >&2
  exit 1
fi

if [ -z "$start" ]; then
  say "Ready. Start it with: docker compose up -d"
  exit 0
fi

say "Starting OwnHealth"
docker compose up -d
# The address and port Compose published for the app's 8080, as `docker compose port` reports them. A
# failed lookup prints its own error and then this diagnostic, instead of a silent exit under set -e.
if ! ports=$(docker compose port app 8080) || [ -z "$ports" ]; then
  echo "Compose did not publish the app's port 8080. Look at: docker compose ps -a; docker compose logs app" >&2
  exit 1
fi
published=$(printf '%s\n' "$ports" | tail -1)
port=${published##*:}
host=${published%:*}
case $host in ''|0.0.0.0|'[::]'|::) host=127.0.0.1 ;; esac
case $host in *:*) host="[${host#[}"; host="${host%]}]" ;; esac
url=${base_url:-http://localhost:$port}
printf 'Waiting for the app'
deadline=$((SECONDS + 180))
while :; do
  # the time left is read right before each try: curl --max-time 0 would wait without a limit
  left=$((deadline - SECONDS))
  [ "$left" -gt 0 ] || break
  if curl -fsS --max-time $((left < 5 ? left : 5)) "http://$host:$port/readyz" >/dev/null 2>&1; then
    printf '\n'
    say "OwnHealth is running: open $url and create your account."
    cat <<EOT
Keep a copy of these, off this machine and never in git: they are the only way to read a backup.
  - secrets/secrets_key
  - the folder keyring/$project (every profile's key; deploy/README.md, "The keyring")
Backups, HTTPS and updates: deploy/README.md
EOT
    exit 0
  fi
  printf '.'
  left=$((deadline - SECONDS))
  [ "$left" -gt 0 ] || break
  sleep $((left < 2 ? left : 2))
done
printf '\n'
echo "The app did not answer on http://$host:$port/readyz within 3 minutes. Look at: docker compose ps -a; docker compose logs app" >&2
exit 1

#!/usr/bin/env bash
# Rebuild fixtures/upgrade/<version>-ranges/: a demo install of a released image that imported lab
# results with several reference ranges, as that release stores them (issue 532).
#
# The release does all of it: `ownhealth serve` with the synthetic Rivera family, two FHIR files sent
# through POST /api/imports (Alex's own, stored by the import; one that names nobody, held for review),
# the held results accepted through POST /api/review/{id}/accept, one with its range cleared and one
# left waiting, then `ownhealth backup`. Only db.dump and manifest.json are kept. Every value is made up.
# server/crates/ownhealth-ops/tests/upgrade_ranges.rs migrates it with HEAD and re-derives it.
#
# A fixture is written once per release; never rebuild one to make a failing upgrade test pass.
# Usage: bash scripts/upgrade-fixture-ranges.sh [version]    (default: 1.0.6)
set -euo pipefail

cd "$(dirname "$0")/.."
v=${1:-1.0.6}
port=${OWNHEALTH_FIXTURE_PORT:-18099}
tag=ohfr-$$
cleanup() { docker rm -fv "$tag-app" "$tag-db" >/dev/null 2>&1 || true; docker network rm "$tag" >/dev/null 2>&1 || true; }
trap cleanup EXIT

docker pull -q "drumsergio/ownhealth:$v" >/dev/null
docker network create "$tag" >/dev/null
# A throwaway database on tmpfs; the password only exists inside this network for a minute.
docker run -d --name "$tag-db" --network "$tag" --network-alias db \
  -e POSTGRES_PASSWORD=fixture-only --tmpfs /var/lib/postgresql/data:rw postgres:17.11 >/dev/null
for _ in $(seq 1 60); do
  docker exec "$tag-db" pg_isready -U postgres -h 127.0.0.1 >/dev/null 2>&1 && break
  sleep 1
done
# Its keys are drawn for this run and thrown away: the backup leaves them out.
docker run -d --name "$tag-app" --network "$tag" -p "127.0.0.1:$port:8080" \
  -e OWNHEALTH_DATABASE_URL=postgresql://postgres:fixture-only@db:5432/postgres \
  -e OWNHEALTH_BASE_URL="http://127.0.0.1:$port" -e OWNHEALTH_JOB_POLL_SECONDS=1 \
  -e OWNHEALTH_DEMO=1 -e OWNHEALTH_DEV_AUTH=1 \
  -e OWNHEALTH_SECRETS_KEY="$(openssl rand -base64 32)" -e OWNHEALTH_SECRET_KEY="$(openssl rand -hex 48)" \
  "drumsergio/ownhealth:$v" ownhealth serve >/dev/null
ok=
for _ in $(seq 1 120); do
  if docker exec "$tag-app" ownhealth healthcheck >/dev/null 2>&1; then ok=1; break; fi
  sleep 1
done
if [ -z "$ok" ]; then docker logs "$tag-app" | tail -20 >&2; echo "$v did not start" >&2; exit 1; fi

python3 - "http://127.0.0.1:$port" <<'PY' || { docker logs "$tag-app" 2>&1 | tail -40 >&2; exit 1; }
import json, sys, time, urllib.error, urllib.request, uuid

base = sys.argv[1]
MEN, WOMEN = "248153007", "248152002"


def call(path, data=None, kind="application/json"):
    req = urllib.request.Request(base + path, data=data, headers={"accept": "application/json", "origin": base})
    if data is not None:
        req.add_header("content-type", kind)
    try:
        with urllib.request.urlopen(req, timeout=30) as r:
            return json.load(r)
    except urllib.error.HTTPError as e:
        sys.exit(f"{path}: {e.code} {e.read().decode()[:800]}")


def q(value, unit):
    return {"value": value, "unit": unit, "system": "http://unitsofmeasure.org", "code": unit}


def for_sex(code, high):
    return {"high": q(high, "mg/dL"), "appliesTo": [{"coding": [{"system": "http://snomed.info/sct", "code": code}]}]}


def glucose(rid, day, value, ranges):
    return {"resourceType": "Observation", "id": rid, "status": "final", "subject": {"reference": "Patient/p"},
            "category": [{"coding": [{"system": "http://terminology.hl7.org/CodeSystem/observation-category", "code": "laboratory"}]}],
            "code": {"coding": [{"system": "http://loinc.org", "code": "2345-7"}], "text": "Glucose"},
            "effectiveDateTime": f"2026-05-{day:02}T09:00:00+02:00",
            "valueQuantity": q(value, "mg/dL"), "referenceRange": ranges}


def results(prefix, day):
    mixed = {"low": q(3.9, "mmol/L"), "high": q(100, "mg/dL")}
    return [glucose(f"{prefix}-two-scales", day, 121, [mixed]),
            glucose(f"{prefix}-only-women", day + 1, 61, [for_sex(WOMEN, 40)]),
            glucose(f"{prefix}-first-of-two", day + 2, 62, [for_sex(WOMEN, 40), for_sex(MEN, 80)]),
            glucose(f"{prefix}-everyone", day + 3, 123, [{"low": q(70, "mg/dL"), "high": q(100, "mg/dL")}]),
            glucose(f"{prefix}-range-removed", day + 4, 64, [for_sex(WOMEN, 40), for_sex(MEN, 50)])]


def upload(name, patient, observations):
    bundle = {"resourceType": "Bundle", "id": name, "type": "collection",
              "entry": [{"fullUrl": f"urn:uuid:{uuid.uuid5(uuid.NAMESPACE_URL, name + r['resourceType'] + r['id'])}", "resource": r}
                        for r in [patient, *observations]]}
    edge = "fixture-boundary"
    body = (f'--{edge}\r\ncontent-disposition: form-data; name="profile"\r\n\r\nalex\r\n'
            f'--{edge}\r\ncontent-disposition: form-data; name="files"; filename="{name}.json"\r\n'
            f'content-type: application/fhir+json\r\n\r\n{json.dumps(bundle)}\r\n--{edge}--\r\n').encode()
    print(name, json.dumps(call("/api/imports", body, f"multipart/form-data; boundary={edge}"))[:300])


alex = {"resourceType": "Patient", "id": "p", "name": [{"family": "Rivera", "given": ["Alex"]}],
        "birthDate": "1979-05-14", "gender": "male"}
other = {"resourceType": "Patient", "id": "p", "name": [{"family": "Nadie", "given": ["Persona"]}],
         "birthDate": "1950-01-01", "gender": "male"}
upload("imported", alex, results("imported", 1)[:4])
# one more stays open: an install is upgraded with results still waiting for review
waiting = glucose("reviewed-waiting", 16, 65, [for_sex(WOMEN, 40), for_sex(MEN, 80)])
upload("reviewed", other, [*results("reviewed", 11), waiting])

want = {f"reviewed-{k}" for k in ("two-scales", "only-women", "first-of-two", "everyone", "range-removed")}
held = {}
for _ in range(60):
    listed = call("/api/review?status=open&limit=200")
    for item in listed["items"]:
        text = json.dumps(item)
        for rid in want:
            if rid in text:
                held[rid] = item["id"]
    if len(held) == len(want):
        break
    time.sleep(1)
else:
    sys.exit(f"held {sorted(held)}; open: {json.dumps(listed)[:1500]}")
for rid, item in sorted(held.items()):
    edits = {"printed_ref_range": None} if rid.endswith("removed") else None
    print(rid, json.dumps(call(f"/api/review/{item}/accept", json.dumps({"edits": edits}).encode()))[:300])
PY

out="fixtures/upgrade/$v-ranges"
docker exec "$tag-db" psql -U postgres -At -F ' | ' -c "select s.import_ref, o.accepted_by, o.interpretation, \
  o.ref_low, o.ref_high, o.printed_ref_range, o.derivation_version from observation o join src s on s.id = o.src_id \
  where s.import_ref ~ '(imported|reviewed)-' order by 1"
docker exec "$tag-app" ownhealth backup /data/fixture >/dev/null
rm -rf "$out"
mkdir -p "$out"
for f in db.dump manifest.json; do docker cp "$tag-app:/data/fixture/$f" "$out/$f" >/dev/null; done
chmod -R u+rwX,go+rX "$out" # the backup is owner-only; the fixture is public synthetic data
echo "$out: $(du -sh "$out" | cut -f1)"

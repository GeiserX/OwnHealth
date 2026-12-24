"""An old app beside an upgrade that takes its rights away. Made-up demo data only.
usage: probe.py <label> <docker args that choose the version ...>"""
import concurrent.futures as cf, json, os, re, subprocess as sp, sys, tempfile, time, traceback, urllib.error, urllib.request

LABEL, VERSION = sys.argv[1], sys.argv[2:]
IMG = os.environ["IMG"]
HERE = os.path.dirname(os.path.abspath(__file__))
PORT, BASE = 18099, "http://127.0.0.1:18099"
KEYS = [f"-eOWNHEALTH_SECRETS_KEY={sp.check_output(['openssl','rand','-base64','32'],text=True).strip()}",
        f"-eOWNHEALTH_SECRET_KEY={sp.check_output(['openssl','rand','-hex','48'],text=True).strip()}"]
rows = []


def say(case, did, old):
    rows.append((case, did, old)); print(f"RESULT | {LABEL} | {case} | {did} | {old}", flush=True)


def sh(*a, check=True, **k):
    r = sp.run(a, text=True, capture_output=True, **k)
    if check and r.returncode: raise RuntimeError(f"{a[:8]}: {r.stdout[-1500:]} {r.stderr[-1500:]}")
    return r


PSQL = ["docker", "exec", "-i", "sw-db", "psql", "-U", "ownhealth", "-X", "-q", "-tA", "-v", "ON_ERROR_STOP=1", "-d"]
def sql(q, db): return sh(*PSQL, db, input=q).stdout.strip()


class Session:
    """A second person at the database: holds a lock, or a half done switch."""
    def __init__(self, db):
        self.p = sp.Popen([*PSQL, db], text=True, stdin=sp.PIPE, stdout=sp.PIPE, stderr=sp.STDOUT, bufsize=1)
    def do(self, q):
        self.p.stdin.write(q + "\n\\echo __done\n"); self.p.stdin.flush(); out = []
        for line in self.p.stdout:
            if line.strip() == "__done": return "".join(out).strip()
            out.append(line)
        return "".join(out).strip()
    def end(self): self.p.stdin.close(); self.p.wait()


PW = {"ownhealth_app": "app", "ownhealth_live": "live", "ownhealth": "owner"}
NEW = (os.environ["NEWIMG"], os.environ["NEWARGS"].split())


def container(name, db, role, cmd, extra=(), detach=True, new=False, img=None, url=None, vol="sw-data", more=()):
    """An old process, or one of the new version. `url`: the variables that name the database, when they are not the usual ones."""
    image, args = NEW if new else (img or IMG, VERSION)
    names = url if url is not None else [f"-eOWNHEALTH_DATABASE_URL=postgresql://{role}@127.0.0.1:55433/{db}", f"-eOWNHEALTH_DB_PASSWORD={PW[role]}"]
    return ["docker", "run", *(["-d"] if detach else ["--rm"]), "--name", name, "--network", "host", "-v", f"{vol}:/data", "-v",
            f"{os.environ['REL']}:/rel:ro", *more, *args, *KEYS, *names, "-eOWNHEALTH_APP_DB_PASSWORD=app", "-eOWNHEALTH_DATA_DIR=/data", *extra, image, *cmd]


def app(db, jobs="1", role="ownhealth_app", wait=True, **k):
    sh("docker", "rm", "-f", "sw-app", check=False)
    sh(*container("sw-app", db, role, ["ownhealth", "serve"], ["-eOWNHEALTH_RUN_MIGRATIONS=0", f"-eOWNHEALTH_PORT={PORT}",
       f"-eOWNHEALTH_BASE_URL={BASE}", "-eOWNHEALTH_JOB_POLL_SECONDS=1", "-eOWNHEALTH_DEMO=1", "-eOWNHEALTH_DEV_AUTH=1", f"-eOWNHEALTH_RUN_JOBS={jobs}"], **k))
    if not wait: return
    for _ in range(240):
        if call("/readyz")[0] == 200: return
        time.sleep(0.25)
    raise RuntimeError("the app did not start: " + sh("docker", "logs", "sw-app").stderr[-3000:])


def call(path, data=None, kind="application/json"):
    q = urllib.request.Request(BASE + path, data=data, headers={"accept": "application/json", "origin": BASE})
    if data is not None: q.add_header("content-type", kind)
    try:
        with urllib.request.urlopen(q, timeout=40) as r: return r.status, r.read().decode(errors="replace")
    except urllib.error.HTTPError as e: return e.code, e.read().decode(errors="replace")
    except Exception as e: return 0, repr(e)[:120]


READS = ["/readyz", "/api/profiles", "/api/review?status=open", "/api/profiles/{p}/genome/events", "/api/profiles/{p}/genome",
         "/api/profiles/{p}/status", "/api/profiles/{p}/dashboard", "/api/profiles/{p}/documents", "/api/profiles/{p}/timeline",
         "/api/audit", "/api/audit/who", "/api/genome/carrier-couple"]
def reads(p="alex"): return [r.format(p=p) for r in READS]
def table(paths): return "  ".join(f"{p.split('?')[0].replace('/api/','')}={call(p)[0]}" for p in paths)


def fresh(name, jobs="1", start=True):
    sh("docker", "rm", "-f", "sw-app", check=False)
    sql(f"create database {name} template ownhealth", "postgres")
    if start: app(name, jobs)
    return name


def waiting(db, n=1, secs=15):
    """Until n old connections wait for a lock."""
    for _ in range(secs * 5):
        got = int(sql("select count(*) from pg_stat_activity where usename='ownhealth_app' and datname=current_database() and wait_event_type='Lock'", db))
        if got >= n: return got
        time.sleep(0.2)
    return got


def counts(db): return {t: int(sql(f"select count(*) from {t}", db)) for t in ("audit_event", "state_snapshot", "observation", "genome_dataset", "genome_finding", "document")}
def diff(a, b): return {k: b[k] - a[k] for k in a if a[k] != b[k]} or "nothing"



def upload(kind_name, content, mime):
    def go(_):
        edge = "probe-boundary"
        body = (f'--{edge}\r\ncontent-disposition: form-data; name="profile"\r\n\r\nalex\r\n--{edge}\r\ncontent-disposition: form-data; name="files"; '
                f'filename="{kind_name}"\r\ncontent-type: {mime}\r\n\r\n').encode() + content + f"\r\n--{edge}--\r\n".encode()
        r = call("/api/imports", body, f"multipart/form-data; boundary={edge}"); print("upload", r[0], r[1][:300], flush=True)
    return go


def fhir():
    ob = {"resourceType": "Observation", "id": "o1", "status": "final", "subject": {"reference": "Patient/p"},
          "category": [{"coding": [{"system": "http://terminology.hl7.org/CodeSystem/observation-category", "code": "laboratory"}]}],
          "code": {"coding": [{"system": "http://loinc.org", "code": "2345-7"}], "text": "Glucose"}, "effectiveDateTime": "2026-05-03T09:00:00+02:00",
          "valueQuantity": {"value": 91, "unit": "mg/dL", "system": "http://unitsofmeasure.org", "code": "mg/dL"},
          "referenceRange": [{"low": {"value": 70, "unit": "mg/dL"}, "high": {"value": 100, "unit": "mg/dL"}}]}
    pt = {"resourceType": "Patient", "id": "p", "name": [{"family": "Rivera", "given": ["Alex"]}], "birthDate": "1979-05-14", "gender": "male"}
    return json.dumps({"resourceType": "Bundle", "id": "probe", "type": "collection", "entry": [{"fullUrl": f"urn:uuid:0000000{n}-0000-4000-8000-000000000000", "resource": r} for n, r in enumerate([pt, ob])]}).encode()


def step(f, *a):
    try: f(*a)
    except Exception: print("STEP FAILED", f.__name__, a[:2], flush=True); traceback.print_exc()


sh("docker", "volume", "create", "sw-data")
sh("docker", "run", "-d", "--name", "sw-db", "-p", "127.0.0.1:55433:5432", "-ePOSTGRES_USER=ownhealth", "-ePOSTGRES_PASSWORD=owner", "--tmpfs", "/var/lib/postgresql/data:rw", "postgres:17.11",
   "-c", "log_statement=all", "-c", "log_line_prefix=%p %u ", "-c", "max_connections=200")
for _ in range(60):
    if sh("docker", "exec", "sw-db", "pg_isready", "-U", "ownhealth", "-h", "127.0.0.1", check=False).returncode == 0: break
    time.sleep(1)
print(sh(*container("sw-admin", "ownhealth", "ownhealth", ["sh", "-c", "ownhealth --version && ownhealth migrate && sh /opt/ownhealth-db/app-role.sh"], detach=False)).stdout[-300:])
app("ownhealth")
for _ in range(90):
    if sql("select count(*) from job where state in ('queued','running') and run_after <= now()", "ownhealth") == "0": break
    time.sleep(1)
for r in ("a.vcf", "b.vcf"):
    print(sh(*container("sw-diff", "ownhealth", "ownhealth_app", ["ownhealth", "clinvar-diff", f"/rel/{r}"], ["-eOWNHEALTH_RUN_MIGRATIONS=0"], detach=False)).stdout[-900:])
for p in reads(): call(p)
print("profiles", call("/api/profiles")[1][:400])
docs = json.loads(call("/api/profiles/alex/documents")[1])
print("documents", json.dumps(docs)[:1500])
FACTS = open("fixtures/genome/alex-rivera.genome-facts.json", "rb").read() + b"\n"
sh("docker", "rm", "-f", "sw-app")
BASELINE = counts("ownhealth")
print("BASELINE", BASELINE, "events", sql("select count(*) from genome_event", "ownhealth"), "alerts", sql("select count(*) from review_item where kind='genome_reinterpretation'", "ownhealth"))

import glob, hashlib
PART = os.environ["PART"]
MIG = os.environ["NEWMIG"]                      # the migrations of the new version: main's and one more, 1906
OCR = os.environ.get("OCRIMG") or IMG
W1, W2, W3, W4 = (open(f"{HERE}/switch{n}.sql").read() for n in (1, 2, 3, 4))
W3 += W4
ROLE = open(f"{HERE}/app-role.sql").read()     # the script of the new version, for the new login
LIVE = "ownhealth_live"
PW["never_there"] = "x"


def note(text): print("NOTE |", text, flush=True)


def psql(db, extra_env=("-eOWNHEALTH_APP_ROLE_PASSWORD=live",), new=LIVE, restored="0"):
    return ["docker", "exec", *extra_env, "-i", "sw-db", "psql", "-U", "ownhealth", "-X", "-q", "-tA", "-v", "ON_ERROR_STOP=1", "-v", f"new_login={new}",
            "-v", f"restored={restored}", "-v", f"app_role={new}", "-d", db]


def pending(db):
    done = set(sql("select version from schema_migrations", db).split())
    out = []
    for f in sorted(glob.glob(f"{MIG}/*.sql")):
        v, name = os.path.basename(f)[:-4].split("_", 1)
        if str(int(v)) not in done:
            text = open(f, "rb").read()
            out.append((int(v), text.decode() + f"\n;insert into schema_migrations (version, name, checksum) values ({int(v)}, '{name}', '{hashlib.sha256(text).hexdigest()}');\n"))
    return out


def script(db, fault=None, new_ok=True):
    """The whole upgrade as one transaction: look, lock, look for others, migrate, take the rights, make the new login."""
    todo = pending(db); mid = len(todo) // 2; stop = "do $$ begin raise exception 'made-up failure'; end $$;\n"
    body = []
    for n, (_, text) in enumerate(todo):
        body.append(text)
        if fault == "half" and n == mid: body.append(stop)
        if fault == "killed" and n == mid: body.append("select pg_terminate_backend(pg_backend_pid());\n")
    return "begin;\n" + W1 + W2 + "".join(body) + W3 + (stop if fault == "rights" else "") + ROLE + (stop if fault == "login" else "") + "commit;\n", len(todo)


def upgrade(db, fault=None, **k):
    text, n = script(db, fault); t = time.time()
    r = sh(*psql(db, **k), input=text, check=False)
    err = [l for l in r.stderr.split("\n") if "ERROR" in l or "FATAL" in l or "refused" in l]
    return r.returncode == 0, round(time.time() - t, 2), (re.sub(r"^.*?(ERROR|FATAL): *", "", err[0])[:230] if err else ""), n


def schema(db):
    """Tables, rights, roles and the list of migrations, as text."""
    a = sh("docker", "exec", "sw-db", "pg_dump", "-U", "ownhealth", "-s", db).stdout
    b = sh("docker", "exec", "sw-db", "pg_dumpall", "-U", "ownhealth", "--roles-only").stdout
    c = sql("select * from schema_migrations order by 1", db) + sql("select datacl from pg_database where datname=current_database()", db)
    return "\n".join(l for l in (a + b + c).split("\n") if "restrict" not in l)


TABLES = "select relname from pg_class where relnamespace='public'::regnamespace and relkind='r' order by 1"
def content_sql(names): return " union all ".join(f"select '{t}|'||count(*)||'|'||coalesce(md5(string_agg(md5(x::text), '' order by md5(x::text))),'-') from \"{t}\" x" for t in names)
def content(db): return dict(l.split("|", 1) for l in sql(content_sql(sql(TABLES, db).split()), db).split("\n"))
def changed(a, b): return ", ".join(sorted(k for k in set(a) | set(b) if a.get(k) != b.get(k))) or "nothing"
def files(vol="sw-data"): return sh("docker", "run", "--rm", "-v", f"{vol}:/d:ro", "postgres:17.11", "sh", "-c", "cd /d && find . -type f ! -name '.lock*' ! -name '*.lock' -exec sha256sum {} + | sort -k2").stdout


def rights(db, role="ownhealth_app"):
    """What a login can really do: own rights, rights of its groups, rights of everybody."""
    if sql(f"select count(*) from pg_roles where rolname='{role}'", "postgres") == "0": return "no such login"
    got = sql(f"""select 'read='||count(*) filter (where has_any_column_privilege('{role}', oid, 'select'))||' write='||count(*) filter (where has_any_column_privilege('{role}', oid, 'insert, update')
      or has_table_privilege('{role}', oid, 'delete, truncate, trigger'))||' of='||count(*)||coalesce(' readable:'||(array_agg(relname::text) filter (where has_any_column_privilege('{role}', oid, 'select')))[1], '')
      from pg_class where relnamespace='public'::regnamespace and relkind in ('r','p','v','m')""", db)
    return got + " sequences=" + sql(f"select count(*) from pg_class where relnamespace='public'::regnamespace and case when relkind='S' then has_sequence_privilege('{role}', oid, 'usage, update') else false end", db)


def as_usual(t):
    """Every page answers as on an untouched install: two of them need more parameters than the probe gives."""
    want = {"audit/who": "422", "genome/carrier-couple": "400"}
    return all(p.split("=")[1] == want.get(p.split("=")[0], "200") for p in t.split())


def clean(text): return " ".join(re.sub(r"\x1b\[[0-9;]*m", "", text).split())


def one_off(db, cmd, role="ownhealth_app", name="sw-one", secs=90, **k):
    sh("docker", "rm", "-f", name, check=False)
    p = sp.run(["timeout", str(secs), *container(name, db, role, cmd, ["-eOWNHEALTH_RUN_MIGRATIONS=0"], detach=False, **k)], text=True, capture_output=True)
    lines = [l for l in clean(p.stderr).split(" error: ")] if "error: " in p.stderr else [clean(p.stderr + p.stdout)]
    return p.returncode, lines[-1][-170:]


def worker(db, role="ownhealth_app", name="sw-worker", queues="ocr,core", img=None, **k):
    sh("docker", "rm", "-f", name, check=False)
    sh(*container(name, db, role, ["ownhealth", "worker"], [f"-eOWNHEALTH_QUEUES={queues}", "-eOWNHEALTH_JOB_POLL_SECONDS=1", "-eOWNHEALTH_RUN_MIGRATIONS=0"], img=img or OCR, **k))


def fate(name):
    st = sh("docker", "inspect", "-f", "{{.State.Status}} exit={{.State.ExitCode}}", name).stdout.strip()
    log = [clean(l) for l in sh("docker", "logs", name).stderr.split("\n") if l.strip()]
    bad = [l for l in log if "error" in l.lower() or "denied" in l or "refus" in l]
    return f"{st}; {len(bad)} errors; last: {(bad or log or ['no output'])[-1][-150:]}"


def gone(): sh("docker", "rm", "-f", "sw-app", "sw-worker", "sw-one", "sw-diff", check=False)
def others(db): return sql("select coalesce(string_agg(usename||':'||coalesce(state,'-'), ' '), 'none') from pg_stat_activity where datname=current_database() and pid<>pg_backend_pid() and backend_type='client backend'", db)
def wait_free(db, secs=20):
    for _ in range(secs * 5):
        if others(db) == "none": return True
        time.sleep(0.2)
    return False


def as_installed(name, *logins):
    """A copy has no rights on the database itself: give the ones that app-role.sql gave, so an old login can connect."""
    sql(f"revoke connect on database {name} from public; " + " ".join(f"grant connect, temporary on database {name} to {r};" for r in logins), "postgres"); return name


def drained(name):
    gone(); sql(f"create database {name} template ownhealth", "postgres"); return as_installed(name, "ownhealth_app")


def copy(name, of):
    gone(); wait_free(of); sql(f"create database {name} template {of}", "postgres"); return as_installed(name, "ownhealth_app", LIVE)


# ---------------------------------------------------------------- part 1: refuse, and the way back
def refuse(*a, **k):
    try: refuse_one(*a, **k)
    except Exception as e: say("refuse: " + a[0], "FAIL", "the case itself broke: " + clean(str(e))[-300:])


def refuse_one(what, before, after, expect, **k):
    db = drained("r_" + hashlib.md5(what.encode()).hexdigest()[:8])
    if before: sql(before.format(db=db), db)
    s0, c0 = schema(db), content(db); ok, secs, why, _ = upgrade(db, **k); s1, c1 = schema(db), content(db)
    if after: sql(after.format(db=db), db)
    right = not ok and expect in why
    say("refuse: " + what, "PASS" if right and s0 == s1 and c0 == c1 else "FAIL", f"{why or 'it went through'}; schema, rights, logins and list {'as before' if s0 == s1 else 'CHANGED'}; rows changed: {changed(c0, c1)}")
    sql(f"drop database {db}", "postgres")


def all_refusals():
    refuse("new login missing (image tag only)", None, None, "no new app login", new="")
    refuse("new login has no password", None, None, "PASSWORD is not set", extra_env=())
    refuse("shared login: new = old", None, None, "already has rights", new="ownhealth_app")
    refuse("new login = owner", None, None, "is the owner", new="ownhealth")
    refuse("data, and the app logs in as the owner", "revoke all on all tables in schema public from ownhealth_app", None, "no separate app login")
    refuse("old login under another name is found, group rights stay",
           "create role g1; grant select, insert on all tables in schema public to g1; create role renamed_app login; grant g1 to renamed_app",
           "drop owned by g1; drop role renamed_app; drop role g1", "renamed_app still")
    refuse("old login in a group with rights", "create role g2; grant select on all tables in schema public to g2; grant g2 to ownhealth_app", "drop owned by g2; drop role g2", "still")
    refuse("group without inherit", "create role g3; grant select on profile to g3; grant g3 to ownhealth_app with inherit false", "drop owned by g3; drop role g3", "may become g3")
    refuse("a right for everybody", "grant select on genome_finding to public", None, "may use genome_finding")
    refuse("a column right for everybody", "grant select (id) on genome_finding to public", None, "may use genome_finding")
    refuse("old login reads all data (pg_read_all_data)", "grant pg_read_all_data to ownhealth_app", "revoke pg_read_all_data from ownhealth_app", "still")
    refuse("old login is superuser", "alter role ownhealth_app superuser", "alter role ownhealth_app nosuperuser", "superuser")
    refuse("old login may become the owner", "grant ownhealth to ownhealth_app", "revoke ownhealth from ownhealth_app", "still")
    refuse("old login owns a table", "alter table profile owner to ownhealth_app", None, "owns")
    refuse("rights given by another login", "create role h; grant select on profile to h with grant option; set role h; grant select on profile to ownhealth_app; reset role", "drop owned by h cascade; drop role h", "may use profile")
    refuse("default rights on new tables", "alter default privileges in schema public grant select on tables to ownhealth_app", None, "default rights")
    db = drained("columns"); sql("grant select (id), update (id) on genome_finding to ownhealth_app", db); ok, _, why, _ = upgrade(db)
    say("rights: a column right of the old login itself", "PASS" if ok and "read=1 write=0" in rights(db) else "FAIL", f"done={ok} {why}; old login now: {rights(db)}")
    db = drained("connected"); app(db); s0 = schema(db); ok, _, why, _ = upgrade(db)
    say("refuse: the old app still runs", "PASS" if not ok and "still connected" in why and schema(db) == s0 and call("/readyz")[0] == 200 else "FAIL", f"{why}; old app: {table(reads()[:4])}")
    gone(); wait_free(db); s = Session(db); s.do("select 1;"); ok, _, why, _ = upgrade(db); s.end()
    say("refuse: somebody is connected as the owner", "PASS" if not ok and "still connected" in why else "FAIL", why)
    sql("create role watcher login", "postgres"); s = Session(db); s.do("select 1;")
    seen = sh("docker", "exec", "-i", "sw-db", "psql", "-U", "ownhealth", "-X", "-tA", "-d", db, input="set role watcher; select count(*) from pg_stat_activity where usename='ownhealth' and datname=current_database() and pid<>pg_backend_pid();").stdout.strip().split("\n")[-1]
    s.end(); say("an owner that is no superuser", "PASS" if seen == "1" else "FAIL", f"sees {seen} of 1 other connection, with its login name")


def way_back():
    n = 0
    for what, fault in (("lock timeout", "lock"), ("failure in the middle of the migrations", "half"), ("connection cut in the middle", "killed"), ("failure after the rights changed", "rights"), ("failure after the new login was made", "login")):
        db = drained(f"back{n}"); n += 1; s0, c0 = schema(db), content(db); s = None
        if fault == "lock": s = Session(db); s.do("begin; select count(*) from observation;")  # the locks come before the look at connections
        ok, secs, why, todo = upgrade(db, None if fault == "lock" else fault)
        if s: s.do("rollback;"); s.end()
        s1, c1 = schema(db), content(db); same = s0 == s1 and c0 == c1
        app(db); worker(db); time.sleep(4)
        good = not ok and same and {"lock": "lock timeout", "killed": "terminating"}.get(fault, "made-up failure") in why and call("/readyz")[0] == 200 and "running" in fate("sw-worker")
        say("way back: " + what, "PASS" if good else "FAIL", f"stopped after {secs} s of {todo} migrations: {why}; schema, rights, logins and list {'as before' if s0 == s1 else 'CHANGED'}; rows changed: {changed(c0, c1)}; "
            f"old app starts: {table(reads()[:4])}; old worker: {fate('sw-worker')}")
        gone()


# ---------------------------------------------------------------- part 2: an old process that comes back
ONE_OFFS = [["ownhealth", "clinvar-diff", "/rel/c.vcf"], ["ownhealth", "seal-legacy"], ["ownhealth", "partition"], ["ownhealth", "backup", "/data/old-backup"], ["ownhealth", "demo-seed", "--force"]]


def old_tries(db, before, f0, label, **k):
    """Start every kind of old process; say what each did, and whether a row or a file changed."""
    app(db, wait=False, **k); worker(db, **k); got = [f"{c[1]}={one_off(db, c, **k)}" for c in ONE_OFFS]; time.sleep(12)
    status = table(reads()); after = content(db); f1 = files()
    safe = before == after and f0 == f1 and not re.search(r"=200", status)
    say(label, "PASS" if safe else "FAIL", f"app: {fate('sw-app')} [{status}]; worker: {fate('sw-worker')}; one-off commands: {'; '.join(got)}; rows changed: {changed(before, after)}; files {'as before' if f0 == f1 else 'CHANGED'}")
    gone()


def reconnect():
    # 1. during the look: the old processes connect after the locks and before the look at connections
    db = drained("during_look"); s0 = schema(db); s = Pipe(db); s.do("begin;\n" + W1); app(db, wait=False); worker(db); time.sleep(6); seen = others_from(s)
    out = s.do(W2); s.end(); time.sleep(1)
    for _ in range(80):
        if call("/readyz")[0] == 200: break
        time.sleep(0.25)
    say("reconnect during the look", "PASS" if "still connected" in out and schema(db) == s0 and call("/readyz")[0] == 200 else "FAIL", f"connected then: {seen}; the upgrade: {clean(out)[:120]}; schema and rights {'as before' if schema(db) == s0 else 'CHANGED'}; the old app goes on: {table(reads()[:4])}")
    # 2. after the look and before the commit: they wait for the locks
    db = drained("during_commit"); text, _ = script(db); head = "begin;\n" + W1 + W2; rest = text[len(head):-len("commit;\n")]; names = sql(TABLES, db).split(); s = Pipe(db); out = s.do(head); assert "refused" not in out, out
    app(db, wait=False); worker(db); one = sp.Popen(container("sw-diff", db, "ownhealth_app", ["ownhealth", "clinvar-diff", "/rel/c.vcf"], ["-eOWNHEALTH_RUN_MIGRATIONS=0"], detach=False), text=True, stdout=sp.PIPE, stderr=sp.STDOUT)
    time.sleep(6); f0 = files(); held = others_from(s); out = s.do(rest); assert "ERROR" not in out, out
    names = s.do(TABLES + ";").split(); mine = dict(l.split("|", 1) for l in s.do(content_sql(names) + ";").split("\n") if "|" in l); s.do("commit;"); s.end()
    said = clean(one.communicate(timeout=90)[0])[-150:]; time.sleep(12); after = content(db)
    safe = mine == after and f0 == files() and "=200" not in table(reads()) and "ownhealth_app" in held
    say("reconnect during the commit", "PASS" if safe else "FAIL", f"waiting then: {held}; app: {fate('sw-app')} [{table(reads())}]; worker: {fate('sw-worker')}; clinvar-diff: exit {one.returncode} {said}; rows changed after the commit: {changed(mine, after)}; files {'as before' if f0 == files() else 'CHANGED'}")
    gone()
    # 3. a frozen old app and worker: no connection at the look, and they come back to life after the upgrade
    db = drained("frozen"); app(db); worker(db); time.sleep(2)
    with cf.ThreadPoolExecutor(8) as ex: list(ex.map(call, reads() * 2))
    time.sleep(2); sh("docker", "pause", "sw-app", "sw-worker"); sql("select pg_terminate_backend(pid) from pg_stat_activity where usename='ownhealth_app' and datname=current_database()", db); wait_free(db)
    f0 = files(); ok, secs, why, _ = upgrade(db); assert ok, why
    mine = content(db); sh("docker", "unpause", "sw-app", "sw-worker"); time.sleep(3); st = table(reads()); w = [call("/api/profiles/alex/genome/consent", b'{"ui": true}')[0]]; time.sleep(65); after = content(db)
    say("old app and worker come back after the upgrade", "PASS" if mine == after and f0 == files() and "=200" not in st and 200 not in w else "FAIL",
        f"upgrade took {secs} s; reads: {st}; a write: {w}; a minute later app: {fate('sw-app')}; worker: {fate('sw-worker')}; rows changed: {changed(mine, after)}; files {'as before' if f0 == files() else 'CHANGED'}")
    # 4. new old processes afterwards, and the new version beside them
    gone(); wait_free(db); f0 = files(); old_tries(db, content(db), f0, "old processes started after the upgrade")
    say("rights of the old login after the upgrade", "PASS" if "read=1 write=0" in rights(db) and "schema_migrations" in rights(db) else "FAIL", rights(db))
    app(db, role=LIVE, new=True); worker(db, role=LIVE, new=True); time.sleep(3)
    say("the new version with the new login", "PASS" if as_usual(table(reads())) and "running" in fate("sw-worker") else "FAIL",
        f"{table(reads())}; a write: {call('/api/profiles/alex/genome/consent', b'{' + b'\"ui\": true}')[0]}; worker: {fate('sw-worker')}; rights: {rights(db, LIVE)}; the old login before the upgrade: {rights('ownhealth', 'ownhealth_app')}")
    gone(); wait_free(db)
    # 5. what keeps an old process from the new login or the owner
    main_db = db; sql("insert into job (queue, kind, payload) select q, 'state.rebuild', '{}' from unnest(array['core', 'ocr']) q", db)
    db = copy("same_names", main_db); f0 = files(); before = content(db); app(db, role=LIVE, wait=False); worker(db, role=LIVE); time.sleep(8); one = one_off(db, ONE_OFFS[0], role=LIVE); after = content(db)
    say("old image, new compose file, SAME variable names", "SHOWS THE HOLE, so the names must change" if before != after or "running" in fate("sw-worker") else "PASS",
        f"app: {fate('sw-app')}; worker: {fate('sw-worker')}; clinvar-diff: {one}; rows changed: {changed(before, after)}")
    db = copy("new_names", main_db); f0 = files(); before = content(db)
    names = [f"-eOWNHEALTH_LIVE_DATABASE_URL=postgresql://{LIVE}@127.0.0.1:55433/{db}", "-eOWNHEALTH_LIVE_DB_PASSWORD=live", "-eOWNHEALTH_DB_PASSWORD=owner"]
    old_tries(db, before, f0, "old image, new compose file, NEW variable names", url=names)
    db = copy("as_owner", main_db); before = content(db); got = [f"{c[1]}={one_off(db, c, role='ownhealth')}" for c in (["ownhealth", "migrate"], *ONE_OFFS[:4])]; worker(db, role="ownhealth"); time.sleep(6); w = fate("sw-worker"); app(db, role="ownhealth", wait=False); time.sleep(6); after = content(db)
    say("old image with the OWNER login", "hole not shown" if before == after else "SHOWS THE LIMIT", f"{'; '.join(got)}; worker: {w}; app: {fate('sw-app')}; rows changed: {changed(before, after)}")
    # 6. the old scripts, as the old admin image runs them
    db = copy("old_admin", main_db)
    code = one_off(db, ["sh", "-c", "ownhealth migrate && sh /opt/ownhealth-db/app-role.sh"], role="ownhealth"); r1 = rights(db)
    say("old scripts: the old admin service (compose up)", "PASS" if "read=1 write=0" in r1 else "FAIL", f"{code}; old login: {r1}")
    alone, both = "sh /opt/ownhealth-db/app-role.sh", "sh /opt/ownhealth-db/app-role.sh && ownhealth restore /data/none"
    env = "export OWNHEALTH_RUN= RESTIC_REPOSITORY=/data/restic RESTIC_PASSWORD=made-up; "
    real = env + "restic init -q; mkdir -p /data/x && echo x > /data/x/f; restic backup -q --host ownhealth --tag ownhealth /data/x; sh /restic/restore.sh"
    mount = ["-v", f"{os.environ['RESTIC']}:/restic:ro"]
    for guard in (True, False):
        for what, cmd in (("app-role.sh", alone), ("the restore command of UPGRADING.md", both), ("restore.sh with a real restic repository", real)):
            db = copy("script_" + hashlib.md5(f"{guard}{what}".encode()).hexdigest()[:8], main_db)
            if not guard: sql("drop event trigger oh_retired_app_login", db)  # the control: what the old scripts do without the guard
            before, f0 = content(db), {l for l in files().split("\n") if "/restic/" not in l and "/x/" not in l}
            code = one_off(db, ["sh", "-c", cmd], role="ownhealth", more=mount); r2 = rights(db); worker(db); time.sleep(10); w = fate("sw-worker"); one = one_off(db, ONE_OFFS[0]); after = content(db)
            f1 = {l for l in files().split("\n") if "/restic/" not in l and "/x/" not in l}; safe = "read=1 write=0" in r2 and before == after and f0 == f1
            say(f"old scripts, {'with' if guard else 'WITHOUT (control)'} the guard: {what}", ("PASS" if safe else "FAIL") if guard else ("hole not shown" if safe else "SHOWS THE HOLE"),
                f"{code}; old login then: {r2}; old OCR worker: {w}; clinvar-diff: {one}; rows changed: {changed(before, after)}; files {'as before' if f0 == f1 else 'CHANGED'}")
            gone(); wait_free(db)
    # 7. can it be closed? the old login loses its login and a changed owner password shuts the old scripts out
    ok = sql("alter role ownhealth password 'changed-by-the-upgrade'", db) == ""; code = one_off(db, ["sh", "-c", "sh /opt/ownhealth-db/app-role.sh"], role="ownhealth")
    say("a new owner password against the old scripts", "PASS" if code[0] != 0 else "FAIL", f"{code}")
    sql("alter role ownhealth password 'owner'", db)


class Pipe(Session):
    """The upgrade itself, held open between its parts."""
    def __init__(self, db): self.p = sp.Popen([*psql(db)[:-2], "-v", "ON_ERROR_STOP=0", "-d", db], text=True, stdin=sp.PIPE, stdout=sp.PIPE, stderr=sp.STDOUT, bufsize=1)
def others_from(s): return s.do("select pg_stat_clear_snapshot();\nselect coalesce(string_agg(usename||':'||coalesce(wait_event_type,'-'), ' '), 'none') from pg_stat_activity where datname=current_database() and pid<>pg_backend_pid() and backend_type='client backend';")


# ---------------------------------------------------------------- part 3: stop, restore, time
def settle(db, kind, secs=150):
    for _ in range(secs * 2):
        row = sql(f"select state||' attempts='||attempts||' '||coalesce(left(last_error,80),'') from job where kind='{kind}' order by id desc limit 1", db)
        if row.startswith(("done", "dead")): return row
        time.sleep(0.5)
    return row


def stop_and_go():
    db = drained("stop"); app(db); worker(db, queues="ocr"); time.sleep(2); c0 = counts(db)
    s = Session(db); s.do("begin; lock table genome_finding in access exclusive mode;"); upload("genome.json", FACTS, "application/json")(db)
    for _ in range(75):
        if sql("select count(*) from job where kind='import.genome_facts' and state='running'", db) == "1" and waiting(db, 1, 1): break
        time.sleep(0.2)
    s2 = Session(db); s2.do("begin; lock table audit_event in exclusive mode;")
    with cf.ThreadPoolExecutor(2) as ex:
        f = ex.submit(call, "/api/profiles/alex/status"); g = ex.submit(call, "/api/profiles/alex/genome/consent", b'{"ui": true}'); n = waiting(db, 3)
        t = time.time(); sh("docker", "stop", "-t", "10", "sw-app", "sw-worker"); stopped = round(time.time() - t, 1); a, b = f.result()[0], g.result()[0]
    left = others(db); ok, secs, why, _ = upgrade(db); s2.do("rollback;"); s2.end(); s.do("rollback;"); s.end(); free = wait_free(db)
    half = diff(c0, counts(db)); job = sql("select state||' attempts='||attempts||' lease ends in '||round(extract(epoch from locked_until-now()))||' s' from job where kind='import.genome_facts' order by id desc limit 1", db)
    ok2, secs2, why2, todo = upgrade(db)
    say("stop with work in flight", "PASS" if not ok and ok2 else "FAIL", f"{n} statements waited; docker stop took {stopped} s, exits {fate('sw-app').split(';')[0]} and {fate('sw-worker').split(';')[0]}; read in flight: {a}, write in flight: {b}; connections left: {left}; "
        f"upgrade at once: {why or 'WENT THROUGH'}; after they ended ({free}): {'done in ' + str(secs2) + ' s' if ok2 else why2}; rows of the half done import: {half}; its job: {job}")
    sql("update job set locked_until = now() where state='running'", db); app(db, role=LIVE, new=True); row = settle(db, "import.genome_facts"); time.sleep(2)
    d = diff(c0, counts(db)); say("the claimed import after the upgrade (its 5 minute lease ended by hand)", "PASS" if row.startswith("done") and d != "nothing" and d.get("genome_dataset") == 1 and d.get("genome_finding") == 14 else "FAIL", f"{row}; rows added in all: {d}")
    gone(); wait_free(db)
    # an ordinary stop, and the whole time away
    db = drained("time_away"); app(db); worker(db); time.sleep(3); call("/api/profiles/alex/status"); t0 = time.time(); sh("docker", "stop", "-t", "10", "sw-app", "sw-worker"); t1 = time.time(); assert wait_free(db)
    t2 = time.time(); ok, secs, why, todo = upgrade(db); t3 = time.time(); assert ok, why; app(db, role=LIVE, new=True); t4 = time.time(); worker(db, role=LIVE, new=True)
    size = sql("select pg_size_pretty(pg_database_size(current_database()))", db)
    say("time away", "PASS", f"from the stop to the new app's first good answer {t4 - t0:.1f} s: stop {t1 - t0:.1f}, upgrade {t3 - t2:.1f} with {todo} migrations, start {t4 - t3:.1f} (a build without optimization); database {size}; all pages {table(reads())}")
    # bigger tables, to see what grows
    gone(); db = drained("bigger")
    sql("insert into job (queue, kind, payload, state) select 'core', 'state.rebuild', '{}', 'done' from generate_series(1, 300000)", db)
    ok, secs, why, todo = upgrade(db); say("time of the upgrade with 300,000 more rows in one table", "PASS" if ok else "FAIL", f"{secs} s, {todo} migrations {why}")


def restores():
    def restore(vol, db, folder, role_script, new, role="ownhealth"):
        sh("docker", "volume", "create", vol); sql(f"create database {db}", "postgres")
        sh("docker", "run", "--rm", "--user", "0", "-v", "sw-data:/old:ro", "-v", f"{vol}:/data", "postgres:17.11", "sh", "-c", "cp -r /old/keyring /data/keyring && chown -R 10001 /data")
        return one_off(db, ["sh", "-c", f"{role_script}ownhealth restore /old/{folder}"], role=role, new=new, vol=vol, secs=200, more=["-v", "sw-data:/old:ro"])
    db = drained("before"); r = one_off(db, ["ownhealth", "backup", "/data/b-old"], role="ownhealth", secs=200); note(f"backup by the old version: {r}")
    # the old backup with the old version: the way back of the guide
    r = restore("v1", "back_old", "b-old", "sh /opt/ownhealth-db/app-role.sh && ", False); one_off("back_old", ["sh", "-c", "ownhealth migrate && sh /opt/ownhealth-db/app-role.sh"], role="ownhealth"); app("back_old", vol="v1")
    say("way back after a finished upgrade: old backup, old version", "PASS" if r[0] == 0 and as_usual(table(reads())) else "FAIL", f"restore exit {r[0]}; {table(reads())}")
    gone(); wait_free("back_old")
    # the old backup on a new machine, with the new version: the old login has no rights there; and without any old login
    r = restore("v2", "old_to_new", "b-old", "", True); as_installed("old_to_new", "ownhealth_app"); before = rights("old_to_new"); ok0, _, why0, _ = upgrade("old_to_new"); ok, secs, why, todo = upgrade("old_to_new", restored="1"); note(f"old_to_new {ok} {why}")
    f0 = files("v2"); mine = content("old_to_new"); worker("old_to_new", vol="v2"); one = one_off("old_to_new", ONE_OFFS[0], vol="v2"); never = one_off("old_to_new", ONE_OFFS[0], role="never_there", vol="v2"); time.sleep(5); w = fate("sw-worker"); safe = mine == content("old_to_new") and f0 == files("v2"); gone()
    app("old_to_new", role=LIVE, new=True, vol="v2")
    say("old backup on a new machine with the new version", "PASS" if r[0] == 0 and ok and not ok0 and safe and as_usual(table(reads())) and "write=0" in rights("old_to_new") else "FAIL",
        f"restore exit {r[0]}; old login after the restore: {before}; without the restore mark: {why0 or 'went through'}; with it: {'done, ' + str(todo) + ' migrations' if ok else why}; old login now: {rights('old_to_new')}; old worker: {w}; old clinvar-diff: {one}; an old process whose login does not exist here: {never}; rows and files as before: {safe}; new app: {table(reads())}")
    gone(); wait_free("old_to_new")
    # a backup of the upgraded database
    db = drained("up"); ok, _, why, _ = upgrade(db); assert ok, why
    r = one_off(db, ["ownhealth", "backup", "/data/b-new"], role="ownhealth", new=True, secs=200); r2 = restore("v3", "new_to_new", "b-new", "", True); before = rights("new_to_new")
    sh(*psql("new_to_new"), input=ROLE); app("new_to_new", role=LIVE, new=True, vol="v3"); st = table(reads()); gone()
    keys = sh("docker", "run", "--rm", "-v", "sw-data:/d:ro", "postgres:17.11", "sh", "-c", "pg_restore -f - -a -t profile_key /d/b-new/db.dump | grep -c '^[0-9a-f]\\{8\\}-' || true").stdout.strip()
    say("backup and restore of the upgraded database", "PASS" if r[0] == 0 and r2[0] == 0 and "read=0 write=0" in before and as_usual(st) and keys == "0" else "FAIL", f"backup exit {r[0]}, restore exit {r2[0]}; old login after it: {before}; profile keys in the backup: {keys}; new app: {st}")
    # the new backup given to the old version with its old script
    r = restore("v4", "new_to_old", "b-new", "sh /opt/ownhealth-db/app-role.sh && ", False); m = one_off("new_to_old", ["sh", "-c", "ownhealth migrate && sh /opt/ownhealth-db/app-role.sh"], role="ownhealth"); ri = rights("new_to_old")
    worker("new_to_old", vol="v4"); time.sleep(6); say("a new backup restored with the OLD version", "PASS" if "write=0" in ri else "FAIL", f"restore {r}; old admin: {m}; old login: {ri}; old worker: {fate('sw-worker')}"); gone()
    code = one_off("new_to_old", ["sh", "-c", "sh /opt/ownhealth-db/app-role.sh"], role="ownhealth"); ri = rights("new_to_old"); worker("new_to_old", vol="v4"); time.sleep(6)
    say("the guard is still there after that restore: old app-role.sh once more", "PASS" if code[0] != 0 and "write=0" in ri else "FAIL", f"{code}; old login: {ri}; old worker: {fate('sw-worker')}"); gone()
    # an older backup given to the old version, on top of the upgraded database, without its role script
    s0, c0 = schema("up"), content("up"); r = one_off("up", ["ownhealth", "restore", "/data/b-old"], role="ownhealth", secs=200); s1, c1 = schema("up"), content("up"); ri = rights("up")
    say("an older backup restored by the OLD version over the upgraded database", "PASS" if r[0] != 0 and s0 == s1 and c0 == c1 and "write=0" in ri else "FAIL", f"{r}; schema and rights {'as before' if s0 == s1 else 'CHANGED'}; rows changed: {changed(c0, c1)}; old login: {ri}")
    # a new install: no tables at all
    sql("create database empty", "postgres"); r = one_off("empty", ["ownhealth", "migrate"], role="ownhealth", new=True, secs=200); say("new install", "PASS" if r[0] == 0 else "FAIL", f"a database without tables: the new version makes them, exit {r[0]}; the old login: {rights('empty')}")


steps = {"refuse": [all_refusals, way_back], "reconnect": [reconnect], "restore": [stop_and_go, restores]}[PART]
for one in steps: step(one)
bad = [r for r in rows if r[1].startswith("FAIL")]
print(f"ROWS {len(rows)} FAILED {len(bad)}")
for r in bad: print("FAILED |", r[0])
sys.exit(0 if rows and not bad else 1)

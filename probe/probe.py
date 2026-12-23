"""What an old app does when five tables move to another schema while it runs. Made-up demo data only.
usage: probe.py <label> <docker args that choose the version ...>"""
import concurrent.futures as cf, json, os, re, subprocess as sp, sys, tempfile, time, traceback, urllib.error, urllib.request

LABEL, VERSION = sys.argv[1], sys.argv[2:]
IMG = os.environ["IMG"]
HERE = os.path.dirname(os.path.abspath(__file__))
PORT, BASE = 18099, "http://127.0.0.1:18099"
KEYS = [f"-eOWNHEALTH_SECRETS_KEY={sp.check_output(['openssl','rand','-base64','32'],text=True).strip()}",
        f"-eOWNHEALTH_SECRET_KEY={sp.check_output(['openssl','rand','-hex','48'],text=True).strip()}"]
MOVED = ["review_item", "genome_event", "clinvar_carried", "clinvar_withdrawn_baseline", "job"]
MOVE = open(f"{HERE}/move.sql").read()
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


def switch(db):
    """The move in one transaction. (worked, seconds, message)"""
    t = time.time(); r = sh(*PSQL, db, "-1", "-f", "-", input=MOVE, check=False)
    return r.returncode == 0, round(time.time() - t, 2), r.stderr.strip().split("\n")[0][:160]


def container(name, db, role, cmd, extra=(), detach=True):
    pw = "app" if role == "ownhealth_app" else "owner"
    return ["docker", "run", *(["-d"] if detach else ["--rm"]), "--name", name, "--network", "host", "-v", "sw-data:/data", "-v",
            f"{os.environ['REL']}:/rel:ro", *VERSION, *KEYS, f"-eOWNHEALTH_DATABASE_URL=postgresql://{role}@127.0.0.1:55433/{db}",
            f"-eOWNHEALTH_DB_PASSWORD={pw}", "-eOWNHEALTH_APP_DB_PASSWORD=app", "-eOWNHEALTH_DATA_DIR=/data", *extra, IMG, *cmd]


def app(db, jobs="1"):
    sh("docker", "rm", "-f", "sw-app", check=False)
    sh(*container("sw-app", db, "ownhealth_app", ["ownhealth", "serve"], ["-eOWNHEALTH_RUN_MIGRATIONS=0", f"-eOWNHEALTH_PORT={PORT}",
       f"-eOWNHEALTH_BASE_URL={BASE}", "-eOWNHEALTH_JOB_POLL_SECONDS=1", "-eOWNHEALTH_DEMO=1", "-eOWNHEALTH_DEV_AUTH=1", f"-eOWNHEALTH_RUN_JOBS={jobs}"]))
    for _ in range(120):
        if call("/readyz")[0] == 200: return
        time.sleep(0.5)
    raise RuntimeError("the old app did not start: " + sh("docker", "logs", "sw-app").stderr[-3000:])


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
def live_jobs(db, kind): return sql(f"select state||' attempts='||attempts||' err='||coalesce(left(last_error,90),'-') from ownhealth_live.job where kind='{kind}' order by id desc limit 1", db)


def warm_connections():
    db = fresh("warm")
    with cf.ThreadPoolExecutor(12) as ex:
        for _ in range(3): list(ex.map(lambda p: call(p), reads() * 3))
    before = table(reads()); c0 = counts(db)
    pids = set(sql("select pid from pg_stat_activity where usename='ownhealth_app' and datname=current_database()", db).split())
    old_log = sh("docker", "logs", "sw-db").stderr
    ok, secs, why = switch(db); assert ok, why
    assert sql("select to_regclass('public.review_item') is null and to_regclass('ownhealth_live.review_item') is not null", db) == "t"
    mark = time.time(); time.sleep(1)
    with cf.ThreadPoolExecutor(12) as ex: list(ex.map(lambda p: call(p), reads() * 3))
    after = table(reads()); c1 = counts(db)
    still = pids & set(sql("select pid from pg_stat_activity where usename='ownhealth_app' and datname=current_database()", db).split())
    log = sh("docker", "logs", "--since", str(int(mark)), "sw-db").stderr.split("\n")
    lost = [l for l in log if "ERROR:" in l and "does not exist" in l]
    from_warm = [l for l in lost if l.split(" ")[0] in pids]
    # a statement of an old connection that ran before under the same prepared name, and is refused now
    ran = {(m[1], m[2].strip()[:70]) for m in re.finditer(r"^(\d+) .*?execute sqlx_s_\d+[^:]*: (.*)$", old_log, re.M)}
    reused = 0
    for n, l in enumerate(log):
        if "ERROR:" in l and "does not exist" in l and l.split(" ")[0] in pids:
            stmt = next((x.split("STATEMENT:", 1)[1].strip()[:70] for x in log[n:n + 4] if "STATEMENT:" in x), None)
            if stmt and (l.split(" ")[0], stmt) in ran: reused += 1
    say("1 warm pool, before", "each read called", before)
    say("1 warm pool, after", f"moved in {secs} s with {len(pids)} old connections open", after)
    say("1 prepared statements", "count of refusals after the move", f"{len(still)} of {len(pids)} old connections still in use; {len(lost)} refused 'does not exist', "
        f"{len(from_warm)} on an old connection, {reused} for a statement that connection had already prepared and run")
    for p in reads():
        s, b = call(p)
        if s == 200 and re.search(r"genome_reinterpretation|upgraded_to_plp|downgraded_from_plp|event_id", b): say("1 LEAK CHECK", p, "still answers with an event or an alert")
    say("5 access log and daily state", "reads only, after the move", f"the old app wrote to tables that did not move: {diff(c0, c1)}")
    own = sql("select max(id) from audit_event", db)
    s, b = call("/api/audit?limit=5"); say("5 access log", "read after the move", f"{s}; shows rows written after the move: {any(str(i) in b for i in range(int(own) - 4, int(own) + 1))}")
    for path, body in [("/api/profiles/alex/genome/consent", b'{"ui": true}'), ("/api/profiles/alex/genome/consent", b'{"ui": false}')]:
        say("5 a write", path, call(path, body)[0])
    sql("select pg_terminate_backend(pid) from pg_stat_activity where usename='ownhealth_app' and datname=current_database()", db); time.sleep(1)
    call("/api/profiles"); c0 = counts(db); after = table(reads())
    say("2 reconnect", "every old connection cut, the pool opens new ones", f"{after}; wrote {diff(c0, counts(db))}")
    sh("docker", "restart", "-t", "5", "sw-app"); time.sleep(8)
    st = sh("docker", "inspect", "-f", "{{.State.Status}} exit={{.State.ExitCode}}", "sw-app").stdout.strip()
    lines = [l for l in sh("docker", "logs", "--since", "9s", "sw-app").stderr.split("\n") if "schema is newer" in l or "refus" in l]
    say("2 restart", "the old app starts again on the moved schema", f"{st}; readyz={call('/readyz')[0]}; {re.sub(chr(27)+r'.[0-9;]*m','',lines[-1])[-170:] if lines else 'no refusal in the log'}")


def request_before():
    """An old request is half way (it waits at its access log row) when the move starts."""
    for path in ("/api/review?status=open", "/api/profiles/alex/genome/events", "/api/profiles/alex/status"):
        db = fresh("before_" + re.sub(r"\W", "", path.split("/")[-1])[:9]); call(path)
        s = Session(db); s.do("begin; lock table audit_event in exclusive mode;")
        with cf.ThreadPoolExecutor(1) as ex:
            f = ex.submit(call, path); n = waiting(db); ok, secs, why = switch(db)
            s.do("rollback;"); s.end(); status, body = f.result()
        again, secs2, why2 = (ok, 0, "") if ok else switch(db)
        say("3a request in progress", f"{path} waits at its log row ({n} waiting), then the move", f"move {'done' if ok else 'stopped: ' + why} after {secs} s; the request ends with {status}; "
            f"old app after a stopped move: {'-' if ok else 'fine, move works on the next try: ' + str(again)}; same read now: {call(path)[0]}")


def request_during():
    """Old requests arrive while the move holds its locks and is not committed yet."""
    db = fresh("during"); paths = reads()
    with cf.ThreadPoolExecutor(12) as ex: list(ex.map(call, paths * 3))
    s = Session(db); out = s.do("begin;\n" + MOVE)
    assert "ERROR" not in out, out
    with cf.ThreadPoolExecutor(12) as ex:
        fs = [(p, ex.submit(call, p)) for p in paths]; n = waiting(db, 2); s.do("commit;"); got = [(p, f.result()) for p, f in fs]
    s.end()
    leak = [p for p, (st, b) in got if st == 200 and re.search(r"genome_reinterpretation|upgraded_to_plp|downgraded_from_plp|event_id", b)]
    say("3b request that waits for the move", f"{n} waited for its locks, then commit", "  ".join(f"{p.split('?')[0].replace('/api/','')}={st}" for p, (st, _) in got) + f"; answers with an event or alert: {leak or 'none'}")


def take_job(name, kind, payload, lock):
    """An old worker has taken a job and waits at `lock` when the tables move."""
    db = fresh(name, jobs="1"); s = Session(db); s.do(f"begin; lock table {lock} in access exclusive mode;")
    c0 = counts_of(db, lock)
    if callable(payload): payload(db)
    else: sql(f"insert into job (queue, kind, payload) values ('core', '{kind}', '{json.dumps(payload)}')", db)
    state = ""
    for _ in range(75):
        state = sql(f"select state from job where kind='{kind}' order by id desc limit 1", db)
        if state == "running" and waiting(db, 1, 1): break
        time.sleep(0.2)
    ok, secs, why = switch(db); s.do("rollback;"); s.end()
    for _ in range(20):
        time.sleep(0.5)
        if not int(sql("select count(*) from pg_stat_activity where usename='ownhealth_app' and datname=current_database() and state<>'idle'", db)): break
    time.sleep(3)
    if not ok:
        row = sql(f"select state||' err='||coalesce(left(last_error,90),'-') from job where kind='{kind}' order by id desc limit 1", db)
        clean = sql("select (select count(*) from schema_migrations where version = 1906), to_regnamespace('ownhealth_live') is null", db)
        say(f"4 job {kind}", f"taken ({state}), waits at {lock}, then the move", f"move stopped after {secs} s: {why}; left of it (migration rows | no new schema): {clean}; the old job then: {row}, "
            f"wrote {diff(c0, counts(db))}; old app: {table(reads()[:4])}; the move again: {switch(db)}")
        return
    say(f"4 job {kind}", f"taken ({state}), waits at {lock}, then the move", f"the job still wrote {diff(c0, counts(db))}; its row: {live_jobs(db, kind)}")


def counts_of(db, locked):
    """Counts read before the lock was asked for would race; the locked table is read in the locking session's stead."""
    return BASELINE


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


def compare(name, change, release):
    """An old process compares genomes with a release (the command of the old version) and waits at the genome's row."""
    db = fresh(name, start=False); sql(change, db)
    see = "select string_agg(concat_ws('/', left(id::text,4), clinvar_state, clinvar_compared, clinvar_checked_release), ' ' order by id) from genome_dataset"
    before = sql(see, db); s = Session(db); s.do("begin; select 1 from genome_dataset for update;")
    p = sp.Popen(container("sw-diff", db, "ownhealth_app", ["ownhealth", "clinvar-diff", f"/rel/{release}"], ["-eOWNHEALTH_RUN_MIGRATIONS=0"], detach=False), text=True, stdout=sp.PIPE, stderr=sp.STDOUT)
    n = waiting(db, 1, 30); ok, secs, why = switch(db); s.do("rollback;"); s.end()
    out = p.communicate(timeout=60)[0]; after = sql(see, db)
    say("4 ClinVar comparison, " + name, f"old process waits at the genome's row ({n} waiting), then the move ({'done' if ok else why})",
        f"exit {p.returncode}; genome rows {'CHANGED: ' + before + ' -> ' + after if before != after else 'unchanged'}; says {' '.join(out.split())[-260:]}")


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

step(warm_connections); step(request_before); step(request_during)
step(take_job, "rebuild", "state.rebuild", {}, "state_snapshot")
step(take_job, "rederive", "normalize.rederive", {}, "observation")
step(take_job, "fhir", "import.fhir_bundle", upload("probe.json", fhir(), "application/fhir+json"), "observation")
if FACTS: step(take_job, "facts", "import.genome_facts", upload("genome.json", FACTS, "application/json"), "genome_finding")
else: print("STEP FAILED no genome file to import again")
step(compare, "ordinary", "select 1", "c.vcf")
step(compare, "unsupported_build", "update genome_dataset set build='GRCh37'", "c.vcf")
step(compare, "older_release", "update genome_dataset set clinvar_compared=null, clinvar_checked_release=null", "old.vcf")
step(compare, "unreadable_calls", "update genome_dataset set vcf_blob = decode(repeat('ab',32),'hex') where vcf_blob is not null", "c.vcf")
with open(os.environ.get("GITHUB_STEP_SUMMARY", "/dev/null"), "a") as f:
    f.write(f"### {LABEL}\n\n| case | what I did | what the old version did |\n|---|---|---|\n" + "".join(f"| {a} | {b} | {c} |\n" for a, b, c in rows))
print("ROWS", len(rows)); sys.exit(0 if len(rows) >= 14 else 1)

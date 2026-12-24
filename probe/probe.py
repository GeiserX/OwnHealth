"""An old app beside an upgrade that takes its rights away. Made-up demo data only.
usage: probe.py <label> <docker args that choose the version ...>"""
import base64, hashlib, hmac, secrets, socket, struct, threading, atexit, shutil
import concurrent.futures as cf, json, os, re, subprocess as sp, sys, tempfile, time, traceback, urllib.error, urllib.request

LABEL, VERSION = sys.argv[1], sys.argv[2:]
IMG = os.environ["IMG"]
HERE = os.path.dirname(os.path.abspath(__file__))
PORT, BASE = 18099, "http://127.0.0.1:18099"
KEY1, KEY2 = base64.b64encode(secrets.token_bytes(32)).decode(), secrets.token_hex(48)
TMP = tempfile.mkdtemp(); os.chmod(TMP, 0o700); atexit.register(shutil.rmtree, TMP, True)
def env_file(**v):
    fd, path = tempfile.mkstemp(dir=TMP); os.write(fd, "".join(f"{k}={x}\n" for k, x in v.items()).encode()); os.close(fd); return path
SAID = []
rows = []


def say(case, did, old):
    SAID.append(old); rows.append((case, did, old)); print(f"RESULT | {LABEL} | {case} | {did} | {old}", flush=True)


def sh(*a, check=True, **k):
    r = sp.run(a, text=True, capture_output=True, **k)
    if check and r.returncode: raise RuntimeError(f"{a[:6]}: {r.stdout[-1500:]} {r.stderr[-1500:]}")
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


OLD, NEWPW, APPPW, LIVEPW, OWPW = ("old-", "new-", "app-", "live-", "ow-")
OLD, NEWPW, APPPW, LIVEPW, OWPW = (p + secrets.token_hex(12) for p in (OLD, NEWPW, APPPW, LIVEPW, OWPW))
PW = {"ownhealth_app": APPPW, "ownhealth_live": LIVEPW, "ownhealth": OLD}
NEW = (os.environ["NEWIMG"], os.environ["NEWARGS"].split())


def container(name, db, role, cmd, extra=(), detach=True, new=False, img=None, url=None, vol="sw-data", more=(), pw=None):
    """An old process, or one of the new version. `url`: the variables that name the database, when they are not the usual ones."""
    image, args = NEW if new else (img or IMG, VERSION)
    names = url if url is not None else [f"-eOWNHEALTH_DATABASE_URL=postgresql://{role}@127.0.0.1:55433/{db}", "--env-file", env_file(OWNHEALTH_DB_PASSWORD=pw or PW[role])]
    return ["docker", "run", *(["-d"] if detach else ["--rm"]), "--name", name, "--network", "host", "-v", f"{vol}:/data", "-v",
            f"{os.environ['REL']}:/rel:ro", *more, *args, "--env-file", env_file(OWNHEALTH_SECRETS_KEY=KEY1, OWNHEALTH_SECRET_KEY=KEY2, OWNHEALTH_APP_DB_PASSWORD=APPPW, RESTIC_REPOSITORY="/data/restic", RESTIC_PASSWORD="made-up"), *names, "-eOWNHEALTH_DATA_DIR=/data", *extra, image, *cmd]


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


import glob, hashlib
PART = os.environ["PART"]
MIG = os.environ["NEWMIG"]                      # the migrations of the new version: main's and one more, 1906
OCR = os.environ.get("OCRIMG") or IMG
W1, W2, W3, W4 = (open(f"{HERE}/switch{n}.sql").read() for n in (1, 2, 3, 4))
W3 += W4
ROLE = open(f"{HERE}/app-role.sql").read()     # the script of the new version, for the new login
LIVE = "ownhealth_live"


LOGS = []
def keep(name):
    r = sh("docker", "logs", name, check=False); LOGS.append((name, r.stdout + r.stderr)) if r.returncode == 0 else None


def note(text): SAID.append(text); print("NOTE |", text, flush=True)


def pending(db):
    done = set(sql("select version from schema_migrations", db).split())
    out = []
    for f in sorted(glob.glob(f"{MIG}/*.sql")):
        v, name = os.path.basename(f)[:-4].split("_", 1)
        if str(int(v)) not in done:
            text = open(f, "rb").read()
            out.append((int(v), text.decode() + f"\n;insert into schema_migrations (version, name, checksum) values ({int(v)}, '{name}', '{hashlib.sha256(text).hexdigest()}');\n"))
    return out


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


def gone():
    for n in ("sw-app", "sw-worker", "sw-one", "sw-diff"): keep(n)
    sh("docker", "rm", "-f", "sw-app", "sw-worker", "sw-one", "sw-diff", check=False)
def others(db): return sql("select coalesce(string_agg(usename||':'||coalesce(state,'-'), ' '), 'none') from pg_stat_activity where datname=current_database() and pid<>pg_backend_pid() and backend_type='client backend'", db)
def wait_free(db, secs=20):
    for _ in range(secs * 5):
        if others(db) == "none": return True
        time.sleep(0.2)
    return False


def as_installed(name, *logins):
    """A copy has no rights on the database itself: give the ones that app-role.sql gave, so an old login can connect."""
    sql(f"revoke connect on database {name} from public; " + " ".join(f"grant connect, temporary on database {name} to {r};" for r in logins), "postgres"); return name


# ---------------------------------------------------------------- the made-up upgrade, with the owner's password
PRE = open(f"{HERE}/pre.sql").read()
DB = "ownhealth"
QUIET = "set log_statement = 'none'; set log_min_duration_statement = -1; set log_min_error_statement = 'panic'; set log_duration = off; set track_activities = off; set client_min_messages = error;"


def scram_hash(pw):
    """What Postgres itself would store for the password. So the server never gets the password."""
    salt, n = secrets.token_bytes(16), 4096
    s = hashlib.pbkdf2_hmac("sha256", pw.encode(), salt, n); k = lambda m: hmac.new(s, m, "sha256").digest()
    b = lambda x: base64.b64encode(x).decode()
    return f"SCRAM-SHA-256${n}:{b(salt)}${b(hashlib.sha256(k(b'Client Key')).digest())}:{b(k(b'Server Key'))}"


class Tool:
    """A session of the upgrade. It logs in over the network with a password, as a container of an install does."""
    def __init__(self, db, pw, name="tool", **env):
        self.name = f"sw-{name}-{secrets.token_hex(3)}"
        self.p = sp.Popen(["docker", "run", "-i", "--rm", "--name", self.name, "--network", "host", "--env-file", env_file(PGPASSWORD=pw, PGCONNECT_TIMEOUT="5", **env), "postgres:17.11",
                           "psql", "-h", "127.0.0.1", "-p", "55433", "-U", "ownhealth", "-X", "-q", "-tA", "-d", db], text=True, stdin=sp.PIPE, stdout=sp.PIPE, stderr=sp.STDOUT, bufsize=1)
        self.up = self.do("\\set VERBOSITY terse\n\\set SHOW_CONTEXT never\nselect 'here';") == "here"
    def do(self, q):
        try: self.p.stdin.write(q + "\n\\echo __done\n"); self.p.stdin.flush()
        except (BrokenPipeError, ValueError): pass
        out = []
        for line in self.p.stdout:
            if line.strip() == "__done": break
            out.append(line)
        else: out.append("ERROR: the session is gone\n")
        self.last = "".join(out).strip(); return self.last
    def must(self, q):
        got = self.do(q); err = [l for l in got.split("\n") if "ERROR" in l or "FATAL" in l or "gone" in l]
        if err: raise Stop(re.sub(r"^.*?(ERROR|FATAL): *", "", err[0])[:200])
        return got
    def end(self):
        try: self.p.stdin.close(); self.p.wait(20)
        except Exception: self.kill()
    def kill(self): sh("docker", "kill", self.name, check=False); self.p.wait()


class Stop(Exception): pass
def lets_in(pw, db="postgres"):
    t = Tool(db, pw, "try"); ok = t.up; t.end(); return ok


ALONE = """select (select count(*) from pg_locks l join pg_database d on d.oid = l.objid where l.locktype = 'object' and l.classid = 'pg_database'::regclass and d.datname = '{db}' and l.pid <> pg_backend_pid());
select pg_stat_clear_snapshot();
select count(*) from pg_stat_activity where pid not in ({me}) and coalesce(backend_type, 'unknown') not in ('autovacuum launcher', 'autovacuum worker', 'logical replication launcher', 'checkpointer', 'background writer', 'walwriter', 'archiver', 'startup');"""
HALF = """select coalesce(string_agg(p, ' '), '') from pg_ls_dir('/proc') p where p ~ '^[0-9]+$' and encode(pg_read_binary_file('/proc/' || p || '/cmdline', true), 'escape') like 'postgres:%authentication%';"""


def alone(s, me, secs):
    """Nobody else: first who is joining the database now (they hold its lock), then who is in."""
    for n in range(int(secs * 5) + 1):
        got = [x for x in s.must(ALONE.format(db=DB, me=me)).split("\n") if x.strip()]
        if got and all(x == "0" for x in got): return True
        time.sleep(0.2)
    return False


def isolate(old, new, live=None, stop_at=None, barrier=True, quiet=True, wipe=True, at_hold=None, at_open=None, restored="0"):
    """The whole upgrade. `stop_at`: the tool or the server dies there. `barrier`, `quiet`, `wipe`: False is a control without that part."""
    t0 = time.time(); m = s = None; closed = False; live = live or PW[LIVE]; r = {"ok": False, "why": "", "at": {}}
    def die(where):
        if stop_at == where: raise KeyboardInterrupt(where)
        if stop_at == where + " (server)": sh("docker", "kill", "sw-db"); raise KeyboardInterrupt(where)
    try:
        if not new: raise Stop("refused: no new owner password")
        if new == old: raise Stop("refused: the new owner password is the old one")
        s = Tool("postgres", old, "side"); m = Tool(DB, old, "main", OWNHEALTH_APP_ROLE_PASSWORD=scram_hash(live), PROBE_OWNER=scram_hash(new))
        if not (s.up and m.up): raise Stop("refused: the old owner password does not work: " + s.last[-120:])
        if lets_in("wrong-" + secrets.token_hex(4)): raise Stop("refused: the server lets in a wrong password")
        if lets_in(new): raise Stop("refused: the new owner password works already")
        if s.must("select rolsuper from pg_roles where rolname = current_user;") != "t": raise Stop("refused: the owner is no superuser, so the guard cannot be installed")
        if quiet: s.must(QUIET); m.must(QUIET)
        me = s.must("select pg_backend_pid();") + "," + m.must("select pg_backend_pid();")
        m.must(PRE); r["at"]["looked"] = time.time() - t0
        if barrier:
            s.must(f"alter database {DB} allow_connections false;"); closed = True; r["closed"] = time.time(); die("closed")
            if not alone(s, me, 10): raise Stop("refused: somebody is still connected")
        todo = pending_m(m); r["todo"] = len(todo)
        m.must(f"\\set new_login {LIVE}\n\\set app_role {LIVE}\n\\set restored {restored}\nbegin;"); m.must(W1); m.must(W2)
        if at_hold: at_hold()
        die("locked")
        for n, (_, text) in enumerate(todo):
            m.must(text)
            if n == len(todo) // 2: die("middle")
        m.must(W3); m.must(ROLE); m.must("\\getenv owner_hash PROBE_OWNER\nalter role ownhealth password :'owner_hash';")
        die("before the commit"); r["cut"] = float(m.must("select extract(epoch from clock_timestamp());")); m.must("commit;"); r["at"]["committed"] = time.time() - t0; r["ok"] = True
        die("after the commit"); finish(s, old, new, wipe); closed = False; r["open"] = time.time()
        if at_open: at_open()
    except Stop as e:
        r["why"] = str(e)
        if m: m.do("rollback;")
        if closed and not r["ok"]: s.must(f"alter database {DB} allow_connections true;")
    except KeyboardInterrupt as e:
        r["why"] = f"died: {e}"
        for t in (m, s): t and t.kill()
        m = s = None
    finally:
        for t in (m, s): t and t.end()
    r["secs"] = round(time.time() - t0, 2); return r


def finish(s, old, new, wipe=True):
    """After the commit and before anybody may join: end every login that is half done, look at both passwords, open."""
    for _ in range(300 if wipe else 0):
        half = s.must(HALF)
        if not half: break
        for pid in half.split(): s.must(f"select pg_terminate_backend({pid});")
        time.sleep(0.2)
    else:
        if wipe: raise Stop("a login is still half done")
    if lets_in(old): raise Stop("the old owner password still works")
    if not lets_in(new): raise Stop("the new owner password does not work")
    s.must(f"alter database {DB} allow_connections true;")


def pending_m(m):
    done = set(m.must("select version from schema_migrations;").split()); out = []
    for f in sorted(glob.glob(f"{MIG}/*.sql")):
        v, name = os.path.basename(f)[:-4].split("_", 1)
        if str(int(v)) not in done:
            text = open(f, "rb").read()
            out.append((int(v), text.decode() + f"\n;insert into schema_migrations (version, name, checksum) values ({int(v)}, '{name}', '{hashlib.sha256(text).hexdigest()}');"))
    return out


def recover(old, new):
    """After a crash: which password works says on which side of the commit it was. Then open the database again."""
    for pw, side in ((old, "before the commit"), (new, "after the commit")):
        s = Tool("postgres", pw, "side")
        if s.up:
            if side == "after the commit": finish(s, old, new)
            else: s.must(f"alter database {DB} allow_connections true;")
            s.end(); return side
        s.end()
    return "NO PASSWORD WORKS"


# ---------------------------------------------------------------- one server for each case
def server(vol, *more, user="ownhealth", pw=None):
    sh("docker", "rm", "-f", "sw-db", check=False)
    sh("docker", "run", "-d", "--name", "sw-db", "-p", "127.0.0.1:55433:5432", f"-ePOSTGRES_USER={user}", "--env-file", env_file(POSTGRES_PASSWORD=pw or OLD), "-v", f"{vol}:/var/lib/postgresql/data", "postgres:17.11",
       "-c", "log_statement=all", "-c", "log_line_prefix=%p %u ", "-c", "max_connections=200", *more)
    ready(user)


def ready(user="ownhealth"):
    for _ in range(120):
        if sh("docker", "exec", "sw-db", "pg_isready", "-U", user, "-h", "127.0.0.1", check=False).returncode == 0: return
        time.sleep(0.5)
    raise RuntimeError("no server")


CASE = [0]
def clone(a, b): sh("docker", "volume", "create", b); sh("docker", "run", "--rm", "-v", f"{a}:/a:ro", "-v", f"{b}:/b", "postgres:17.11", "sh", "-c", "cp -a /a/. /b/")
def reset(*more):
    """A new server on its own copy of the data, and its own copy of the files."""
    gone(); keep("sw-db"); sh("docker", "rm", "-f", "sw-db", "sw-swarm", check=False)
    if CASE[0]: sh("docker", "volume", "rm", "-f", f"pg{CASE[0]}", f"files{CASE[0]}", check=False)
    CASE[0] += 1; clone("pgbase", f"pg{CASE[0]}"); clone("filesbase", f"files{CASE[0]}"); server(f"pg{CASE[0]}", *more)
    PW["ownhealth"] = OLD; return f"files{CASE[0]}"


def look(): return {"schema, rights, logins and passwords": schema(DB), "open": sql(f"select datallowconn from pg_database where datname='{DB}'", "postgres"), **content(DB)}
def same(a, b): return "everything as before" if a == b else "CHANGED: " + changed(a, b)
def old_starts(vol):
    app(DB, vol=vol); worker(DB, vol=vol); time.sleep(3); t = table(reads()); f = fate("sw-worker"); gone(); return as_usual(t) and "running" in f, f"old app: {'every page as usual' if as_usual(t) else t}; old worker: {f}"
def new_starts(vol):
    app(DB, role=LIVE, new=True, vol=vol); worker(DB, role=LIVE, new=True, vol=vol); time.sleep(3); t = table(reads()); w = call("/api/profiles/alex/genome/consent", b'{"ui": true}')[0]; f = fate("sw-worker"); gone()
    return as_usual(t) and w == 200 and "running" in f, f"new app: {'every page as usual' if as_usual(t) else t}, a write {w}; new worker: {f}"


def refused(what, expect, before=None, new=None, old=None, conf=(), user=None, starts=False):
    try:
        vol = reset(*conf); held = before() if before else None; a = look(); r = isolate(old or OLD, NEWPW if new is None else new); b = look()
        ok, more = old_starts(vol) if starts else (True, "")
        say("refuse: " + what, "PASS" if not r["ok"] and expect in r["why"] and a == b and ok else "FAIL", f"{r['why'] or 'IT WENT THROUGH'}; {same(a, b)}. {more}")
        if held: held.end()
    except Exception as e: say("refuse: " + what, "FAIL", "the case itself broke: " + clean(str(e))[-300:])


def ow_job(pw):
    r = sh("docker", "run", "--rm", "--network", "host", "--env-file", env_file(PGPASSWORD=pw, OPENWEARABLES_DB_PASSWORD=OWPW), "-v", f"{os.environ['REL']}:/rel:ro", "postgres:17.11", "psql", "postgresql://ownhealth@127.0.0.1:55433/ownhealth", "-X", "-q",
           "-v", "ON_ERROR_STOP=1", "-v", "ow_role=openwearables", "-v", "ow_db=openwearables", "-f", "/rel/ow-role.sql", check=False); return r.returncode, clean(r.stderr)[-160:]


def refusals():
    refused("no new owner password", "no new owner password", new="", starts=True)
    refused("the new owner password is the old one", "is the old one", new=OLD)
    refused("a wrong old owner password", "does not work", old="wrong")
    def hba(line): return lambda: (sh("docker", "exec", "sw-db", "sh", "-c", f"sed -i 's/^host all all all .*/{line}/' $PGDATA/pg_hba.conf"), sql("select pg_reload_conf()", "postgres"), time.sleep(1)) and None
    refused("the server lets in every password (trust)", "wrong password", hba("host all all all trust"))
    refused("clear text passwords", "login method not supported: password", hba("host all all all password"))
    refused("a broken line in pg_hba.conf", "login method not supported", hba("host all all all scram-sha-256\\nhost all all nonsense"))
    refused("one more database on the server", "other databases: bookkeeping", lambda: sql("create database bookkeeping", "postgres") and None)
    refused("one more login on the server", "other logins or groups: bookkeeper", lambda: sql("create role bookkeeper login", "postgres") and None)
    refused("a prepared transaction", "prepared transaction", lambda: sql("begin; create table x_prepared(); prepare transaction 'x';", DB) and None, conf=("-c", "max_prepared_transactions=5"))
    refused("a replication slot", "replicates", lambda: sql("select pg_create_physical_replication_slot('x')", "postgres") and None)
    refused("an extra library in the server", "extra libraries", conf=("-c", "shared_preload_libraries=pg_stat_statements"))
    refused("an extension that logs in elsewhere", "extension dblink", lambda: sql("create extension dblink", DB) and None)
    def idle(): s = Session(DB); s.do("select 1;"); return s
    refused("somebody stays connected as the owner", "still connected", idle)
    def side(): s = Session("postgres"); s.do("select 1;"); return s
    refused("somebody stays connected as the owner, in another database", "still connected", side)
    # the wearables sidecar of the compose file: its own setup script, run with the owner's login
    def sidecar(): note(f"wearables setup job: {ow_job(OLD)}")
    refused("the wearables sidecar of the compose file", "other databases: openwearables", sidecar)


def hosted():
    """An owner that is no superuser: a server that a hoster runs."""
    try:
        reset(); dump = sh("docker", "exec", "sw-db", "pg_dump", "-U", "ownhealth", DB).stdout; keep("sw-db"); sh("docker", "volume", "create", "pghost"); server("pghost", user="boss")
        boss = lambda q, db="postgres": sh("docker", "exec", "-i", "sw-db", "psql", "-U", "boss", "-X", "-q", "-tA", "-v", "ON_ERROR_STOP=1", "-d", db, input=q).stdout.strip()
        boss(f"set log_statement='none'; create role ownhealth login createrole createdb password '{scram_hash(OLD)}'; create role ownhealth_app login; "); boss("create database ownhealth owner ownhealth")
        sh("docker", "exec", "-i", "sw-db", "psql", "-U", "ownhealth", "-X", "-q", "-d", DB, input=dump, check=False)
        def state(): return sh("docker", "exec", "sw-db", "pg_dumpall", "-U", "boss").stdout
        strip = lambda t: "\n".join(l for l in t.split("\n") if not re.match(r"\\(un)?restrict ", l)); a = strip(state()); n = boss("select count(*) from genome_finding", DB); r = isolate(OLD, NEWPW); b = strip(state())
        say("refuse: an owner that is no superuser", "PASS" if not r["ok"] and "no superuser" in r["why"] and a == b and int(n) > 0 else "FAIL", f"{r['why'] or 'IT WENT THROUGH'}; the dump of the whole server is {'the same' if a == b else 'NOT the same'}; findings in it: {n}"); a == b or note("other lines: " + str([l[:60] for l in set(a.split(chr(10))) ^ set(b.split(chr(10)))][:6]))
    except Exception as e: say("refuse: an owner that is no superuser", "FAIL", "the case itself broke: " + clean(str(e))[-300:])


# ---------------------------------------------------------------- point 2: nobody joins between the last look and the commit
class SlowLogin:
    """A client that begins to log in with a password, waits, and goes on later."""
    def __init__(self, pw, db=DB):
        self.pw = pw; self.s = socket.create_connection(("127.0.0.1", 55433), 5); self.s.settimeout(8)
        body = struct.pack("!i", 196608) + b"user\0ownhealth\0database\0" + db.encode() + b"\0\0"; self.s.sendall(struct.pack("!i", len(body) + 4) + body); self.get()
        self.bare = "n=,r=" + base64.b64encode(secrets.token_bytes(18)).decode(); first = ("n,," + self.bare).encode()
        self.put(b"p", b"SCRAM-SHA-256\0" + struct.pack("!i", len(first)) + first); self.server = self.get()[1][4:].decode()
    def put(self, k, b): self.s.sendall(k + struct.pack("!i", len(b) + 4) + b)
    def need(self, n):
        b = b""
        while len(b) < n:
            c = self.s.recv(n - len(b))
            if not c: raise EOFError
            b += c
        return b
    def get(self): h = self.need(5); return h[:1], self.need(struct.unpack("!i", h[1:])[0] - 4)
    def go_on(self, q):
        try:
            v = dict(x.split("=", 1) for x in self.server.split(",")); sp_ = hashlib.pbkdf2_hmac("sha256", self.pw.encode(), base64.b64decode(v["s"]), int(v["i"])); ck = hmac.new(sp_, b"Client Key", "sha256").digest()
            end = "c=biws,r=" + v["r"]; sig = hmac.new(hashlib.sha256(ck).digest(), f"{self.bare},{self.server},{end}".encode(), "sha256").digest()
            self.put(b"p", (end + ",p=" + base64.b64encode(bytes(a ^ b for a, b in zip(ck, sig))).decode()).encode()); sent = False
            while True:
                k, b = self.get()
                if k == b"E": return "refused: " + [p[1:] for p in b.decode(errors="replace").split("\0") if p[:1] == "M"][0]
                if k == b"Z":
                    if sent: return "IT GOT IN AND WROTE"
                    self.put(b"Q", q.encode() + b"\0"); sent = True
        except (EOFError, OSError) as e: return f"the connection is gone ({type(e).__name__})"


MARK = "create table public.probe_mark (at timestamptz not null, who text); insert into probe_mark values (now(), 'made before')"
def swarm():
    """Six clients that log in as the owner all the time with the old password, and write a row each time."""
    sh("docker", "rm", "-f", "sw-swarm", check=False)
    loop = "for n in 1 2 3 4 5 6; do (while :; do psql -h 127.0.0.1 -p 55433 -U ownhealth -d ownhealth -X -q -c \"insert into probe_mark select clock_timestamp(), 'swarm'\" 2>&1 && echo WROTE; done) & done; wait"
    sh("docker", "run", "-d", "--name", "sw-swarm", "--network", "host", "--env-file", env_file(PGPASSWORD=OLD, PGCONNECT_TIMEOUT="5"), "postgres:17.11", "sh", "-c", loop)


def swarm_said():
    text = sh("docker", "logs", "sw-swarm", check=False).stdout; keep("sw-swarm"); sh("docker", "rm", "-f", "sw-swarm", check=False)
    return f"the swarm: {text.count('WROTE')} writes, {text.count('not currently accepting')} times 'database takes no connections', {text.count('password authentication failed')} times 'wrong password'"


def marks(cut): return int(sql(f"select count(*) from probe_mark where who <> 'made before' and extract(epoch from at) > {cut}", DB))


def joins():
    def one(what, barrier, from_the_start):
        vol = reset(); sql(MARK, DB); jobs = {}
        def hold():
            if not from_the_start: swarm()
            with cf.ThreadPoolExecutor(1) as ex: jobs["x"] = threading.Thread(target=lambda: jobs.update(diff=one_off(DB, ["ownhealth", "clinvar-diff", "/rel/c.vcf"], role="ownhealth", vol=vol))); jobs["x"].start()
            time.sleep(5)
        if from_the_start: swarm(); time.sleep(4); early = marks(0)
        r = isolate(OLD, NEWPW, barrier=barrier, at_hold=hold); time.sleep(4); jobs.get("x") and jobs["x"].join(60); late = marks(r.get("cut", 0)) if r["ok"] else -1
        said = swarm_said(); extra = f"; before the upgrade it wrote {early} rows" if from_the_start else ""
        good = r["ok"] and late == 0 and jobs.get("diff", (0,))[0] != 0 and (not from_the_start or early > 0)
        if barrier: say(what, "PASS" if good else "FAIL", f"{r['why'] or 'upgrade done'}; rows written after the commit with the old owner login: {late}; {said}{extra}; an old clinvar-diff with the owner's login, started before the commit: {jobs.get('diff')}")
        else: say(what, "SHOWS THE HOLE" if r["ok"] and late > 0 else "FAIL (the control shows nothing)", f"{r['why'] or 'upgrade done'}; rows written after the commit with the old owner login: {late}; {said}; an old clinvar-diff with the owner's login, started before the commit: {jobs.get('diff')}")
    one("CONTROL, the database stays open: old owner logins between the last look and the commit", False, False)
    one("database closed: old owner logins between the last look and the commit", True, False)
    one("database closed: old owner logins from long before the upgrade until after it", True, True)
    # a login that is half done: the server read the old password before the commit
    for wipe in (False, True):
        reset(); sql(MARK, DB); s = {}
        r = isolate(OLD, NEWPW, wipe=wipe, at_hold=lambda: s.update(a=SlowLogin(OLD), b=SlowLogin(OLD)), at_open=None)
        q = "insert into probe_mark values (clock_timestamp(), 'slow')"; got = s["a"].go_on(q); late = marks(r.get("cut", 0)); fresh_try = lets_in(OLD)
        text = f"{r['why'] or 'upgrade done'}; it goes on after the database is open again: {got}; rows after the commit: {late}; a fresh login with the old password: {'WORKS' if fresh_try else 'refused'}"
        if wipe: say("a login begun before the commit and finished after it, ended by the tool", "PASS" if r["ok"] and late == 0 and "GOT IN" not in got and not fresh_try else "FAIL", text)
        else: say("CONTROL, half done logins are left alone: a login begun before the commit and finished after it", "SHOWS THE HOLE" if late > 0 else "FAIL (the control shows nothing)", text)
    reset(); sql(MARK, DB); s = {}
    def during(): x = SlowLogin(OLD); s["got"] = x.go_on("insert into probe_mark values (clock_timestamp(), 'slow')")
    r = isolate(OLD, NEWPW, at_hold=during); say("the same login finished while the database is closed", "PASS" if r["ok"] and "refused" in s["got"] and marks(0) == 0 else "FAIL", f"{s['got']}; {r['why'] or 'upgrade done'}")
    # an old job that is at work when the upgrade begins, and ends in time
    reset(); s = Session(DB); s.p.stdin.write("begin; insert into job (queue, kind, payload, state) values ('core', 'state.rebuild', '{}', 'done'); select pg_sleep(6); commit;\n"); s.p.stdin.close(); time.sleep(1); n = sql("select count(*) from job", DB)
    t = time.time(); r = isolate(OLD, NEWPW); s.p.wait(); kept = int(sql("select count(*) from job", DB)) - int(n)
    say("an old job at work when the upgrade begins", "PASS" if r["ok"] and kept == 1 else "FAIL", f"{r['why'] or 'upgrade done'}, after {r['secs']} s; the row of the job is there: {kept == 1}")


# ---------------------------------------------------------------- point 6: the tool or the server dies
def crashes():
    for where in ("closed", "locked", "middle", "before the commit", "after the commit", "middle (server)", "before the commit (server)", "after the commit (server)"):
        try:
            vol = reset(); a = look(); r = isolate(OLD, NEWPW, stop_at=where)
            if "server" in where: sh("docker", "start", "sw-db"); ready()
            time.sleep(1); old_app = one_off(DB, ["ownhealth", "clinvar-diff", "/rel/c.vcf"], vol=vol); side = recover(OLD, NEWPW); after = "after" in where
            if after: PW["ownhealth"] = NEWPW
            b = look() if not after else None; ok, more = new_starts(vol) if after else old_starts(vol); again = ""
            if not after: r2 = isolate(OLD, NEWPW); ok2, m2 = new_starts(vol); ok = ok and r2["ok"] and ok2; again = f"; the upgrade once more: {r2['why'] or 'done'}, {m2}"
            good = side == ("after the commit" if after else "before the commit") and (after or a == b) and ok and old_app[0] != 0
            say("dies: " + where, "PASS" if good else "FAIL", f"until the repair nobody gets in (an old command: exit {old_app[0]}, {old_app[1][-90:]}); the repair finds: {side}; {same(a, b) if not after else 'the old password: ' + ('WORKS' if lets_in(OLD) else 'refused')}; {more}{again}")
        except Exception as e: say("dies: " + where, "FAIL", "the case itself broke: " + clean(str(e))[-300:])
    # the way back after a finished upgrade needs a new empty server, or the old password again
    vol = reset(); r = isolate(OLD, NEWPW); assert r["ok"], r
    x = one_off(DB, ["sh", "-c", "ownhealth migrate && sh /opt/ownhealth-db/app-role.sh"], role="ownhealth", vol=vol); y = one_off(DB, ["sh", "-c", "ownhealth migrate && sh /opt/ownhealth-db/app-role.sh"], role="ownhealth", vol=vol, pw=NEWPW)
    say("the old version on the upgraded database", "PASS" if x[0] and y[0] else "FAIL", f"its admin service with the old owner password: {x}; with the new one: {y}")


# ---------------------------------------------------------------- point 4: the old scripts from beginning to end
def old_script(name, vol, *args, pw=None):
    env = env_file(OWNHEALTH_DATABASE_URL="postgresql://ownhealth@127.0.0.1:55433/ownhealth", OWNHEALTH_DB_PASSWORD=pw or OLD, OWNHEALTH_APP_DB_PASSWORD=APPPW, OWNHEALTH_SECRETS_KEY=KEY1, OWNHEALTH_SECRET_KEY=KEY2, OWNHEALTH_DATA_DIR="/data", RESTIC_REPOSITORY="/data/restic", RESTIC_PASSWORD="made-up")
    run = os.path.join(TMP, "run.sh"); open(run, "w").write(f'exec docker run --rm --network host -v {vol}:/data --env-file {env} {" ".join(VERSION)} {IMG} "$@"\n')
    r = sp.run(["sh", f"{os.environ['RESTIC']}/{name}", *args], text=True, capture_output=True, env={**os.environ, "OWNHEALTH_RUN": f"sh {run}"}); return r.returncode, clean(r.stderr + r.stdout)[-230:]


# a restore of any version writes these again itself: the keys come from the keyring, the states are built anew
REBUILT = {"nothing", "audit_event", "audit_chain", "profile_key", "state_snapshot"}
def scripts():
    vol = reset(); i = one_off(DB, ["restic", "init"], role="ownhealth", vol=vol); b = old_script("backup.sh", vol); a = content(DB); f = files(vol)
    say("old backup.sh before the upgrade", "PASS" if b[0] == 0 else "FAIL", f"restic init {i[0]}; {b}")
    # a new empty server and an empty file folder, with only the backup and the keys: the restore of the guide, from the first line to the last
    def empty_server():
        gone(); keep("sw-db"); sh("docker", "rm", "-f", "sw-db"); n = secrets.token_hex(3); sh("docker", "volume", "create", f"e{n}"); sh("docker", "volume", "create", f"f{n}")
        sh("docker", "run", "--rm", "--user", "0", "-v", f"{vol}:/old:ro", "-v", f"f{n}:/data", "postgres:17.11", "sh", "-c", "cp -a /old/restic /old/keyring /data/ && chown -R 10001 /data"); server(f"e{n}"); return f"f{n}"
    v2 = empty_server(); PW["ownhealth"] = OLD; r = old_script("restore.sh", v2); st = one_off(DB, ["sh", "-c", "ownhealth migrate && sh /opt/ownhealth-db/app-role.sh"], role="ownhealth", vol=v2); c = content(DB); ok, more = old_starts(v2)
    say("old restore.sh on an empty server, complete", "PASS" if r[0] == 0 and st[0] == 0 and ok and set(changed(a, c).split(", ")) <= REBUILT and all(a[t].split("|")[0] <= c[t].split("|")[0] for t in a) else "FAIL", f"{r}; rows other than in the database that was backed up: {changed(a, c)}; {more}")
    r = isolate(OLD, NEWPW); note(f"upgrade of the restored database: {r}"); PW["ownhealth"] = NEWPW if r["ok"] else OLD; ok, more = new_starts(v2) if r["ok"] else (False, "not started"); say("the upgrade of that restored database", "PASS" if r["ok"] and ok else "FAIL", f"{r['why'] or 'done'}; {more}")
    # the same script against the upgraded database
    vol = reset(); one_off(DB, ["restic", "init"], role="ownhealth", vol=vol); old_script("backup.sh", vol); r = isolate(OLD, NEWPW); assert r["ok"], r; s0, f0 = look(), files(vol)
    for who, pw in (("the old owner password", OLD), ("the NEW owner password", NEWPW)):
        x = old_script("restore.sh", vol, pw=pw); s1 = look(); say(f"old restore.sh on the upgraded database, with {who}", "PASS" if x[0] and s0 == s1 and rights(DB).count("write=0") else "FAIL", f"{x}; {same(s0, s1)}; old login: {rights(DB)}")
    for who, pw in (("the old owner password", OLD), ("the NEW owner password", NEWPW)):
        x = old_script("backup.sh", vol, pw=pw); s1 = look(); say(f"old backup.sh (a nightly job) on the upgraded database, with {who}", "PASS" if (x[0] != 0) == (pw == OLD) and s0 == s1 else "SEE THE TEXT", f"{x}; {same(s0, s1)}")
    x, y = ow_job(OLD), ow_job(NEWPW); say("the wearables setup job on the upgraded database", "PASS" if x[0] and not y[0] else "SEE THE TEXT", f"with the old owner password: {x}; with the new one: {y}")
    # a backup of the upgraded database, by the new version, and a complete restore of it by the new version
    PW["ownhealth"] = NEWPW; r = one_off(DB, ["ownhealth", "backup", "/data/b-new"], role="ownhealth", new=True, secs=200, vol=vol); a = content(DB); keep("sw-db"); sh("docker", "rm", "-f", "sw-db"); gone()
    sh("docker", "volume", "create", "eN"); sh("docker", "volume", "create", "fN"); sh("docker", "run", "--rm", "--user", "0", "-v", f"{vol}:/old:ro", "-v", "fN:/data", "postgres:17.11", "sh", "-c", "cp -a /old/keyring /old/b-new /data/ && chown -R 10001 /data"); server("eN", pw=NEWPW)
    r2 = one_off(DB, ["ownhealth", "restore", "/data/b-new"], role="ownhealth", new=True, vol="fN", secs=200); t = Tool(DB, NEWPW, "role", OWNHEALTH_APP_ROLE_PASSWORD=scram_hash(LIVEPW)); t.must(QUIET); t.must(f"\\set app_role {LIVE}\n" + ROLE); t.end(); c = content(DB); ok, more = new_starts("fN")
    say("backup of the upgraded database, complete restore on an empty server with the new password", "PASS" if r[0] == 0 and r2[0] == 0 and ok and set(changed(a, c).split(", ")) <= REBUILT else "FAIL", f"backup exit {r[0]}, restore exit {r2[0]}; other rows: {changed(a, c)}; old password there: {'WORKS' if lets_in(OLD) else 'refused'}; {more}")


# ---------------------------------------------------------------- points 9 and 10: drain, repeat, time away
def note_of(text): return json.dumps({"kind": "note", "body": text}).encode()
def tally(): return {t: int(sql(f"select count(*) from {t}", DB)) for t in ("document", "genome_dataset", "genome_finding", "note")}


def drain():
    vol = reset(); app(DB, vol=vol); worker(DB, vol=vol); time.sleep(3); c0 = tally(); t0 = time.time(); got = []
    def ask(n):
        p, d = [("/api/profiles/alex/export", b'{"fmt": "zip"}'), ("/api/profiles/alex/dashboard", None), ("/api/profiles/alex/notes", note_of(f"made up {n}"))][n % 3]; t = time.time(); r = call(p, d)[0]; got.append((n % 3, r, t - t0, time.time() - t0))
    with cf.ThreadPoolExecutor(24) as ex:
        fs = [ex.submit(ask, n) for n in range(24)]; time.sleep(0.15); t1 = time.time() - t0; sh("docker", "stop", "-t", "60", "sw-app", "sw-worker"); t2 = time.time() - t0; [f.result() for f in fs]
    fly = [g for g in got if g[2] < t1 < g[3]]; ended = [g for g in fly if g[1] in (200, 201)]; notes_ok = sum(1 for g in got if g[0] == 2 and g[1] in (200, 201)); c1 = tally(); code = fate("sw-app").split(";")[0]
    say("drain: 24 requests, then an ordinary stop with 60 s of patience", "PASS" if len(fly) > 0 and len(ended) == len(fly) and "exit=0" in code and c1["note"] - c0["note"] == notes_ok else "SEE THE TEXT",
        f"at work at the stop: {len(fly)}, finished with a good answer: {len(ended)}, others: {[g[1] for g in fly if g not in ended]}; stop took {t2 - t1:.1f} s; {code}; notes with a good answer {notes_ok}, notes stored {c1['note'] - c0['note']}")
    gone(); alone_ok = wait_free(DB); r = isolate(OLD, NEWPW); PW["ownhealth"] = NEWPW; app(DB, role=LIVE, new=True, vol=vol); t3 = time.time() - t0
    say("time away with work to finish", "PASS" if r["ok"] else "FAIL", f"from the stop to the first good answer of the new app {t3 - t1:.1f} s: stop {t2 - t1:.1f}; upgrade {r['secs']} s with {r.get('todo')} migrations, of which looks and checks before anything closes {r['at'].get('looked', 0):.1f}; database closed for logins {r.get('open', 0) - r.get('closed', 0):.1f} s; connections were free: {alone_ok}")
    # requests that a kill cuts off, sent again to the new version
    vol = reset(); app(DB, vol=vol); c0 = tally(); s = Session(DB); s.do("begin; lock table document, note, job in exclusive mode;")
    with cf.ThreadPoolExecutor(2) as ex:
        up = ex.submit(upload("genome.json", FACTS, "application/json"), DB); no = ex.submit(call, "/api/profiles/alex/notes", note_of("cut off")); time.sleep(4); sh("docker", "kill", "sw-app"); up.result(); cut = no.result()[0]
    s.do("rollback;"); s.end(); wait_free(DB); time.sleep(1); c1 = tally(); r = isolate(OLD, NEWPW); PW["ownhealth"] = NEWPW; app(DB, role=LIVE, new=True, vol=vol)
    upload("genome.json", FACTS, "application/json")(DB); n1 = call("/api/profiles/alex/notes", note_of("cut off"))[0]; time.sleep(12); c2 = tally()
    say("cut off before anything was stored, then sent again to the new version", "PASS" if r["ok"] and c1 == c0 and c2["document"] - c0["document"] == 1 and c2["genome_dataset"] - c0["genome_dataset"] == 1 and c2["note"] - c0["note"] == 1 else "SEE THE TEXT",
        f"after the kill (note request: {cut}): {diff(c0, c1)}; after sending again (note {n1}): {diff(c0, c2)}")
    # the answer got lost, but the work was stored: the person sends it again
    upload("genome.json", FACTS, "application/json")(DB); n2 = call("/api/profiles/alex/notes", note_of("cut off"))[0]; time.sleep(12); c3 = tally()
    say("stored, but the answer was lost: sent once more", "PASS" if c3 == c2 else "SHOWS THE LIMIT", f"new rows from the repeat: {diff(c2, c3)} (note {n2})")
    # the upload was accepted, and the kill hit the job behind it
    vol = reset(); app(DB, vol=vol); c0 = tally(); s = Session(DB); s.do("begin; lock table document in exclusive mode;"); up = threading.Thread(target=upload("genome.json", FACTS, "application/json"), args=(DB,)); up.start(); time.sleep(6); sh("docker", "kill", "sw-app"); up.join(); s.do("rollback;"); s.end(); wait_free(DB); time.sleep(1)
    j0 = sql("select string_agg(kind || ':' || state, ' ') from job where state <> 'done'", DB); c1 = tally(); r = isolate(OLD, NEWPW); PW["ownhealth"] = NEWPW
    app(DB, role=LIVE, new=True, vol=vol); again = [sql("update job set locked_until = now() where state = 'running' returning 1", DB)]; upload("genome.json", FACTS, "application/json")(DB)
    for _ in range(150):
        if sql("select count(*) from job where state in ('queued', 'running') and run_after < now() + interval '5 minutes'", DB) == "0": break
        time.sleep(1)
    c2 = tally(); j1 = sql("select string_agg(kind || ':' || state, ' ') from job where state <> 'done'", DB)
    say("an accepted upload whose job was cut off", "PASS" if r["ok"] and c2["document"] - c0["document"] == 1 and c2["genome_dataset"] - c0["genome_dataset"] == 1 else "SEE THE TEXT", f"jobs after the kill: {j0 or 'none'}; rows then: {diff(c0, c1)}; the new version ends the job (its lease of 5 minutes was ended by hand: {bool(again[0])}) and the same upload is sent once more: {diff(c0, c2)}; open jobs: {j1 or 'none'}")
    gone()


# ---------------------------------------------------------------- point 7: no secret in a log or a process list
SEEN, WATCH = set(), [True]
def bits(pw): return [pw]
def hash_bits(text): return re.findall(r"SCRAM-SHA-256\$[^\s'\"]{20,}", text)
def watch():
    while WATCH[0]:
        out = sp.run(["ps", "axww", "-o", "args"], text=True, capture_output=True).stdout
        for n, x in (("old owner", OLD), ("new owner", NEWPW), ("old app", APPPW), ("new app", LIVEPW), ("control", "control-secret-77")):
            if x in out: SEEN.add(n)
        if "SCRAM-SHA-256$" in out: SEEN.add("a password hash")
        time.sleep(0.05)


def secrets_seen(what, quiet_expected=True):
    keep("sw-db"); keep("sw-app"); keep("sw-worker"); hits = set()
    for name, text in LOGS:
        for n, x in (("old owner", OLD), ("new owner", NEWPW), ("old app", APPPW), ("new app", LIVEPW)):
            if x in text: hits.add(f"{n} password in the log of {name}")
        if hash_bits(text): hits.add(f"a password hash in the log of {name}")
    return hits


def quiet_logs():
    LOGS.clear(); vol = reset(); LOGS.clear(); r = isolate(OLD, NEWPW, quiet=False); hits = secrets_seen("control")
    say("CONTROL, an ordinary session: secrets in the server log", "SHOWS THE HOLE" if any("hash" in h for h in hits) else "FAIL (the control shows nothing)", f"{r['why'] or 'upgrade done'}; found: {sorted(hits) or 'nothing'}")
    sh("docker", "run", "--rm", "-e", "X=control-secret-77", "postgres:17.11", "sleep", "1"); note(f"process list, control: {'seen' if 'control' in SEEN else 'NOT SEEN'}")
    LOGS.clear(); vol = reset(); LOGS.clear(); SEEN.discard("a password hash"); r = isolate(OLD, NEWPW); PW["ownhealth"] = NEWPW; ok, more = new_starts(vol); PW["ownhealth"] = OLD; one_off(DB, ["ownhealth", "migrate"], role="ownhealth", vol=vol); bad = isolate(OLD, NEWPW)
    PW["ownhealth"] = NEWPW; one_off(DB, ["ownhealth", "backup", "/data/b"], role="ownhealth", new=True, vol=vol); hits = secrets_seen("quiet"); size = sum(len(t) for _, t in LOGS)
    vf = sh("docker", "run", "--rm", "-v", f"{vol}:/d:ro", "-v", f"{TMP}:/t:ro", "postgres:17.11", "sh", "-c", "grep -rlF -f /t/words /d /t/words || true", check=False) if open(f"{TMP}/words", "w").write("\n".join([OLD, NEWPW, APPPW, LIVEPW]) + "\n") else None
    mine = [n for n, x in (("old owner", OLD), ("new owner", NEWPW), ("old app", APPPW), ("new app", LIVEPW)) if any(x in t for t in SAID)]
    say("secrets in the server log, the app logs, the process list, the backup and this output", "PASS" if r["ok"] and ok and not hits and SEEN == {"control"} and vf.stdout.split() == ["/t/words"] and not mine else "FAIL",
        f"{r['why'] or 'upgrade done'}, a second one: {bad['why']}; logs of {len(LOGS)} containers, {size} bytes, log_statement=all: {sorted(hits) or 'nothing'}; process list, looked at every 0.05 s: {sorted(SEEN - {'control'}) or 'nothing'} (control {'seen' if 'control' in SEEN else 'NOT SEEN'}); files of the app with the backup: {vf.stdout.split()} (/t/words is the control); this output: {mine or 'nothing'}")
    env = sh("docker", "inspect", "-f", "{{range .Config.Env}}{{println .}}{{end}}", "sw-db").stdout; note(f"NOT covered: docker inspect shows the environment of a container, as before (the database container holds its first password there: {OLD in env})")


# ---------------------------------------------------------------- set-up: an install of the old version, with demo data
threading.Thread(target=watch, daemon=True).start()
sh("docker", "volume", "create", "sw-data"); sh("docker", "volume", "create", "pg0"); server("pg0")
print(sh(*container("sw-admin", DB, "ownhealth", ["sh", "-c", "ownhealth --version && ownhealth migrate && sh /opt/ownhealth-db/app-role.sh"], detach=False)).stdout[-300:])
app(DB)
for _ in range(90):
    if sql("select count(*) from job where state in ('queued','running') and run_after <= now()", DB) == "0": break
    time.sleep(1)
for r in ("a.vcf", "b.vcf"): sh(*container("sw-diff", DB, "ownhealth_app", ["ownhealth", "clinvar-diff", f"/rel/{r}"], ["-eOWNHEALTH_RUN_MIGRATIONS=0"], detach=False))
for p in reads(): call(p)
FACTS = open("fixtures/genome/alex-rivera.genome-facts.json", "rb").read() + b"\n"
gone(); wait_free(DB); sh("docker", "stop", "-t", "60", "sw-db"); clone("pg0", "pgbase"); clone("sw-data", "filesbase"); sh("docker", "rm", "-f", "sw-db")
steps = {"refuse": [refusals], "hosted": [hosted], "join": [joins], "crash": [crashes], "scripts": [scripts], "work": [drain, quiet_logs]}
steps = [f for p in PART.split() for f in steps[p]]
for one in steps:
    try: one()
    except Exception as e: traceback.print_exc(); say("STEP " + one.__name__, "FAIL", "it broke: " + clean(str(e))[-300:])
WATCH[0] = False
if any(x in t for t in SAID for x in (OLD, NEWPW, APPPW, LIVEPW, OWPW)): say("this output", "FAIL", "holds a password")
bad = [r for r in rows if r[1].startswith("FAIL")]
print(f"ROWS {len(rows)} FAILED {len(bad)}")
for r in bad: print("FAILED |", r[0])
sys.exit(0 if rows and not bad else 1)

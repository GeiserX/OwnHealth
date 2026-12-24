set -uo pipefail; cd server; export CARGO_TERM_COLOR=never; W=crates/ownhealth-genome/src/withdrawal.rs; rc=0
cp $W /tmp/v_here.rs; cp ../w_last.rs /tmp/v_last.rs; cp ../w_fast.rs /tmp/v_6db0.rs; cp ../w0.rs /tmp/v_bf5a.rs
for v in bf5a 6db0 last here; do cp /tmp/v_$v.rs $W; touch $W
  cargo test --locked -p ownhealth-api --test genome_minor_rule --no-run > /tmp/b.log 2>&1 || { echo "NOT BUILT $v"; tail -30 /tmp/b.log; exit 1; }
  cp $(grep -o "target/debug/deps/genome_minor_rule-[0-9a-f]*" /tmp/b.log | tail -1) /tmp/g_$v; echo "BUILT $v"; done
db=$(docker ps -q | head -1); q(){ docker exec $db psql -U postgres -Atqc "$1"; }
one(){ (cd crates/ownhealth-api && RUSTC_BOOTSTRAP=1 timeout 1500 /tmp/g_$2 -Zunstable-options --report-time) > /tmp/t.log 2>&1; r=$?; echo "=== $1 $2 rc=$r $(grep 'test result' /tmp/t.log)"; [ $r = 0 ] || [ $2 = bf5a ] || rc=1; sed "s/^/T $1 $2 /" /tmp/t.log | grep -E "^T [^ ]+ [^ ]+ test " | sort; }
q "select 'jit '||setting from pg_settings where name like 'jit%'"
for v in bf5a 6db0 last here; do one first $v; done
for v in here last 6db0 bf5a; do one reversed $v; done
q "alter system set jit = off"; q "select pg_reload_conf()"; sleep 1; q "show jit"
for v in bf5a 6db0 last here; do one nojit $v; done
q "alter system set jit = on"; q "alter system set session_preload_libraries = 'auto_explain'"; q "alter system set auto_explain.log_min_duration = 100"; q "alter system set auto_explain.log_analyze = on"; q "alter system set auto_explain.log_timing = off"; q "select pg_reload_conf()"; sleep 1
for v in last here; do from=$(date -u +%Y-%m-%dT%H:%M:%SZ); one plans $v; docker logs --since $from $db > /tmp/pg.log 2>&1
python3 -I - $v <<'P'
import re,sys
s=open('/tmp/pg.log',errors='replace').read(); b=re.split(r'(?m)^\d{4}-\d\d-\d\d [\d:.]+ UTC \[\d+\] ',s); o=[]
for x in b:
    m=re.search(r'duration: ([\d.]+) ms  plan:',x)
    if m: o.append((float(m[1]),x))
print('SLOW',sys.argv[1],'statements over 100 ms:',len(o),'total ms',round(sum(a for a,_ in o)),'of them this list',sum('genome_event e' in x for _,x in o))
print('SLOW JIT ms',round(sum(float(t) for _,x in o for t in re.findall(r'Total ([\d.]+) ms',x))))
for a,x in sorted(o,key=lambda y:-y[0])[:1]:
    i=x.find('\n',x.find('Query Text')); p=[l for l in x.split('\n') if re.search(r'cost=|JIT|Timing|Functions|Options',l)]
    print('PLAN',a,'ms'); [print('PLAN',l[:200]) for l in p[:45]+p[-6:]]
P
done; exit $rc

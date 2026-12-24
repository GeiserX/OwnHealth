set -uo pipefail; export OH_CALLS=1; export CARGO_TERM_COLOR=never; new=$PWD
git -c protocol.version=2 fetch -q --depth 1 origin tag v1.0.6; git -c protocol.version=2 fetch -q --depth 1 origin 806fec7f619e9592c2cac6bd9cc3bbe03afc62fc
git worktree add -q /tmp/old v1.0.6; git worktree add -q /tmp/main 806fec7f619e9592c2cac6bd9cc3bbe03afc62fc
for d in /tmp/old /tmp/main; do git -C $d log -1 --format='TREE %H'; cp fb_old.rs $d/server/crates/ownhealth-api/tests/zz_kinds.rs; mkdir -p $d/server/static; done
sed -i '/recheck_stored_flags/d' /tmp/old/server/crates/ownhealth-api/tests/zz_kinds.rs
cp fb_new.rs server/crates/ownhealth-api/tests/zz_kinds.rs; mkdir -p /tmp/oh-keep
run(){ find $2/server/crates $2/migrations -type f -exec touch {} +; (cd $2/server && OH_STAGE=$1 CARGO_TARGET_DIR=$new/server/target cargo test --locked -p ownhealth-api --test zz_kinds -- --nocapture) > /tmp/$1.log 2>&1; rc=$?
  echo "=== $1 rc=$rc"; grep -E "^(WAITS|EARLY|STATUS|STORED|ROW|EXPORT|test |Error|error|thread)|-->|panicked|test result" /tmp/$1.log | cut -c1-1500; [ $rc = 0 ] || { tail -40 /tmp/$1.log; exit 1; }; }
run old /tmp/old; run main /tmp/main; run new $new
cat > /tmp/ex.py <<'Q'
import json,glob,collections
for f in sorted(glob.glob('/tmp/oh-keep/export* none')):
    for s in ('same variant','own variant'):
        g=f[:-4]+s; a,b=(collections.Counter(open(x).read().split('\n')) for x in (f,g))
        out=[]
        for side,d in (('alone',a-b),('hidden',b-a)):
            for l in d.elements():
                name,_,row=l.partition(' ')
                try: r=json.loads(row)
                except ValueError: r={}
                brief={k:r.get(k) for k in ('gene','kind','release_to','carrier','sensitive','variation_id','ref_id') if r.get(k) not in (None,False)}
                out.append(f'{side} {name.split("/")[-1]} {json.dumps(brief) if len(brief)>1 else row[:500]}')
        print('EXPORT'+('SAME' if not out else 'DIFF'),g.split('/')[-1],len(out))
        for o in out[:60]: print('   ',o)
        idx=lambda d:{(r.get('variation_id'),r.get('kind'),r.get('release_to')):r for r in (json.loads(l.partition(' ')[2]) for l in d.elements())}
        A,B=idx(a-b),idx(b-a)
        for key in sorted(A.keys()&B.keys(),key=str):
            x,y=A[key],B[key]
            print('FIELDS',g.split('/')[-1],key[0],key[1],{k:(x.get(k),y.get(k)) for k in x.keys()|y.keys() if x.get(k)!=y.get(k)})
Q
python3 /tmp/ex.py
cat > /tmp/pairs.py <<'Q'
import re,sys
kinds=['published','class first','class second','missing first','missing second','extra first','extra second','moved to first','twice']; second=['none','same variant','own variant']
kept={}; rows={}
for l in open('/tmp/old.log',errors='replace'):
    m=re.match(r'STORED oh_kinds_(\d)_(\d) \| (\d+) \| (\S+) .* kept-back (true|false)',l)
    if m: kept.setdefault((kinds[int(m[1])],second[int(m[2])],int(m[3]),m[4]),[]).append(m[5]=='true')
for l in open('/tmp/new.log',errors='replace'):
    if l.startswith('ROW new'):
        f=l.rstrip().split(' | '); rows[(f[1],f[2],int(f[3]))]=' | '.join(f[7:]).strip()
bad=n=0
for (k,s,i),said in sorted(rows.items()):
    alone=rows[(k,'none',i)]
    if s=='none' or said==alone: continue
    n+=1; vid=900000+i
    # the last release kept its own line of 2026-10-01 back from the guardian of this child, and showed it in the other one
    told=(kept.get((k,'none',vid,'2026-10-01')),kept.get((k,s,vid,'2026-10-01')))
    ok=told==([False],[True]); bad+=not ok
    print('PAIR',k,'|',s,'|',i,'| the last release kept the line back:',told,'| EXPLAINED' if ok else '| NOT EXPLAINED','|',alone,'<>',said)
print('PAIRS',n,'not explained',bad,'rows',len(rows)); sys.exit(1 if bad or not kept or len(rows)!=1350 else 0)
Q
python3 /tmp/pairs.py

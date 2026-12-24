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
for l in open(sys.argv[1],errors='replace'):
    m=re.match(r'STORED oh_kinds_(\d)_(\d) \| (\d+) \| (\S+) .* kept-back (true|false)',l)
    if m: kept.setdefault((kinds[int(m[1])],second[int(m[2])],int(m[3]),m[4]),[]).append(m[5]=='true')
for l in open(sys.argv[2],errors='replace'):
    if re.match(r'ROW (new|main) ',l):
        f=l.rstrip().split(' | '); rows.setdefault(f[0][4:],{})[(f[1],f[2],int(f[3]))]=[x for x in ' | '.join(f[7:]).strip().split('; ') if x]
new=rows.get('new',{}); main=rows.get('main',{})
first=lambda x:x.startswith(('own 2026-10-01 ','own ALERT 2026-10-01 '))
bad=n=0; how={}
for (k,s,i),said in sorted(new.items()):
    alone=new[(k,'none',i)]
    if s=='none' or said==alone: continue
    n+=1; vid=900000+i
    told=(kept.get((k,'none',vid,'2026-10-01')),kept.get((k,s,vid,'2026-10-01')))
    # the last release told the first change to the one child and to the other one stored nothing, or kept it back
    cause={'None':'stored nothing','[True]':'kept it back'}.get(str(told[1])) if told[0]==[False] else None
    # so the first change is with the one child only; what follows is the same, told once a day late, or a downgrade less
    here=[x for x in said if not first(x)]; there=[x for x in alone if not first(x)]
    more=[x for x in here if x not in there]; less=[x for x in there if x not in here]
    if not more and not less: rest='the same after it'
    elif not less and len(more)==2 and 'upgraded_to_plp -null>' in more[0] and more[1].startswith('own ALERT') and not there: rest='told once by the first comparison'
    elif not more and not here and len(less)==2 and 'downgraded_from_plp' in less[0] and 'ALERT' in less[1]: rest='the end of a change never told is not told'
    else: rest=None
    ok=bool(cause and rest and any(map(first,alone)) and not any(map(first,said)))
    bad+=not ok; how[(cause,rest)]=how.get((cause,rest),0)+1
    print('PAIR',k,'|',s,'|',i,'| the last release:',told,cause,'|',rest,'| EXPLAINED' if ok else '| NOT EXPLAINED','|',alone,'<>',said)
for key,v in sorted(how.items(),key=str): print('HOW',v,*key)
print('PAIRS',n,'not explained',bad,'rows',len(new)); sys.exit(1 if bad or not kept or len(new)!=1350 else 0)
Q
cat /tmp/main.log /tmp/new.log > /tmp/both.log
python3 /tmp/pairs.py /tmp/old.log /tmp/both.log

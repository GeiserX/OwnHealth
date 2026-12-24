import json,sys,collections as C
d,y,root=sys.argv[1:4]
at={}
for l in open(d+'/af.tsv'):
    i,f,_,_,ch,po,rl,g=l.rstrip('\n').split('\t'); at[int(i)]=(ch,int(po),int(po)+int(rl)-1,[x for x in g.split(',') if x])
def lst(p):
    for l in open(root+p):
        f=l.rstrip('\n').split('\t')
        if l[0]!='#' and f[0]!='gene': yield f[0],f[1].replace('chr',''),int(f[2]),int(f[3])
S=list(lst('/sensitive_genes.tsv')); P=list(lst('/carrier_genes.tsv')); panel={g.upper() for g,*_ in P}
def near(L,c,a,b,f): return any(k==c and x-f<=b and z+f>=a for _,k,x,z in L)
ev=[json.loads(l) for l in open(d+'/events.ndjson')]; ev=[e for e in ev if e['to']==y]
print('ALL changes of the release',len(ev),'alerts',sum(e['alerted'] for e in ev),'with a finding',sum(e['fact'] is not None for e in ev),'readers',C.Counter(str(e['reader']) for e in ev))
def tab(name,s,base):
    a=[e for e in s if e['alerted']]; b=[e for e in base if e['alerted']]
    print(f"TABLE {name} | alerts {len(a)} of {len(b)} | other changes {len(s)-len(a)} of {len(base)-len(b)}")
gated=lambda e:e['sensitive'] or e['adult_onset'] or e['carrier']
main=[e for e in ev if not gated(e)]
tab('main shows, of all',main,ev)
tab('V shows (no finding names a record), of what main shows',[e for e in main if e['fact']],main)
k=[e for e in main if e['by_record']]; tab('K shows, of what main shows',k,main)
tab('K holds back for the other genes or the extent, of what main shows',[e for e in main if not e['by_record']],main)
for e in ev: e['c'],e['a'],e['b'],e['g']=at[e['vid']]
named=lambda e:any(g.upper() in panel for g in e['g'])
tab('names of the panel hold back, of what K shows',[e for e in k if named(e)],k)
tab('  of these with the panel gene first',[e for e in k if e['g'] and e['g'][0].upper() in panel],k)
marg=lambda e:near(S,e['c'],e['a'],e['b'],102000) or near(P,e['c'],e['a'],e['b'],12000)
tab('in the margins only, of what K shows',[e for e in k if marg(e)],k)
tab('  in the margins and named by the panel',[e for e in k if marg(e) and named(e)],k)
rest=[e for e in k if not named(e)]
for n,f in (('no gene',lambda e:not e['g']),('only genes without an own name (LOC)',lambda e:e['g'] and all(g.startswith('LOC') for g in e['g'])),('several genes',lambda e:len(e['g'])>1),('longer than one base',lambda e:e['b']>e['a'])):
    tab(n+', of what K shows',[e for e in k if f(e)],k); tab('  '+n+', of what K with the names shows',[e for e in rest if f(e)],rest)

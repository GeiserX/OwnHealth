import json,sys,collections as C
d=sys.argv[1]; y=sys.argv[2]
af={}; at={}
for l in open(d+'/af.tsv'):
    i,f,_,_,ch,po,rl=l.rstrip('\n').split('\t'); af[int(i)]=float(f) if f else None; at[int(i)]=(ch,int(po),int(po)+int(rl)-1)
ev=[json.loads(l) for l in open(d+'/events.ndjson')]
print('releases of the changes', C.Counter(e['to'] for e in ev), 'with a finding', sum(e['fact'] is not None for e in ev))
def p(e):
    f=af.get(e['vid']); return 0 if f is None else 1-(1-f)**2
for name,sel in (('NOT protected: the rule would suppress',lambda e:not(e['sensitive'] or e['adult_onset'] or e['carrier'])),('protected: hidden from a guardian already',lambda e:e['sensitive'] or e['adult_onset'] or e['carrier'])):
    s=[e for e in ev if e['to']==y and sel(e)]
    print('TABLE',name,'changes',len(s),'alerts',sum(e['alerted'] for e in s))
    g=C.defaultdict(list)
    for e in s: g[(e['kind'],e['alerted'],(e['old'] or {}).get('class') or ('not in the release before' if (e['old'] or {}).get('in_previous_release') is False else '-'),e['new']['class'],'0 stars' if not e['new'].get('stars') else '1+ stars')].append(e)
    for k,v in sorted(g.items(),key=lambda x:-len(x[1])):
        print('  ROW',*k,'| records',len(v),'| with a public frequency',sum(af.get(e['vid']) is not None for e in v),'| expected per person %.4f'%sum(map(p,v)),sep='  ')
    for a in (True,False):
        v=[e for e in s if e['alerted']==a]; print('  SUM alerted',a,len(v),'expected per person %.4f'%sum(map(p,v)),'with a frequency',sum(af.get(e['vid']) is not None for e in v))
    t=sorted((e for e in s if e['alerted']),key=p,reverse=True)[:12]
    print('  most common alerts: frequency', [round(af.get(e['vid']) or 0,5) for e in t])

# the places on the fixed lists: each gene with 2 kb around it, and the flank that a raw lookup keeps back too
def spans(path):
    for l in open(path):
        f=l.rstrip('\n').split('\t')
        if l[0]!='#' and f[0]!='gene': yield f[1].replace('chr',''),int(f[2])-2000,int(f[3])+2000
root=sys.argv[3]; S=C.defaultdict(list); P=C.defaultdict(list)
for c,a,b in spans(root+'/sensitive_genes.tsv'): S[c].append((a,b))
for c,a,b in spans(root+'/carrier_genes.tsv'): P[c].append((a,b))
hit=lambda L,c,a,b,f: any(x-f<=b and y+f>=a for x,y in L[c])
def where(e):
    c,a,b=at[e['vid']]
    if hit(S,c,a,b,0) or hit(P,c,a,b,0): return '1 reaches a listed gene'
    if hit(S,c,a,b,100000) or hit(P,c,a,b,10000): return '2 only in the flank a raw lookup keeps back'
    return '3 outside lists and flanks: a raw lookup shows it to every guardian'
s=[e for e in ev if e['to']==y and not(e['sensitive'] or e['adult_onset'] or e['carrier'])]
for a in (True,False):
    g=C.Counter((where(e),e['kind']) for e in s if e['alerted']==a)
    for k,n in sorted(g.items()): print('  WHERE alert',a,*k,n,sep=' | ')

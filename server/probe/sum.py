import json,sys,collections as C
d=sys.argv[1]; y=sys.argv[2]
af={}
for l in open(d+'/af.tsv'):
    i,f,*_=l.rstrip('\n').split('\t'); af[int(i)]=float(f) if f else None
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

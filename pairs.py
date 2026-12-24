import json,re,sys
kinds=['published','class first','class second','missing first','missing second','extra first','extra second','moved to first','twice']; second=['none','same variant','own variant']
kept={}; answer={}; rows={}; tale={}; text={}; now={}; page={}; again={}; control={}
for l in open(sys.argv[1],errors='replace'):
    m=re.match(r'STORED oh_kinds_(\d)_(\d) \| (\d+) \| (\S+) .* kept-back (true|false)',l)
    if m: kept.setdefault((kinds[int(m[1])],second[int(m[2])],int(m[3]),m[4]),[]).append(m[5]=='true')
    m=re.match(r'ANSWER oh_kinds_(\d)_(\d) \| (\d+) \| (.*)',l)
    if m: answer[(kinds[int(m[1])],second[int(m[2])],int(m[3]))]=json.loads(m[4])
for l in open(sys.argv[2],errors='replace'):
    f=l.rstrip('\n').split(' | ')
    if l.startswith('ROW new'):
        k=(f[1],f[2],int(f[3])); rows[k]=[x for x in ' | '.join(f[7:]).strip().split('; ') if x]; tale[k]=(f[4],f[5],f[6])
    elif l.startswith('TEXT '): text[(f[0][5:],f[1],int(f[2]))]=json.loads(' | '.join(f[3:]))
    elif l.startswith('NOW '):
        k=(f[0][4:],f[1],int(f[2])); now[k]=json.loads(f[3]); page[k]=json.loads(' | '.join(f[4:]))
    elif l.startswith('AGAIN '): again[(f[0][6:],f[1])]=int(f[4].split()[1])
    elif l.startswith('CONTROL '): control[(f[0][8:],f[1])]=(int(f[3]),int(f[4].split()[1]))
first=lambda x:x.startswith(('own 2026-10-01 ','own ALERT 2026-10-01 '))
def said(lists):
    if not lists: return 'nothing'
    out=[]
    for l in lists[0]: out.append(f"{l['to']} {l.get('kind','withheld '+str(l.get('withheld')))}: \"{l['text']}\"")
    for a in lists[1]: out.append(f"alert {a['says']['release_to']}")
    return ' + '.join(out)
bad=n=0; how={}
def wrong(why): global bad; bad+=1; print('NOT EXPLAINED',why)
for (k,s,i),got in sorted(rows.items()):
    alone=rows[(k,'none',i)]
    if s=='none' or got==alone: continue
    n+=1; vid=900000+i; a,b=(k,'none',i),(k,s,i); who=f'{k} | {s} | {i}'
    old=(answer.get((k,'none',vid)),answer.get((k,s,vid)))
    # the last release told the first change to the one child, and to the other one stored nothing or kept it back
    stored=(kept.get((k,'none',vid,'2026-10-01')),kept.get((k,s,vid,'2026-10-01')))
    cause={'None':'stored nothing','[True]':'kept it back'}.get(str(stored[1])) if stored[0]==[False] and old[0] and len(old[0][0])==1 and len(old[0][1])==1 else None
    if cause=='stored nothing' and old[1]: cause=None
    here=[x for x in got if not first(x)]; there=[x for x in alone if not first(x)]
    more=[x for x in here if x not in there]; less=[x for x in there if x not in here]
    if sorted(here)==sorted(there): rest='the same after it'
    elif not there and len(here)==2 and here[0].startswith('own 2026-10-02 upgraded_to_plp -null>') and here[1].startswith('own ALERT 2026-10-02'): rest='told once by the first comparison'
    elif not here and len(there)==2 and there[0].startswith('own 2026-10-02 downgraded_from_plp') and there[1].startswith('own ALERT 2026-10-02'): rest='the end of a change never told is not told'
    else: rest=None
    if not (cause and rest and any(map(first,alone)) and not any(map(first,got))): wrong(f'{who} {stored} {alone} <> {got}')
    # the page and the agent tool give the same class for both, and it is the one of the last release
    want={'Pathogenic':'plp','Uncertain_significance':'vus'}
    m=re.match(r'Some\(\(0, "(\w+)"\)\)',tale[b][1]); want=want[m[1]] if m else None
    classes=[[x.get('class') if x else None for x in now.get(w,[])] for w in (a,b)]
    if classes!=[[want],[want]]: wrong(f'{who} class now {classes}, the release says {want}')
    if not page.get(a) or page[a]!=page.get(b): wrong(f'{who} the page {page.get(a)} <> {page.get(b)}')
    if again.get((k,s))!=0 or again.get((k,'none'))!=0: wrong(f'{who} no later releases compared {again.get((k,s))}')
    how[(cause,rest)]=how.get((cause,rest),0)+1
    print('TABLE',who,'|',*tale[b],'| last release, without:',said(old[0]),'| last release, with:',said(old[1]),'| new, without:',said(text.get(a)),'| new, with:',said(text.get(b)),'| class now',*classes,'|',rest)
# the check for "nothing told again" can fail: a release that turns the classes is news, unless the dataset waits
for k,(told,waits) in sorted(control.items()):
    if (told==0)!=(waits==3): wrong(f'control {k} {told} {waits}')
if len(control)!=27 or len(again)!=27: wrong(f'controls {len(control)} {len(again)}')
for key,v in sorted(how.items(),key=str): print('HOW',v,*key)
print('PAIRS',n,'not explained',bad,'rows',len(rows)); sys.exit(1 if bad or not n or not kept or len(rows)!=1350 else 0)

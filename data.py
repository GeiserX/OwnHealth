# made-up persons for zz_real.rs. data.py panel | data.py real <older.vcf.gz> <newest.vcf.gz>
import gzip,hashlib,os,random,sys,collections
D='/tmp/data'
def wr(d,name,lines): os.makedirs(f'{D}/{d}',exist_ok=True); open(f'{D}/{d}/{name}','w').write(''.join(l+'\n' for l in lines))
if sys.argv[1]=='panel':
    M=('2',135851076,'900030','LCT'); L=('7',117559593,'900020','CFTR'); X=('8',1000,'900099','SYNTH1')
    def rel(d,day,rows):
        t=f'##fileformat=VCFv4.1\n##fileDate=202610{day:02}\n##reference=GRCh38\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\n'
        for (c,p,v,g),k in rows: t+=f'{c}\t{p}\t{v}\tG\tA\t.\t.\tCLNREVSTAT=criteria_provided,_single_submitter;CLNSIG={k};GENEINFO={g}:1\n'
        n=f'clinvar_202610{day:02}.vcf.gz'; b=gzip.compress(t.encode()); open(f'{D}/{d}/{n}','wb').write(b); open(f'{D}/{d}/{n}.md5','w').write(hashlib.md5(b).hexdigest()+f'  /inside/{n}\n'); return f'{D}/{d}/{n}'
    for d,first in (('none',[]),('elsewhere',[(L,'Uncertain_significance')])):
        wr(d,'calls.tsv',['chr2\t135851076\tG\tA','chr7\t117559593\tG\tA']); wr(d,'found.tsv',['show\tchr2\t135851076\tG\tA','keep\tchr7\t117559593\tG\tA'])
        x=[(X,'Benign')]; later=[(M,'Pathogenic'),(L,'Pathogenic')]
        wr(d,'releases',[rel(d,5,first+x),rel(d,12,first+x),rel(d,19,later+x),rel(d,26,later+x)])
else:
    random.seed(7); ok={str(i) for i in range(1,23)}|{'X'}
    def load(p):
        out=collections.defaultdict(list)
        for l in gzip.open(p,'rt'):
            if l[0]=='#': continue
            f=l.rstrip('\n').split('\t')
            if f[0] not in ok or set(f[3]+f[4])-set('ACGT') or len(f[3])>50 or len(f[4])>50: continue
            i=dict(x.split('=',1) for x in f[7].split(';') if '=' in x)
            if 'CLNSIG' not in i: continue
            out[f[2]].append((f[0],int(f[1]),f[3],f[4],i['CLNSIG'],i.get('CLNREVSTAT'),i.get('GENEINFO','').split(':')[0]))
        return out
    a,b=load(sys.argv[2]),load(sys.argv[3]); print('records',len(a),len(b))
    plp=lambda s:s.split('|')[0].split('/')[0] in ('Pathogenic','Likely_pathogenic')
    kinds=collections.defaultdict(list)
    for v,r in a.items():
        n=b.get(v)
        if len(r)>1: kinds['two rows'].append(v)
        if not n: kinds['gone'].append(v); continue
        x,y=r[0][4],n[0][4]
        if plp(x)!=plp(y): kinds['to plp' if plp(y) else 'from plp'].append(v)
        elif x!=y: kinds['class'].append(v)
        elif r[0][5]!=n[0][5]: kinds['stars'].append(v)
        elif r[0][:4]!=n[0][:4]: kinds['moved'].append(v)
        elif r[0][6]!=n[0][6]: kinds['gene'].append(v)
        elif len(r[0][2])!=len(r[0][3]): kinds['indel, same'].append(v)
        else: kinds['same'].append(v)
    for v,n in b.items():
        if v not in a: kinds['new, plp' if plp(n[0][4]) else 'new'].append(v)
    calls={}; found=[]
    for k,l in sorted(kinds.items()):
        take=random.sample(l,min(len(l),{'same':1500,'indel, same':500}.get(k,60))); print('KIND',k,len(l),'taken',len(take))
        for n,v in enumerate(take):
            for r in a.get(v,[])+b.get(v,[]): calls[(r[0],r[1],r[2],r[3])]=1
            if k in ('to plp','from plp','new, plp') and n<8:
                r=(b.get(v) or a[v])[0]; found.append('\t'.join(['show','chr'+r[0],str(r[1]),r[2],r[3]]))
    # the kept-back results are of one gene of the carrier panel
    for k in ('to plp','from plp','new, plp','class'):
        for v in [v for v in kinds[k] if (b.get(v) or a[v])[0][6]=='CFTR' and (b.get(v) or a[v])[0][0]=='7'][:5]:
            r=(b.get(v) or a[v])[0]; calls={(r[0],r[1],r[2],r[3]):1,**calls}; found.append('\t'.join(['keep','chr'+r[0],str(r[1]),r[2],r[3]]))
    # one row per position and reference: two calls of a person at one place are not made up here
    seen=set(); rows=[]
    for c,p,r,x in calls:
        if any((c,q) in seen for q in range(p-60,p+60)): continue
        seen.add((c,p)); rows.append((c,p,r,x))
    have={('chr'+c,str(p),r,x) for c,p,r,x in rows}
    found=[f for f in found if tuple(f.split('\t')[1:]) in have]
    print('calls',len(rows),'findings',collections.Counter(f.split('\t')[0] for f in found))
    at={(f[1][3:],int(f[2]),f[3],f[4]):set() for f in (l.split('\t') for l in found)}
    for m in (a,b):
        for v,l in m.items():
            for r in l:
                if r[:4] in at: at[r[:4]].add(v)
    for f in found:
        k,c,p,x,y=f.split('\t'); print('FOUND',k,c,p,x,y,'records',*sorted(at[(c[3:],int(p),x,y)]))
    wr('real','calls.tsv',['\t'.join(['chr'+c,str(p),r,x]) for c,p,r,x in rows]); wr('real','found.tsv',found); wr('real','releases',sys.argv[2:4])

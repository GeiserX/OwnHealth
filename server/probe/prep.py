# scratch only: the variants whose ClinVar entry differs between two releases
import gzip,sys
d=sys.argv[1]
def rows(p):
    with gzip.open(p,'rt') as f:
        for l in f:
            if l[0]=='#': continue
            c,pos,i,r,a,_,_,info=l.rstrip('\n').split('\t')[:8]
            t=dict(x.split('=',1) for x in info.split(';') if '=' in x)
            yield int(i),c,pos,r,a,t
old={i:hash((t.get('CLNSIG'),t.get('CLNREVSTAT'))) for i,c,p,r,a,t in rows(d+'/x.vcf.gz')}
ok={str(n) for n in range(1,23)}|{'X','Y','MT'}; n=new=ch=0; bad={}; seen=set()
with open(d+'/calls.tsv','w') as o, open(d+'/af.tsv','w') as q:
    for i,c,p,r,a,t in rows(d+'/y.vcf.gz'):
        n+=1
        if c not in ok or a=='.' or not set(r+a)<=set('ACGTN'):
            if old.get(i)!=hash((t.get('CLNSIG'),t.get('CLNREVSTAT'))): k='no place' if c not in ok else 'no allele' if a=='.' else 'unclear allele'; bad[k]=bad.get(k,0)+1
            continue
        if old.get(i)==hash((t.get('CLNSIG'),t.get('CLNREVSTAT'))): continue
        new+=i not in old; ch+=i in old
        af=next((float(t[k]) for k in ('AF_EXAC','AF_TGP','AF_ESP') if k in t),None)
        q.write(f"{i}\t{'' if af is None else af}\t{t.get('CLNSIG')}\t{t.get('GENEINFO','').split(':')[0]}\t{c}\t{p}\t{len(r)}\t{','.join(g.split(':')[0] for g in t.get('GENEINFO','').split('|') if g)}\n")
        k=(c,p,r,a)
        if k in seen: continue
        seen.add(k); o.write('\t'.join(['chr'+('M' if c=='MT' else c),p,r,a])+'\n')
print(f"records in the newer release {n}, in the older {len(old)}; used: new {new}, changed {ch}, variants {len(seen)}")
print('changed records that no call can carry',bad)

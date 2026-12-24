set -uo pipefail; mkdir -p /tmp/nc; cd /tmp/nc; for d in 20261004 20261221; do for f in clinvar_$d.vcf.gz clinvar_$d.vcf.gz.md5; do curl -sf --retry 5 -m 900 -O https://ftp.ncbi.nlm.nih.gov/pub/clinvar/vcf_GRCh38/weekly/$f || exit 1; done; done; cd - > /dev/null
python3 data.py real /tmp/nc/clinvar_20261004.vcf.gz /tmp/nc/clinvar_20261221.vcf.gz || exit 1
export CARGO_TERM_COLOR=never; mkdir -p server/static /tmp/oh-keep; { cat zz_real.rs; echo 'fn hidden(minor: bool) -> String { ownhealth_genome::clinvar::other_reader_sql("e", minor) }'; } > server/crates/ownhealth-genome/tests/zz_real.rs; cd server; rc=0
export PGPASSWORD=postgres; sql(){ psql -qAt -h 127.0.0.1 -p 55432 -U postgres -c "$1"; }
for jit in on off; do sql "alter system set jit = $jit"; sql "select pg_reload_conf()" > /dev/null; sleep 1; echo "JIT $(sql 'show jit')"
 for t in zz_child zz_child_second zz_child_second zz_child; do cargo test --release --locked -p ownhealth-genome --test zz_real -- --nocapture --exact $t > /tmp/t.log 2>&1 || { rc=1; tail -20 /tmp/t.log; }; grep -E "^(TIME|STEP)" /tmp/t.log | sed "s/^/$jit /"; done; done
grep -E "^TOLD" /tmp/t.log; exit $rc

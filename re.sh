set -e; mkdir -p /tmp/nc; cd /tmp/nc; for d in 20261004 20261221; do for f in clinvar_$d.vcf.gz clinvar_$d.vcf.gz.md5; do curl -sf --retry 5 -m 900 -O https://ftp.ncbi.nlm.nih.gov/pub/clinvar/vcf_GRCh38/weekly/$f; done; cat *$d*.md5; done; ls -l; cd - > /dev/null
python3 data.py real /tmp/nc/clinvar_20261004.vcf.gz /tmp/nc/clinvar_20261221.vcf.gz; bash run.sh zz_adult zz_child

set -euo pipefail
cargo test --locked --no-fail-fast -p ownhealth-api --test hla_marker_views --test drug_check_hla --test drug_check_pgx_conflict --test genome --test genome_grid --test genome_site_flag --test genome_minor_rule --test summary

set -euo pipefail
cargo test --locked --no-fail-fast -p ownhealth-mcp --test drug_check_hla --test genome_withdrawal --test genome_site_flag --test genome_screen --test provider_policy

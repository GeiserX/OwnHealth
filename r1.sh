set -uo pipefail; cd server; export CARGO_TERM_COLOR=never; . ../lib.sh; set +e
one $X/ownhealth-genome/src/clinvar.rs $'    let Some((at, by)) = ended else { return shown };' $'    let Some((at, by)) = ended.filter(|_| shown.status != "open") else {\n        return shown;\n    };'
red $'the alert ends for the guardians' an_alert_ends_with_its_file_whatever_is_kept_back $'the file is retracted, Some(false)' -p ownhealth-api --test genome_minor_rule -- an_alert_ends_with_its_file_whatever_is_kept_back --exact
one $X/ownhealth-genome/src/clinvar.rs $'crate::withdrawal::supported_until_retracted_sql(event);' $'crate::withdrawal::supported_sql(event);'
red $'a finding that went with its file supports the history' an_alert_ends_with_its_file_whatever_is_kept_back $'the file is retracted, None' -p ownhealth-api --test genome_minor_rule -- an_alert_ends_with_its_file_whatever_is_kept_back --exact
one $X/ownhealth-genome/src/withdrawal.rs $'not_withdrawn_sql("gs", "null", true)' $'not_withdrawn_sql("gs", "null", false)'
red $'a withdrawn finding supports nothing' an_alert_ends_with_its_file_whatever_is_kept_back $'withdrawn before, None' -p ownhealth-api --test genome_minor_rule -- an_alert_ends_with_its_file_whatever_is_kept_back --exact
one $X/ownhealth-genome/src/clinvar.rs $'where e.id = $1 and e.profile_id = $2 and (o.id = e.id or o.alerted) \\' $'where e.id = $1 and e.profile_id = $2 and (o.id = e.id or (o.alerted and d.status = \'current\')) \\'
red $'a replaced file still tells the change' an_alert_ends_with_its_file_whatever_is_kept_back $'a newer file of the sample, Some(true)' -p ownhealth-api --test genome_minor_rule -- an_alert_ends_with_its_file_whatever_is_kept_back --exact
one $X/ownhealth-genome/src/clinvar.rs $'        .filter(|told| told.retracted_at.is_none())' $'        .filter(|told| told.retracted_at.is_none() && told.superseded_at.is_none())'
red $'handed over to a replaced file that shows it' an_alert_ends_with_its_file_whatever_is_kept_back $'a newer file, then the other one goes, Some(true)' -p ownhealth-api --test genome_minor_rule -- an_alert_ends_with_its_file_whatever_is_kept_back --exact
exit $rc

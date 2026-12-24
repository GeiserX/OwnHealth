set -uo pipefail; cd server; export CARGO_TERM_COLOR=never; . ../lib.sh; set +e
one $X/ownhealth-genome/src/clinvar_fetch.rs $'                files.push(Downloaded(dest.clone()));\n' $'                if !name.is_empty() {\n                    files.clear();\n                } else {\n                    files.push(Downloaded(dest.clone()));\n                }\n'
red $'a downloaded part stays' a_release_that_does_not_come_whole_changes_nothing_on_file $'a part of a file stays' -p ownhealth-genome --test clinvar_older -- a_release_that_does_not_come_whole_changes_nothing_on_file --exact
one $X/ownhealth-genome/src/clinvar_older.rs $'        same_rows(conn, dataset, rebuilt).await\n' $'        Ok(same_rows(conn, dataset, rebuilt).await? || dataset.is_nil() || !rebuilt.is_empty())\n'
red $'rows that do not match go on' another_genome_file_of_the_sample_ends_the_wait_whatever_the_cause $'day 12' -p ownhealth-genome --test clinvar_older -- another_genome_file_of_the_sample_ends_the_wait_whatever_the_cause --exact
one $X/ownhealth-genome/src/clinvar.rs $'        again = Some((path.clone(), prev));' $'        again = Some((release.to_path_buf(), date.max(prev)));\n        let _ = path;'
red $'the newest release stands for the last one' releases_missed_before_the_upgrade_are_told_as_one_change $'it stays' -p ownhealth-genome --test clinvar_older -- releases_missed_before_the_upgrade_are_told_as_one_change --exact
exit $rc

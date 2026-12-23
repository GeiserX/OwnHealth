. ./lib.sh
R="-p ownhealth-api --test genome_minor_rule"
green -p ownhealth-core --lib audit
green $R
one $AUD 'GENOME_IDS.replace_all(args, "…").into_owned()' 'args.to_string()'
red "1 the arguments stay, unit" audit::tests::the_arguments_of_a_minor_s_entry_name_no_genome_id 'src_id=src_g_0123456789_abcdefgh' -p ownhealth-core --lib audit
one $AUD 'GENOME_IDS.replace_all(args, "…").into_owned()' 'args.to_string()'
red "1 the arguments stay, page" the_log_of_a_child_names_no_genome_id_in_the_arguments 'src_id=src_g_0123456789_abcdefgh' $R the_log_of_a_child
L=the_log_of_a_child_names_no_genome_id_in_the_arguments
one $EXP 'entry["args_summary"] = shown["args_summary"].take();' 'let _ = &mut shown;'
red "1 the archive drops the entry" $L 'archive: ' $R the_log_of_a_child
one $EXP 'entry["args_summary"] = shown["args_summary"].take();' 'entry["args_summary"] = json!(ownhealth_core::audit::without_genome_ids(entry["args_summary"].as_str().unwrap_or_default()));'
red "1 the archive drops the entry of a change" $L 'archive, changes: ' $R the_log_of_a_child
one $AUD 'text = UUIDS.replace_all(&text, "…").into_owned();' ''
red "1 a plain id stays" audit::tests::the_arguments_of_a_minor_s_entry_name_no_genome_id 'dataset_id=0190f0a0' -p ownhealth-core --lib audit
one $PRO '    call.perm = Some(perm);' ''
red "2 the source of a profile" the_source_of_a_profile_says_whether_the_rule_applies 'lucia: {' $R the_source_of_a_profile
echo "=== RESULT rc=$rc"; exit $rc

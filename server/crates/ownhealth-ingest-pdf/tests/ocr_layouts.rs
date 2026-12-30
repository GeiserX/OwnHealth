//! Synthetic OCR word boxes, in PDF points. No live profile, file, or OCR model is needed.
use ownhealth_core::acceptance::{MIN_THRESHOLD, auto_accept};
use ownhealth_ingest_pdf::{
    classify::{classify, identity_match},
    extract::{Extraction, extract_model},
    textlayer::{PWord, PageModel, PdfModel},
};
use serde_json::json;

type Line<'a> = &'a [(f64, &'a str)];
const HEADER: Line<'_> = &[
    (40., "Test"),
    (64., "Name"),
    (258., "Result"),
    (337., "Unit"),
    (416., "Reference"),
    (466., "Range"),
];

fn run(lines: &[Line<'_>], ocr: bool) -> Extraction {
    let mut words = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let y = 60. + i as f64 * 14.;
        for &(x, t) in *line {
            words.push(PWord::new(t, x, y, x + 4. * t.chars().count() as f64, y + 10.));
        }
    }
    let mut flags = serde_json::Map::new();
    if ocr {
        flags.insert("ocr".into(), json!({"engine":"test"}));
    }
    let page = PageModel {
        page_no: 1,
        width: 600.,
        height: 800.,
        words,
        text_layer_ok: true,
        flags,
    };
    extract_model(PdfModel {
        pages: vec![page],
        metadata: vec![],
        annotations: vec![],
        flags: Default::default(),
    })
    .expect("synthetic extraction")
}

#[test]
fn separate_collection_from_receive_time_and_an_unrelated_birth_label() {
    for date in ["18 Apr 202510:35", "18 Apr 2025_ 10:35", "18 Apr 2025 10:35"] {
        let c = classify(&[
            "Parent Birth Date: 09/02/1951".into(),
            "Birth Date: 14/05/1979".into(),
            format!("Received Date/Time: 19 Apr 2025 08:05 Collected Date/Time: {date}"),
        ]);
        assert_eq!(c.birth_date.expect("birth").to_string(), "1979-05-14");
        assert_eq!(c.collected_at.expect("collection").to_string(), "2025-04-18 10:35:00");
        assert_eq!(c.printed_dates.collected.as_deref(), Some(date));
        assert_eq!(
            identity_match(
                Some("Alex Rivera"),
                c.birth_date,
                "Alex Rivera",
                Some("1979-05-15".parse().expect("date"))
            ),
            "mismatch"
        );
    }
    let c = classify(&[
        "Guardian Birth Date: 14/05/1979".into(),
        "Birth Date of Mother: 09/02/1951".into(),
        "Collected Date/Time: 18 Apr 202525:00".into(),
    ]);
    assert_eq!((c.birth_date, c.collected_at), (None, None));
}

#[test]
fn separated_label_preserves_the_joined_clock_and_its_zone() {
    let date = "18 Apr 202510:35 +03:00";
    let c = classify(&["Collection Date/Time:".into(), date.into()]);
    assert_eq!(c.printed_dates.collected.as_deref(), Some(date));
    assert_eq!(c.collected_at.expect("printed time").to_string(), "2025-04-18 10:35:00");
    assert_eq!(
        c.collected_clock,
        ownhealth_ingest_pdf::classify::PrintedClock::OtherZone
    );
}

#[test]
fn centred_headings_keep_units_comparators_classes_and_source_coordinates() {
    let ext = run(
        &[
            HEADER,
            &[
                (43., "Glucose....."),
                (210., ".:"),
                (249., "<"),
                (263., "85"),
                (313., "mg/dL"),
                (396., "(70-105)"),
            ],
            &[(42., "Ferritin"), (302., "49.8"), (374., "ng/mL")],
            &[(46., "Pollen"), (86., "A..."), (248., "Class"), (280., "2")],
            &[(45., "Reference"), (110., "Range"), (249., "42"), (321., "mg/dL")],
            &[(45., "Glucose"), (249., "37"), (290., "56"), (321., "mg/dL")],
            &[(45., "Pollen"), (243., "3"), (261., "Class"), (300., "2")],
            &[(45., "Reported"), (100., "by")],
            &[(45., "Footer"), (249., "12"), (321., "mg/dL")],
        ],
        true,
    );
    let results = ext.results();
    assert_eq!(results.len(), 3);
    let r = results[0].1;
    assert_eq!(
        [r.text("name"), r.text("value"), r.text("unit"), r.text("ref_range")],
        ["Glucose", "< 85", "mg/dL", "(70-105)"]
    );
    assert_eq!(r.cells.get("value").expect("value").bbox, Some([249., 74., 271., 84.]));
    assert_eq!(r.page_no, 1);
    assert_eq!(results[1].1.text("value"), "49.8");
    assert_eq!(results[2].1.text("value"), "Class 2");
    for (spec, r) in results {
        assert!(!auto_accept(r.conf(spec.prior), &[], "rules_text", "matched", MIN_THRESHOLD).auto);
    }
    assert_eq!(ext.no_table_pages, [1]);
}

#[test]
fn headerless_scans_require_repeated_evidence_and_keep_ambiguous_bounds_out() {
    let one: &[(f64, &str)] = &[(30., "HGB"), (310., "131"), (421., "110-150"), (520., "g/L")];
    let two: &[(f64, &str)] = &[(30., "PLT"), (314., "220"), (424., "150-450"), (520., "10^9/L")];
    let mixed: &[(f64, &str)] = &[
        (30., "RBC"),
        (313., "4.71"),
        (419., "4.2-5.3"),
        (422., "4.1-5.2"),
        (519., "10^12/L"),
    ];
    let extra: &[(f64, &str)] = &[(30., "Other"), (310., "4"), (423., "7"), (520., "g/L")];
    let misaligned: &[(f64, &str)] = &[(30., "TSH"), (180., "4.3"), (422., "2-5"), (520., "mg/L")];
    assert!(run(&[one], true).results().is_empty());
    assert!(run(&[one, two], false).results().is_empty());
    assert!(run(&[one, misaligned], true).results().is_empty());
    let reordered = run(&[misaligned, one, two], true);
    assert_eq!(reordered.results().len(), 2);
    assert_eq!(reordered.results()[0].1.text("name"), "HGB");
    assert_eq!(reordered.results()[1].1.text("name"), "PLT");
    let ext = run(&[one, two, mixed, extra, misaligned], true);
    assert_eq!(ext.results().len(), 3);
    for (spec, r) in ext.results() {
        assert!(!auto_accept(r.conf(spec.prior), &[], "rules_text", "matched", MIN_THRESHOLD).auto);
    }
    let r = ext.results()[2].1;
    assert_eq!(
        [r.text("name"), r.text("value"), r.text("unit"), r.text("ref_range")],
        ["RBC", "4.71", "10^12/L", ""]
    );
    assert_eq!(ext.no_table_pages, [1]);
}

#[test]
fn parameter_filter_preserves_pending_and_adjacent_free_text_results() {
    let ext = run(
        &[
            &[(30., "Parameter"), (240., "Result"), (330., "Unit")],
            &[(35., "Culture"), (251., "Pending")],
            &[(35., "Page"), (80., "1"), (243., "of"), (281., "3")],
            &[(30., "Analyte"), (240., "Result"), (330., "Unit")],
            &[(35., "Colour"), (251., "Amber")],
        ],
        true,
    );
    assert_eq!(ext.pending().len(), 1);
    assert_eq!(ext.results().len(), 1);
    assert_eq!(ext.results()[0].1.text("value"), "Amber");
}

#[test]
fn a_patient_block_is_not_a_table_and_a_shifted_reference_is_not_a_unit() {
    use ownhealth_ingest_pdf::tables::{GENERIC, extract_page};
    let header: Line<'_> = &[(30., "Test"), (240., "Results")];
    let dob: Line<'_> = &[(30., "DOB:"), (250., "14/05/1979")];
    let title = run(
        &[
            header,
            dob,
            &[(30., "Age:"), (250., "40")],
            &[(30., "ID:"), (250., "10234")],
        ],
        false,
    );
    assert_eq!(extract_page(&title.pdf.pages[0], &GENERIC).headers, 0);
    assert!(title.results().is_empty());
    let ext = run(
        &[
            &[(181., "Examination"), (241., "results")],
            &[(30., "Birth"), (70., "Date:"), (150., "14/05/1979")],
            &[(30., "Age:"), (280., "40")],
            &[(30., "ID:"), (280., "10234")],
            &[
                (30., "Parameter"),
                (240., "Result"),
                (330., "Unit"),
                (413., "Reference"),
                (465., "range"),
            ],
            &[
                (35., "Glucose"),
                (251., "83"),
                (330., "mg/dL"),
                (394., "70"),
                (410., "-"),
                (426., "105"),
            ],
            &[(35., "Page"), (80., "1"), (243., "of"), (281., "3")],
        ],
        true,
    );
    assert_eq!(ext.results().len(), 1);
    let r = ext.results()[0].1;
    assert_eq!(
        [r.text("name"), r.text("value"), r.text("unit"), r.text("ref_range")],
        ["Glucose", "83", "mg/dL", "70 - 105"]
    );
}

#[test]
fn birth_date_belongs_to_the_person_in_the_heading() {
    let guardian = classify(&["Guardian:".into(), "Name: Sam Rivera".into(), "DOB: 14/05/1979".into()]);
    assert_eq!((guardian.patient_name, guardian.birth_date), (None, None));
    for heading in ["Mother's details:", "Guardian information:", "Father:"] {
        let mut lines = vec![heading.to_owned(), "Birth Date: 14/05/1979".into()];
        assert_eq!(classify(&lines).birth_date, None);
        lines.extend(["Patient: Alex Rivera".to_owned(), "Birth Date: 23/02/2015".to_owned()]);
        assert_eq!(
            classify(&lines).birth_date.expect("patient date").to_string(),
            "2015-02-23"
        );
    }
}

#[test]
fn patient_name_reopens_the_patient_block() {
    for heading in ["Doctor:", "Physician:", "Parent:"] {
        for label in ["Patient Name:", "Patient's Name:", "Patient’s Name:"] {
            let c = classify(&[
                heading.into(),
                "Dr Smith".into(),
                format!("{label} Alex Rivera"),
                "Date of Birth: 23/02/2015".into(),
            ]);
            assert_eq!(c.patient_name.as_deref(), Some("Alex Rivera"), "{heading} {label}");
            assert_eq!(c.birth_date.expect("patient date").to_string(), "2015-02-23");
        }
    }
}

#[test]
fn joined_clock_preserves_accented_month_names() {
    for (date, expected) in [
        ("3 août 202509:15", "2025-08-03 09:15:00"),
        ("18 März 202510:35", "2025-03-18 10:35:00"),
    ] {
        let c = classify(&[format!("Collection Date/Time: {date}")]);
        assert_eq!(c.printed_dates.collected.as_deref(), Some(date));
        assert_eq!(c.collected_at.expect("collection").to_string(), expected);
    }
}

#[test]
fn a_birth_date_footer_does_not_hide_a_result() {
    let ext = run(
        &[
            &[(30., "Test"), (240., "Results")],
            &[(30., "Glucose"), (251., "85"), (330., "mg/dL")],
            &[(30., "Birth"), (70., "Date:"), (150., "14/05/1979")],
        ],
        false,
    );
    assert!(ext.results().iter().any(|(_, r)| r.text("name") == "Glucose"));
}

#[test]
fn ordinary_and_centred_tables_keep_each_others_results() {
    let ordinary: Line<'_> = &[(30., "Parameter"), (240., "Result"), (330., "Unit")];
    let colour: Line<'_> = &[(35., "Colour"), (251., "Amber")];
    let iron: Line<'_> = &[(42., "Ferritin"), (302., "49.8"), (374., "ng/mL")];
    for lines in [[ordinary, colour, HEADER, iron], [HEADER, iron, ordinary, colour]] {
        let ext = run(&lines, true);
        let results = ext.results();
        assert_eq!(results.len(), 2);
        assert!(results.iter().any(|(_, r)| r.text("value") == "Amber"));
        assert!(
            results
                .iter()
                .any(|(_, r)| r.text("value") == "49.8" && r.text("unit") == "ng/mL")
        );
        assert_eq!(ext.no_table_pages, [1]);
    }
}

#[test]
fn rejected_centred_rows_do_not_set_an_inference_boundary() {
    use ownhealth_ingest_pdf::tables::{GENERIC, extract_page};
    let ext = run(&[HEADER, &[(100., "Ferritin"), (302., "49.8"), (374., "ng/mL")]], false);
    assert_eq!(extract_page(&ext.pdf.pages[0], &GENERIC).first_header, None);
}

#[test]
fn patient_headings_are_not_names() {
    for heading in [
        "Patient details",
        "Patient information:",
        "Patient's info",
        "Patient’s details",
    ] {
        let mut lines = vec!["Datos del tutor".into(), "Nombre: Sam Rivera".into(), heading.into()];
        assert_eq!(classify(&lines).patient_name, None, "{heading}");
        lines.extend(["Name: Alex Rivera".into(), "DOB: 23/02/2015".into()]);
        let c = classify(&lines);
        assert_eq!(c.patient_name.as_deref(), Some("Alex Rivera"), "{heading}");
        assert_eq!(c.birth_date.expect("patient date").to_string(), "2015-02-23");
    }
}

#[test]
fn patient_variants_reopen_after_staff() {
    for label in ["Patient(e):", "Patient(in):", "Patientin:"] {
        let c = classify(&[
            "Doctor:".into(),
            "Dr Smith".into(),
            format!("{label} Alex Rivera"),
            "Date of Birth: 23/02/2015".into(),
        ]);
        assert_eq!(c.patient_name.as_deref(), Some("Alex Rivera"), "{label}");
        assert_eq!(c.birth_date.expect("patient date").to_string(), "2015-02-23");
    }
}

#[test]
fn patient_without_colon_reopens_after_staff() {
    for label in [vec!["Patient", "Alex Rivera"], vec!["Patient Alex Rivera"]] {
        let mut lines = vec!["Doctor:".to_owned(), "Dr Smith".into()];
        lines.extend(label.into_iter().map(String::from));
        lines.push("DOB: 23/02/2015".into());
        let c = classify(&lines);
        assert_eq!(c.patient_name.as_deref(), Some("Alex Rivera"));
        assert_eq!(c.birth_date.expect("patient date").to_string(), "2015-02-23");
    }
}

#[test]
fn dob_before_a_result_keeps_the_header() {
    let header: Line<'_> = &[(30., "Test"), (240., "Results")];
    let dob: Line<'_> = &[(30., "DOB:"), (250., "14/05/1979")];
    let glucose: Line<'_> = &[(30., "Glucose"), (250., "85")];
    let ext = run(&[header, dob, glucose], false);
    assert_eq!(ext.results().len(), 1);
    let r = ext.results()[0].1;
    assert_eq!([r.text("name"), r.text("value")], ["Glucose", "85"]);
}

#[test]
fn rejected_centred_block_flags_a_page_with_ordinary_results() {
    let ordinary: Line<'_> = &[(30., "Parameter"), (240., "Result"), (330., "Unit")];
    let result: Line<'_> = &[(30., "Glucose"), (251., "85"), (330., "mg/dL")];
    let rejected: Line<'_> = &[(100., "Ferritin"), (302., "49.8"), (374., "ng/mL")];
    for lines in [
        [HEADER, rejected, ordinary, result],
        [ordinary, result, HEADER, rejected],
    ] {
        let ext = run(&lines, false);
        assert_eq!(ext.results().len(), 1);
        assert_eq!(ext.results()[0].1.text("name"), "Glucose");
        assert_eq!(ext.no_table_pages, [1]);
    }
}

#[test]
fn recovery_stops_at_the_report_footer() {
    let one: Line<'_> = &[(30., "HGB"), (310., "131"), (421., "110-150"), (520., "g/L")];
    let two: Line<'_> = &[(30., "PLT"), (314., "220"), (424., "150-450"), (520., "10^9/L")];
    for stop in ["Validated by", "Validado por", "End of report", "Verified by"] {
        let footer: Line<'_> = &[(30., stop)];
        let ext = run(
            &[
                HEADER,
                &[(42., "Ferritin"), (302., "49.8"), (374., "ng/mL")],
                footer,
                &[(42., "Glucose"), (302., "85"), (374., "mg/dL")],
            ],
            true,
        );
        assert_eq!(ext.results().len(), 1, "{stop}");
        assert_eq!(ext.results()[0].1.text("name"), "Ferritin");
        assert!(run(&[one, footer, two], true).results().is_empty(), "{stop}");
    }
}

#[test]
fn sparse_flags_keep_their_reference_ranges() {
    let ext = run(
        &[
            &[
                (30., "HGB"),
                (310., "170"),
                (370., "H"),
                (421., "110-150"),
                (520., "g/L"),
            ],
            &[
                (30., "PLT"),
                (314., "120"),
                (370., "L"),
                (424., "150-450"),
                (520., "10^9/L"),
            ],
        ],
        true,
    );
    let results = ext.results();
    assert_eq!(results.len(), 2);
    for ((_, r), (flag, range)) in results.iter().zip([("H", "110-150"), ("L", "150-450")]) {
        assert_eq!([r.text("flag"), r.text("ref_range")], [flag, range]);
        assert!(r.cells.get("flag").expect("flag").bbox.is_some());
    }
}

#[test]
fn page_numbers_do_not_end_ocr_recovery() {
    let page: Line<'_> = &[(30., "Página"), (80., "1"), (100., "de"), (120., "2")];
    let one: Line<'_> = &[(30., "HGB"), (310., "131"), (421., "110-150"), (520., "g/L")];
    let two: Line<'_> = &[(30., "PLT"), (314., "220"), (424., "150-450"), (520., "10^9/L")];
    let iron: Line<'_> = &[(42., "Ferritin"), (302., "49.8"), (374., "ng/mL")];
    for lines in [[page, one, two], [one, page, two]] {
        let ext = run(&lines, true);
        let names: Vec<_> = ext.results().into_iter().map(|(_, r)| r.text("name")).collect();
        assert_eq!(names, ["HGB", "PLT"]);
        assert_eq!(ext.no_table_pages, [1]);
    }
    let ext = run(&[HEADER, page, iron], true);
    assert_eq!(ext.results().len(), 1);
    assert_eq!(ext.results()[0].1.text("name"), "Ferritin");
    assert_eq!(ext.no_table_pages, [1]);
}

#[test]
fn patient_form_text_does_not_reassign_a_guardians_details() {
    for heading in ["Datos del tutor", "Guardian:", "Mother's details:"] {
        for text in [
            "Patient copy",
            "Patient signature",
            "Patient consent",
            "Patient guardian Sam Rivera",
            "Patient Sam Rivera",
            "Patient(e) copy",
        ] {
            let mut lines = vec![
                heading.to_owned(),
                text.into(),
                "Nombre: Sam Rivera".into(),
                "Fecha de nacimiento: 14/05/1979".into(),
            ];
            let c = classify(&lines);
            assert_eq!((c.patient_name, c.birth_date), (None, None), "{heading} {text}");
            lines.extend(["Patient".into(), "Alex Rivera".into(), "DOB: 23/02/2015".into()]);
            let patient = classify(&lines);
            assert_eq!(patient.patient_name.as_deref(), Some("Alex Rivera"));
            assert_eq!(patient.birth_date.expect("patient date").to_string(), "2015-02-23");
        }
    }
    for text in ["Patient guardian Sam Rivera", "Patient consent form", "Patient copy"] {
        let lines = ["Physician:", text, "DOB: 14/05/1979"].map(String::from);
        let c = classify(&lines);
        assert_eq!((c.patient_name, c.birth_date), (None, None), "{text}");
    }
}

#[test]
fn sex_and_gender_are_not_results_in_a_patient_block() {
    use ownhealth_ingest_pdf::tables::{GENERIC, extract_page};
    let header: Line<'_> = &[(30., "Test"), (240., "Results")];
    let dob: Line<'_> = &[(30., "DOB:"), (250., "14/05/1979")];
    for label in ["Sex:", "Gender:", "SEX", "Gender"] {
        let detail: Line<'_> = &[(30., label), (250., "Female")];
        let title = run(&[header, dob, detail], false);
        assert_eq!(extract_page(&title.pdf.pages[0], &GENERIC).headers, 0, "{label}");
        assert!(title.results().is_empty());
        let test: Line<'_> = &[
            (30., "Sex"),
            (50., "hormone"),
            (88., "binding"),
            (125., "globulin"),
            (250., "42"),
        ];
        let ext = run(&[header, dob, detail, test], false);
        assert_eq!(ext.results().len(), 1, "{label}");
        assert_eq!(ext.results()[0].1.text("name"), "Sex hormone binding globulin");
    }
}

#[test]
fn centred_rows_do_not_use_a_second_number_as_a_unit() {
    let ext = run(
        &[
            HEADER,
            &[(43., "Glucose"), (249., "85"), (337., "1")],
            &[(43., "Glucose"), (249., "85"), (337., "56"), (416., "(70-105)")],
            &[(43., "Ferritin"), (249., "42"), (337., "ng/mL")],
        ],
        true,
    );
    assert_eq!(ext.results().len(), 1);
    assert_eq!(ext.results()[0].1.text("name"), "Ferritin");
    assert_eq!(ext.no_table_pages, [1]);
}

#[test]
fn sparse_rows_do_not_use_a_second_number_as_a_unit() {
    let ext = run(
        &[
            &[(30., "HGB"), (310., "131"), (421., "110-150"), (520., "g/L")],
            &[(30., "PLT"), (314., "220"), (424., "150-450"), (520., "10^9/L")],
            &[(30., "MCV"), (310., "88"), (520., "56")],
        ],
        true,
    );
    let results = ext.results();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].1.text("name"), "HGB");
    assert_eq!(results[1].1.text("unit"), "10^9/L");
}

#[test]
fn range_repair_does_not_turn_a_number_into_a_unit() {
    let ext = run(
        &[
            &[
                (30., "Parameter"),
                (240., "Result"),
                (330., "Unit"),
                (430., "Reference"),
                (480., "range"),
            ],
            &[(35., "Glucose"), (251., "83"), (330., "56"), (365., "(70-105)")],
        ],
        true,
    );
    let results = ext.results();
    assert_eq!(results.len(), 1);
    let r = results[0].1;
    assert_eq!(
        [r.text("value"), r.text("unit"), r.text("ref_range")],
        ["83", "56 (70-105)", ""]
    );
}

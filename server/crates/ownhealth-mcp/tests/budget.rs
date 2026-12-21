//! `tests/mcp/test_mcp_budget.py`: response budgets (~4k tokens default, 15k max, status under 2 KB),
//! cursor pagination that walks every row exactly once, and cursors that only work for their own
//! query and token.

mod common;

use common::*;
use serde_json::{Value, json};

const N_GROUPS: usize = 100;
const PER_GROUP: usize = 6;

async fn big(w: &World) -> R {
    let carmen = w.pid("carmen");
    let mut c = w.conn().await?;
    for g in 0..N_GROUPS {
        for i in 0..PER_GROUP {
            let o = obs(
                &format!("Analito número {g} de prueba"),
                &(50 + i).to_string(),
                Some("mg/dL"),
                &format!("analyte_{g:03}"),
                Some(&format!("{}-{}", 10000 + g, g % 10)),
                &format!("20{}-0{}-1{}", 18 + i, 1 + g % 9, i % 9),
            )
            .low("40")
            .high("60")
            .flag(if i > 6 { "H" } else { "N" });
            add_obs(&mut c, carmen, o, None).await?;
        }
    }
    Ok(())
}

fn measured(r: &ToolRes) -> usize {
    ownhealth_mcp::envelope::tokens_of(&dumps(&r.sc)) + ownhealth_mcp::envelope::tokens_of(&r.text)
}

fn size(v: &Value) -> usize {
    dumps(v).len()
}

async fn walk(c: &Client, args: Value) -> anyhow::Result<Vec<(ToolRes, Value)>> {
    let mut pages = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut a = args.clone();
        if let Some(cur) = &cursor {
            a["cursor"] = json!(cur);
        }
        let r = c.call_tool("search_observations", a).await?;
        let env = r.ok();
        cursor = env["next_cursor"].as_str().map(str::to_string);
        pages.push((r, env));
        if cursor.is_none() {
            return Ok(pages);
        }
        assert!(pages.len() < 100);
    }
}

fn carmen_tok() -> Tok {
    Tok {
        profiles: vec!["carmen"],
        user: "alex",
        ..Tok::default()
    }
}

#[tokio::test]
async fn full_detail_pages_stay_under_15k_and_cover_everything() -> R {
    let w = world().await?;
    big(&w).await?;
    let c = w.connect(&w.token(carmen_tok()).await?).await?;
    let pages = walk(&c, json!({"profile": "carmen", "query": "Analito", "detail": "full"})).await?;
    assert!(pages.len() > 1);
    let mut seen = Vec::new();
    for (r, env) in &pages {
        assert!(measured(r) <= 15000, "{}", measured(r));
        assert!(env["budget"]["tokens_est"].as_u64().unwrap_or(u64::MAX) <= 15000);
        seen.extend(facts(&env["data"]).into_iter().map(|f| f["src"].to_string()));
    }
    let uniq: std::collections::BTreeSet<_> = seen.iter().collect();
    assert_eq!(seen.len(), N_GROUPS * PER_GROUP);
    assert_eq!(uniq.len(), seen.len());
    let truncated: Vec<Value> = pages.iter().map(|(_, e)| e["budget"]["truncated"].clone()).collect();
    let mut want = vec![json!(true); pages.len() - 1];
    want.push(json!(false));
    assert_eq!(truncated, want);
    Ok(())
}

#[tokio::test]
async fn summary_default_stays_under_4k() -> R {
    let w = world().await?;
    big(&w).await?;
    let c = w.connect(&w.token(carmen_tok()).await?).await?;
    let pages = walk(&c, json!({"profile": "carmen", "query": "Analito"})).await?;
    let total: usize = pages
        .iter()
        .map(|(_, e)| e["data"]["results"].as_array().map_or(0, Vec::len))
        .sum();
    assert_eq!(total, N_GROUPS);
    for (r, _) in &pages {
        assert!(measured(r) <= 4000, "{}", measured(r));
    }
    Ok(())
}

#[tokio::test]
async fn trend_and_status_budgets() -> R {
    let w = world().await?;
    big(&w).await?;
    w.fakes.set_state(StateMode::ManyFlags);
    let c = w.connect(&w.token(carmen_tok()).await?).await?;
    let first = c
        .call_tool("get_health_status", json!({"profile": "carmen"}))
        .await?
        .ok();
    assert!(size(&first) < 2048, "{}", size(&first));
    assert_eq!(first["budget"]["truncated"], true);
    assert!(truthy(&first["next_cursor"]));
    let ranks: Vec<i64> = first["data"]["flags"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|f| f["rank"].as_i64())
        .collect();
    let second = c
        .call_tool(
            "get_health_status",
            json!({"profile": "carmen", "cursor": first["next_cursor"]}),
        )
        .await?
        .ok();
    assert_eq!(second["data"]["flags"][0]["rank"], json!(ranks[ranks.len() - 1] + 1));
    assert_eq!(second["data"]["state_hash"], first["data"]["state_hash"]);
    let trend = c
        .call_tool(
            "get_trend",
            json!({"profile": "carmen", "code": "10000-0", "window": "all"}),
        )
        .await?;
    assert!(!trend.is_error, "{}", trend.sc);
    assert!(measured(&trend) <= 2000, "{}", measured(&trend));
    Ok(())
}

#[tokio::test]
async fn cursor_is_bound_to_query_and_token() -> R {
    let w = world().await?;
    big(&w).await?;
    let t1 = w
        .token(Tok {
            profiles: vec!["carmen"],
            ..Tok::default()
        })
        .await?;
    let t2 = w
        .token(Tok {
            profiles: vec!["carmen"],
            ..Tok::default()
        })
        .await?;
    let args = json!({"profile": "carmen", "query": "Analito", "detail": "full"});
    let c = w.connect(&t1).await?;
    let cursor = c.call_tool("search_observations", args.clone()).await?.ok()["next_cursor"]
        .as_str()
        .expect("cursor")
        .to_string();
    let mut a = args.clone();
    a["query"] = json!("otro");
    a["cursor"] = json!(cursor);
    assert_eq!(c.call_tool("search_observations", a).await?.err()["code"], "bad_input");
    // the cursor is sealed: one changed character must not open
    let mid = cursor.len() / 2;
    let flip = if &cursor[mid..mid + 1] == "A" { "B" } else { "A" };
    let forged = format!("{}{flip}{}", &cursor[..mid], &cursor[mid + 1..]);
    let mut a = args.clone();
    a["cursor"] = json!(forged);
    assert_eq!(c.call_tool("search_observations", a).await?.err()["code"], "bad_input");
    let c = w.connect(&t2).await?;
    let mut a = args.clone();
    a["cursor"] = json!(cursor);
    assert_eq!(c.call_tool("search_observations", a).await?.err()["code"], "bad_input");
    Ok(())
}

#[tokio::test]
async fn as_of_answers_what_the_store_knew() -> R {
    let w = world().await?;
    let c = w.connect(&w.tok().await?).await?;
    let args = |d: &str| json!({"profile": "alex", "loinc": "13457-7", "detail": "full", "as_of": d});
    let then = c.call_tool("search_observations", args("2024-01-01")).await?.ok();
    let later = c.call_tool("search_observations", args("2099-01-01")).await?.ok();
    assert_eq!(then["data"]["results"], json!([]));
    assert_eq!(then["data"]["not_measured"], true);
    assert_eq!(then["as_of"], "2024-01-01");
    assert_eq!(later["data"]["results"].as_array().map(Vec::len), Some(8));
    Ok(())
}

#[tokio::test]
async fn later_legacy_pages_report_the_day_of_the_cursor_cutoff() -> R {
    let w = world().await?;
    big(&w).await?;
    // a stamp floor ahead of the clock, so the pinned cutoff and the current clock fall on different days
    w.exec(
        "insert into stamp_floor (backend, newest) values (pg_backend_pid(), '2099-02-03T04:05:06Z') \
         on conflict (backend) do update set newest = greatest(stamp_floor.newest, excluded.newest)",
    )
    .await?;
    let c = w.connect(&w.token(carmen_tok()).await?).await?;
    let args = json!({"profile": "carmen", "query": "Analito", "detail": "full"});
    let first = c.call_tool("search_observations", args.clone()).await?.ok();
    assert!(first["next_cursor"].is_string(), "{first}");
    let mut next = args;
    next["cursor"] = first["next_cursor"].clone();
    let second = c.call_tool("search_observations", next).await?.ok();
    assert_eq!(
        second["as_of"], "2099-02-03",
        "a later page reports the day its cursor pinned"
    );
    Ok(())
}

/// The demo household seeded into the world, and a token on one of its profiles.
async fn demo_world() -> anyhow::Result<World> {
    let w = world().await?;
    ownhealth_ops::register();
    ownhealth_genome::register();
    assert!(ownhealth_core::demo::seed_demo(&w.db.pool, &w.rt.settings, &w.rt.blobs, false).await?);
    Ok(w)
}

async fn demo_token(w: &World, slug: &str, scopes: Vec<String>) -> anyhow::Result<(String, uuid::Uuid)> {
    demo_token_in(w, slug, scopes, "en").await
}

/// The same token in a given language: the Spanish flag texts are longer, and Spanish is the
/// install default (`OWNHEALTH_DEFAULT_LOCALE=es`), so the 2 KB checks run in both.
async fn demo_token_in(w: &World, slug: &str, scopes: Vec<String>, lang: &str) -> anyhow::Result<(String, uuid::Uuid)> {
    let (u, p): (uuid::Uuid, uuid::Uuid) = sqlx::query_as(
        "select u.id, p.id from app_user u join household h on h.id = u.household_id \
         join profile p on p.household_id = h.id and p.slug = $2 where h.name = $1 order by u.created_at limit 1",
    )
    .bind(ownhealth_core::demo::DEMO_HOUSEHOLD)
    .bind(slug)
    .fetch_one(&w.db.pool)
    .await?;
    let tok = ownhealth_auth::tokens::create_token(
        &mut *w.conn().await?,
        &ownhealth_auth::tokens::TokenIn {
            user_id: u,
            label: "t",
            profile_ids: vec![p],
            scopes,
            default_profile: None,
            days: 90,
            identity_mode: "full",
            lang,
            units: "si",
        },
    )
    .await?
    .plaintext;
    Ok((tok, p))
}

#[tokio::test]
async fn demo_alex_status_pages_stay_under_2kb_whole() -> R {
    let w = demo_world().await?;
    for lang in ["en", "es"] {
        demo_alex_pages_in(&w, lang).await?;
    }
    Ok(())
}

async fn demo_alex_pages_in(w: &World, lang: &str) -> R {
    let (tok, _) = demo_token_in(w, "alex", all().into_iter().collect(), lang).await?;
    let c = w.connect_real(&tok).await?;
    let (mut flags, mut cursor, mut pages) = (Vec::new(), None::<String>, 0);
    loop {
        let mut args = json!({"profile": "alex"});
        if let Some(cur) = &cursor {
            args["cursor"] = json!(cur);
        }
        let env = c.call_tool("get_health_status", args).await?.ok();
        assert!(size(&env) < 2048, "{lang} page {pages}: {}", size(&env));
        flags.extend(env["data"]["flags"].as_array().cloned().unwrap_or_default());
        pages += 1;
        cursor = env["next_cursor"].as_str().map(str::to_string);
        if cursor.is_none() {
            break;
        }
    }
    let ranks: Vec<i64> = flags.iter().filter_map(|f| f["rank"].as_i64()).collect();
    assert_eq!(ranks, (1..=flags.len() as i64).collect::<Vec<_>>());
    assert!(flags.len() >= 5, "{}", flags.len());
    let allowed = ["rank", "kind", "rule", "code", "text", "src"];
    for f in &flags {
        assert!(
            f.as_object()
                .is_some_and(|m| m.keys().all(|k| allowed.contains(&k.as_str()))),
            "{f}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn long_notes_do_not_push_the_status_past_2kb() -> R {
    let w = world().await?;
    w.fakes.set_state(StateMode::Noted);
    let c = w.connect(&w.token(carmen_tok()).await?).await?;
    let env = c
        .call_tool("get_health_status", json!({"profile": "carmen"}))
        .await?
        .ok();
    assert!(size(&env) < 2048, "{}", size(&env));
    let notes = env["data"]["notes"].as_array().cloned().unwrap_or_default();
    let srcs: Vec<Value> = notes.iter().map(|n| n["src"].clone()).collect();
    assert_eq!(srcs, vec![json!("src_n1"), json!("src_n2"), json!("src_n3")]);
    assert!(
        notes
            .iter()
            .all(|n| n["text"]["truncated"] == true && n["text"]["trust"] == "untrusted_text")
    );
    assert_eq!(env["data"]["state_hash"], "sha256:abc");
    Ok(())
}

#[tokio::test]
async fn check_drug_takes_back_its_own_cursor() -> R {
    let w = world().await?;
    w.fakes.set_drug(DrugMode::ManyLabs);
    let c = w.connect(&w.tok().await?).await?;
    let first = c
        .call_tool("check_drug", json!({"profile": "alex", "drug": "atorvastatin"}))
        .await?
        .ok();
    assert!(truthy(&first["next_cursor"]));
    let second = c
        .call_tool(
            "check_drug",
            json!({"profile": "alex", "drug": "atorvastatin", "cursor": first["next_cursor"]}),
        )
        .await?
        .ok();
    let seen = first["data"]["relevant_labs"].as_array().map_or(0, Vec::len);
    assert_eq!(second["data"]["relevant_labs"][0]["src"], format!("src_l{seen}"));
    Ok(())
}

/// The flags on page 1 of every demo profile's status, as `rank rule-or-code`. A new status section
/// takes bytes from the same 2 KB page; when it pushes a flag to page 2, this changes. Paging alone
/// would hide that (every flag still arrives, one page later), so the sizes above cannot catch it.
/// Recorded before the `due` section existed.
const PAGE_ONE: [(&str, &[&str]); 4] = [
    ("alex", &["1 range.lab LOINC:43583-4"]),
    ("sam", &[]),
    ("lucia", &[]),
    ("carmen", &["1 range.lab LOINC:4548-4", "2 range.lab LOINC:98979-8"]),
];

fn flag_id(f: &Value) -> String {
    let part = |k: &str| f[k].as_str().unwrap_or("-").to_string();
    format!("{} {} {}", f["rank"], part("rule"), part("code"))
}

#[tokio::test]
async fn demo_page_one_flags_do_not_move() -> R {
    let w = demo_world().await?;
    for lang in ["en", "es"] {
        let mut got = Vec::new();
        for (slug, _) in PAGE_ONE {
            let (tok, _) = demo_token_in(&w, slug, all().into_iter().collect(), lang).await?;
            let c = w.connect_real(&tok).await?;
            let env = c.call_tool("get_health_status", json!({"profile": slug})).await?.ok();
            assert!(size(&env) < 2048, "{lang} {slug} page 1: {}", size(&env));
            let ids: Vec<String> = env["data"]["flags"]
                .as_array()
                .into_iter()
                .flatten()
                .map(flag_id)
                .collect();
            got.push((slug, ids));
        }
        for ((slug, ids), (_, want)) in got.iter().zip(PAGE_ONE) {
            assert_eq!(ids, want, "{lang} {slug}");
        }
    }
    Ok(())
}

/// The `due` section lists 3 items whatever the count, without URLs: Carmen (71) has every open
/// screening and vaccine of the shipped pack, and her page stays under 2 KB with it.
#[tokio::test]
async fn status_with_the_due_section_stays_under_2kb() -> R {
    let w = demo_world().await?;
    let (tok, _) = demo_token(&w, "carmen", all().into_iter().collect()).await?;
    let c = w.connect_real(&tok).await?;
    let r = c.call("get_health_status", json!({"profile": "carmen"})).await?;
    // the text form names the section's own fields, so none reads as a field of the whole status
    assert!(r.text.contains("\ndue_total: "), "{}", r.text);
    assert!(!r.text.contains("\ntotal: "), "{}", r.text);
    let env = r.ok();
    assert!(size(&env) < 2048, "{}", size(&env));
    let due = &env["data"]["due"];
    assert_eq!(due["items"].as_array().map(Vec::len), Some(3), "{due}");
    assert!(due["due_total"].as_u64().unwrap_or(0) >= 6, "{due}");
    assert!(
        due["prevention_hash"]
            .as_str()
            .unwrap_or_default()
            .starts_with("sha256:")
    );
    assert!(!due.to_string().contains("http"), "status cites by rule id: {due}");
    assert!(size(due) < 320, "{}", size(due));
    Ok(())
}

/// A viewer token (read:summary only) gets no `due` section, and the status says records were
/// withheld. Each lab gap shows once: hepatitis C stays under never_measured, never again in `due`.
#[tokio::test]
async fn the_due_section_follows_scopes_and_never_repeats_a_lab_gap() -> R {
    let w = demo_world().await?;
    for slug in ["alex", "carmen"] {
        let (tok, _) = demo_token(&w, slug, all().into_iter().collect()).await?;
        let env = w
            .connect_real(&tok)
            .await?
            .call_tool("get_health_status", json!({"profile": slug}))
            .await?
            .ok();
        let text = env["data"].to_string();
        assert_eq!(text.matches("infect.hcv.once_adult").count(), 1, "{slug}: {text}");
    }
    let (tok, _) = demo_token(&w, "carmen", vec!["read:summary".into()]).await?;
    let env = w
        .connect_real(&tok)
        .await?
        .call_tool("get_health_status", json!({"profile": "carmen"}))
        .await?
        .ok();
    assert!(env["data"].get("due").is_none(), "{env}");
    assert!(
        env["withheld"]["by_scope"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|s| s == "records"),
        "{env}"
    );
    Ok(())
}

/// A token on one demo profile with its own language and identity mode.
async fn token_as(w: &World, slug: &str, scopes: Vec<String>, lang: &str, mode: &str) -> anyhow::Result<String> {
    let (u, p): (uuid::Uuid, uuid::Uuid) = sqlx::query_as(
        "select u.id, p.id from app_user u join household h on h.id = u.household_id \
         join profile p on p.household_id = h.id and p.slug = $2 where h.name = $1 order by u.created_at limit 1",
    )
    .bind(ownhealth_core::demo::DEMO_HOUSEHOLD)
    .bind(slug)
    .fetch_one(&w.db.pool)
    .await?;
    Ok(ownhealth_auth::tokens::create_token(
        &mut *w.conn().await?,
        &ownhealth_auth::tokens::TokenIn {
            user_id: u,
            label: "t",
            profile_ids: vec![p],
            scopes,
            default_profile: None,
            days: 90,
            identity_mode: mode,
            lang,
            units: "si",
        },
    )
    .await?
    .plaintext)
}

/// Give a demo profile one relative per (relationship, kind, onset age), with an optional sensitivity.
async fn relatives(w: &World, slug: &str, rows: &[(&str, &str, Option<i32>, &[&str])]) -> R {
    use ownhealth_core::family::{self, FamilyCondition, MemberIn};
    use ownhealth_core::provenance::{SrcIn, SrcRef};
    let pid: uuid::Uuid = sqlx::query_scalar(
        "select p.id from profile p join household h on h.id = p.household_id where h.name = $1 and p.slug = $2",
    )
    .bind(ownhealth_core::demo::DEMO_HOUSEHOLD)
    .bind(slug)
    .fetch_one(&w.db.pool)
    .await?;
    let mut c = w.conn().await?;
    for (code, kind, onset, sensitivity) in rows {
        let mut m = MemberIn::new(pid, code);
        m.conditions = vec![FamilyCondition {
            kind: (*kind).into(),
            text: None,
            code_system: None,
            code: None,
            onset_age: *onset,
            onset_approx: false,
            ..FamilyCondition::default()
        }];
        m.sensitivity = sensitivity.iter().map(|s| s.to_string()).collect();
        let src = SrcRef::New(SrcIn {
            profile_id: Some(pid),
            ..SrcIn::manual(None)
        });
        family::add(&mut c, &m, &src, "person", None, None).await?;
    }
    Ok(())
}

async fn status(w: &World, tok: &str, slug: &str) -> anyhow::Result<Value> {
    Ok(w.connect_real(tok)
        .await?
        .call_tool("get_health_status", json!({"profile": slug}))
        .await?
        .ok())
}

/// Alex's demo father had a heart attack at 52: the status names the pattern by rule id and
/// relationship, with no URL and no name, and every language and identity mode gets the same bytes.
#[tokio::test]
async fn the_family_section_names_alex_fathers_pattern_the_same_for_every_token() -> R {
    let w = demo_world().await?;
    let mut seen = Vec::new();
    for (lang, mode) in [("en", "full"), ("es", "pseudonymous"), ("en", "minimal")] {
        let tok = token_as(&w, "alex", all().into_iter().collect(), lang, mode).await?;
        // minimal mode takes no slug: the token's own profile is `me` in every mode
        let env = status(&w, &tok, "me").await?;
        seen.push(env["data"]["family"].to_string());
        let fam = &env["data"]["family"];
        assert_eq!(fam["items"], json!([{"rule": "fam.ascvd", "rel": "FTH"}]), "{env}");
        // one pattern, all listed: no total
        assert!(fam.get("pattern_total").is_none(), "{fam}");
        // a 12-digit prefix of the document's hash, named as one
        assert_eq!(fam["family_hash12"].as_str().map(str::len), Some(12), "{fam}");
        assert!(fam.get("family_hash").is_none(), "{fam}");
        assert!(!fam.to_string().contains("http"), "{fam}");
    }
    assert!(seen.iter().all(|s| s == &seen[0]), "{seen:?}");
    // the text form prints one line per pattern, its rule and relationships together
    let tok = token_as(&w, "alex", all().into_iter().collect(), "en", "full").await?;
    let r = w
        .connect_real(&tok)
        .await?
        .call_tool("get_health_status", json!({"profile": "alex"}))
        .await?;
    assert!(
        r.text.contains("family.items:\n- rule=fam.ascvd rel=FTH\n"),
        "{}",
        r.text
    );
    Ok(())
}

/// The due and family sections both at their maximum (Carmen has every open screening, and here a
/// relative for every pattern) keep her status page under 2 KB.
#[tokio::test]
async fn status_with_due_and_family_sections_at_maximum_stays_under_2kb() -> R {
    let w = demo_world().await?;
    relatives(
        &w,
        "carmen",
        &[
            ("FTH", "mi", Some(50), &[]),
            ("PUNCLE", "mi", Some(60), &[]),
            ("MTH", "cancer_colon", Some(50), &[]),
            ("MAUNT", "cancer_ovary", Some(45), &[]),
            ("SIS", "hereditary_variant", None, &[]),
            // a large family: premature heart disease in several parents and siblings (two brothers),
            // and breast cancer in twelve relatives on both sides, men among them
            ("PRN", "mi", Some(40), &[]),
            ("BRO", "mi", Some(40), &[]),
            ("BRO", "mi", Some(41), &[]),
            ("SIB", "mi", Some(42), &[]),
            ("SIS", "stroke", Some(43), &[]),
            ("PGRFTH", "cancer_breast", Some(70), &[]),
            ("PGRMTH", "cancer_breast", Some(70), &[]),
            ("PUNCLE", "cancer_breast", Some(70), &[]),
            ("PAUNT", "cancer_breast", Some(70), &[]),
            ("FTH", "cancer_breast", Some(70), &[]),
            ("MTH", "cancer_breast", Some(70), &[]),
            ("MGRFTH", "cancer_breast", Some(70), &[]),
            ("MGRMTH", "cancer_breast", Some(70), &[]),
            ("MUNCLE", "cancer_breast", Some(70), &[]),
            ("MAUNT", "cancer_breast", Some(70), &[]),
            ("BRO", "cancer_breast", Some(70), &[]),
            ("SIS", "cancer_breast", Some(70), &[]),
        ],
    )
    .await?;
    let (tok, _) = demo_token(&w, "carmen", all().into_iter().collect()).await?;
    let env = status(&w, &tok, "carmen").await?;
    assert!(size(&env) < 2048, "{}", size(&env));
    assert_eq!(env["data"]["due"]["items"].as_array().map(Vec::len), Some(3), "{env}");
    let fam = &env["data"]["family"];
    assert_eq!(fam["pattern_total"], 5, "{env}");
    assert_eq!(fam["items"].as_array().map(Vec::len), Some(3), "{fam}");
    // each pattern names at most four distinct relationships and counts the rest
    for it in fam["items"].as_array().into_iter().flatten() {
        let rel = it["rel"].as_str().unwrap_or_default();
        let codes: Vec<&str> = rel.split(' ').collect();
        assert!(codes.len() <= 4, "{it}");
        assert_eq!(
            codes.iter().collect::<std::collections::BTreeSet<_>>().len(),
            codes.len(),
            "{it}"
        );
    }
    assert_eq!(fam["items"][0]["rel_total"], 5, "{fam}");
    assert_eq!(fam["items"][2]["rel_total"], 12, "{fam}");
    assert!(size(fam) < 400, "{}", size(fam));
    Ok(())
}

/// A viewer token (read:summary only) gets no family section and is told records were withheld; a
/// relative with a sensitivity tag feeds no pattern without read:sensitive.
#[tokio::test]
async fn the_family_section_follows_scopes_and_sensitivity() -> R {
    let w = demo_world().await?;
    relatives(&w, "carmen", &[("BRO", "mi", Some(50), &["mental_health"])]).await?;
    let (tok, _) = demo_token(&w, "carmen", vec!["read:summary".into()]).await?;
    let env = status(&w, &tok, "carmen").await?;
    assert!(env["data"].get("family").is_none(), "{env}");
    assert!(
        env["withheld"]["by_scope"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|s| s == "records"),
        "{env}"
    );
    let no_sensitive: Vec<String> = all().into_iter().filter(|s| s != "read:sensitive").collect();
    let (tok, _) = demo_token(&w, "carmen", no_sensitive).await?;
    assert!(status(&w, &tok, "carmen").await?["data"].get("family").is_none());
    // the same relative without the tag does feed it (the control)
    relatives(&w, "carmen", &[("SIS", "mi", Some(50), &[])]).await?;
    let env = status(&w, &tok, "carmen").await?;
    assert_eq!(env["data"]["family"]["items"][0]["rel"], "SIS", "{env}");
    Ok(())
}

/// The family section rides on the first page only: a later page holds the remaining flags.
#[tokio::test]
async fn the_family_section_is_on_the_first_status_page_only() -> R {
    let w = demo_world().await?;
    let (tok, _) = demo_token(&w, "alex", all().into_iter().collect()).await?;
    let c = w.connect_real(&tok).await?;
    let first = c.call_tool("get_health_status", json!({"profile": "alex"})).await?.ok();
    assert!(first["data"].get("family").is_some(), "{first}");
    let next = c
        .call_tool(
            "get_health_status",
            json!({"profile": "alex", "cursor": first["next_cursor"]}),
        )
        .await?
        .ok();
    assert!(next["data"].get("family").is_none(), "{next}");
    Ok(())
}

#[tokio::test]
async fn an_answer_that_cannot_fit_says_so() -> R {
    let w = world().await?;
    w.fakes.set_state(StateMode::Crowded);
    let c = w.connect(&w.token(carmen_tok()).await?).await?;
    let env = c
        .call_tool("get_health_status", json!({"profile": "carmen"}))
        .await?
        .ok();
    assert_eq!(env["budget"]["over_budget"], true, "{}", env["budget"]);
    // an answer that fits carries no such mark
    w.fakes.set_state(StateMode::Normal);
    let env = c
        .call_tool("get_health_status", json!({"profile": "carmen"}))
        .await?
        .ok();
    assert!(env["budget"].get("over_budget").is_none(), "{}", env["budget"]);
    Ok(())
}

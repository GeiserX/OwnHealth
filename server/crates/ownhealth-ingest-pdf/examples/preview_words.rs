//! Replay the word layers from GET /api/documents/{id}/pages/{n}/words, in page order.
//! Each input line is one JSON array of page responses for one document. The output
//! contains private health data. Run locally, with a private output path. No DB writes.
use anyhow::{Result, ensure};
use ownhealth_ingest_pdf::{
    extract::extract_model,
    textlayer::{PWord, PageModel, PdfModel},
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::io::{self, BufRead};

#[derive(Deserialize)]
struct Word {
    text: String,
    bbox: [f64; 4],
    bold: bool,
    hidden: Option<String>,
}

#[derive(Deserialize)]
struct Page {
    page_no: i32,
    width_pt: f64,
    height_pt: f64,
    flags: Map<String, Value>,
    words: Vec<Word>,
}

fn preview(input: Vec<Page>) -> Result<Value> {
    let mut pages = Vec::new();
    for p in input {
        ensure!(
            p.page_no as usize == pages.len() + 1,
            "expected consecutive pages starting at 1"
        );
        let words = p
            .words
            .into_iter()
            .map(|w| {
                let [x, y, right, bottom] = w.bbox;
                PWord {
                    bold: w.bold,
                    hidden: w.hidden,
                    ..PWord::new(&w.text, x, y, right, bottom)
                }
            })
            .collect::<Vec<_>>();
        pages.push(PageModel {
            page_no: p.page_no,
            width: p.width_pt,
            height: p.height_pt,
            text_layer_ok: !words.is_empty(),
            words,
            flags: p.flags,
        });
    }
    let ext = extract_model(PdfModel {
        pages,
        metadata: vec![],
        annotations: vec![],
        flags: Map::new(),
    })?;
    let results: Vec<_> = ext
        .results()
        .into_iter()
        .map(|(spec, r)| {
            json!({
                "page":r.page_no, "bbox":r.bbox(), "cells":r.cells.as_dict(), "notes":r.notes,
                "confidence":r.conf(spec.prior)
            })
        })
        .collect();
    Ok(json!({
        "doc_type":ext.cls.doc_type, "language":ext.cls.language,
        "birth_date":ext.cls.birth_date, "collected":ext.cls.collected_at,
        "reported":ext.cls.reported_at, "rows":results, "pending":ext.pending_pages,
        "no_table":ext.no_table_pages
    }))
}

fn main() -> Result<()> {
    for line in io::stdin().lock().lines() {
        let input = serde_json::from_str(&line?)?;
        println!("{}", preview(input)?);
    }
    Ok(())
}

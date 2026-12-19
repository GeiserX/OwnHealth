//! Words from a document's stored text layer, with page coordinates.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Result;
use crate::blobs::{BlobOwner, BlobStore};

/// One word of a page's stored text layer. bbox is `[x0, top, x1, bottom]` in PDF points, origin
/// top-left. `hidden` marks a word not proven visible: white_on_white | tiny | outside_page |
/// invisible | clipped is hidden text, never read as a value; uncertain_text_visibility is a word
/// whose visibility was not established, which may help find rows but grounds nothing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Word {
    pub text: String,
    pub bbox: [f64; 4],
    #[serde(default)]
    pub font: String,
    #[serde(default)]
    pub size: f64,
    #[serde(default)]
    pub bold: bool,
    #[serde(default)]
    pub hidden: Option<String>,
}

pub fn word_from(w: &Value) -> Option<Word> {
    let f = |k: &str| w.get(k).and_then(Value::as_f64);
    Some(Word {
        text: w.get("text")?.as_str()?.to_string(),
        bbox: [f("x0")?, f("top")?, f("x1")?, f("bottom")?],
        font: w.get("font").and_then(Value::as_str).unwrap_or("").to_string(),
        size: f("size").unwrap_or(0.0),
        bold: w.get("bold").and_then(Value::as_bool).unwrap_or(false),
        hidden: w.get("hidden").and_then(Value::as_str).map(String::from),
    })
}

/// Read the word layer stored for an already-authorized document page.
pub fn read_words(blobs: &BlobStore, owner: BlobOwner, hash: &[u8]) -> Result<Vec<Word>> {
    let layer: Value = serde_json::from_slice(&blobs.get_bytes(owner, &hex::encode(hash))?)?;
    Ok(layer
        .get("words")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(word_from)
        .collect())
}

/// Words grouped into lines (top to bottom, then left to right): `(text, union bbox)`.
pub fn lines(words: &[Word]) -> Vec<(String, [f64; 4])> {
    let mut ws: Vec<&Word> = words.iter().collect();
    ws.sort_by(|a, b| a.bbox[1].total_cmp(&b.bbox[1]).then(a.bbox[0].total_cmp(&b.bbox[0])));
    let mut out: Vec<(Vec<&Word>, [f64; 4])> = Vec::new();
    for w in ws {
        let h = (w.bbox[3] - w.bbox[1]).max(0.1);
        let joined = out.iter_mut().rev().take(3).find(|(_, b)| {
            let overlap = w.bbox[3].min(b[3]) - w.bbox[1].max(b[1]);
            overlap > 0.5 * h.min((b[3] - b[1]).max(0.1))
        });
        match joined {
            Some((line, b)) => {
                line.push(w);
                *b = [
                    b[0].min(w.bbox[0]),
                    b[1].min(w.bbox[1]),
                    b[2].max(w.bbox[2]),
                    b[3].max(w.bbox[3]),
                ];
            }
            None => out.push((vec![w], w.bbox)),
        }
    }
    out.sort_by(|a, b| a.1[1].total_cmp(&b.1[1]).then(a.1[0].total_cmp(&b.1[0])));
    out.into_iter()
        .map(|(mut line, b)| {
            line.sort_by(|a, b| a.bbox[0].total_cmp(&b.bbox[0]));
            let text: Vec<&str> = line.iter().map(|w| w.text.as_str()).collect();
            (text.join(" "), b)
        })
        .collect()
}

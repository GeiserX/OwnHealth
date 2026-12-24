"""Take the #624 fix out (revert) or put its first version back (source). Tests stay as they are."""
import sys

NOTES = "crates/ownhealth-core/src/notes.rs"
EXPORT = "crates/ownhealth-ops/src/export/withheld.rs"
ROUTE = "crates/ownhealth-api/src/routes/private_records.rs"
EDITS = {
    "revert": [
        (NOTES, "    let newest = newest_sources(&mut *conn, attached).await?;\n    let asked: HashSet",
         "    if attached.len() < usize::MAX {\n        return Ok(attached.iter().map(|src| (*src).to_owned()).collect());\n    }\n"
         "    let newest = newest_sources(&mut *conn, attached).await?;\n    let asked: HashSet"),
        (NOTES, "if SINGLETON_KINDS.contains(&input.kind.as_str()) && attachment(", "if input.kind.is_empty() && attachment("),
        (EXPORT, ".chain(&noted)", ""),
    ],
    "source": [
        (ROUTE, "self.check(conn, ids, purpose, true)", "self.check(conn, ids, purpose, false)"),
        (NOTES, "(Some(withheld), _) => !withheld,", "(Some(_), _) => true,"),
        (EXPORT, 'if table != "note" {', "if !table.is_empty() {"),
    ],
}
for path, old, new in EDITS[sys.argv[1]]:
    text = open(path).read()
    assert text.count(old) == 1, (path, old, text.count(old))
    open(path, "w").write(text.replace(old, new))

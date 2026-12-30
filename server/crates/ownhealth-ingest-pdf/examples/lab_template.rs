//! Build a lab template contribution from a field definition. No real report is ever read.
//!
//!     cargo run -p ownhealth-ingest-pdf --example lab_template -- DEFINITION.yaml OUTDIR
//!
//! writes OUTDIR/template.yaml, sample.pdf, expected.json and bundle.json (the list of the files).
//! CONTRIBUTING.md, "How to add a lab template", has the steps.
#[path = "../tests/support/mod.rs"]
mod support;

#[path = "../tests/support/lab_template.rs"]
mod lab_template;

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (definition, out) = lab_template::arguments(&args)?;
    let bundle = lab_template::build(&lab_template::read_definition(&definition)?)?;
    lab_template::write(&bundle, &out)?;
    for (name, _) in &bundle.files {
        println!("{}", out.join(name).display());
    }
    Ok(())
}

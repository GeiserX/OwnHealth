# Genome data in OwnHealth

Genome findings come from [OwnGenome](https://github.com/GeiserX/OwnGenome), our sibling project in the Own* family. It runs a whole-genome or chip analysis on your own hardware and writes the results to files. OwnHealth ingests its `genome-facts.json` and serves it next to your labs and medications. If you have a genome or a chip file and no findings yet, run OwnGenome first.

If you do not have whole-genome sequencing data yet, **[Dante Labs](https://dantelabs.com?via=owngenome)** provides 30x WGS kits (FASTQ, BAM and VCF) that work directly with OwnGenome — **10% off** with code `OWNGENOME` or `SERGIO`.

<sub>Some links above may be affiliate links — if you use them, the author may earn a small commission at no extra cost to you, which helps keep OwnHealth maintained.</sub>

Status: design, pre-alpha. This page says how genome data enters OwnHealth, how it is stored, what the web page and the MCP server return, and what we will not do. Phases follow the [roadmap](https://github.com/GeiserX/OwnHealth/blob/main/docs/ROADMAP.md): v0.1 (facts ingest, VCF lookups, `check_drug` with PGx, current medications and labs), v0.3 (chip input, ClinVar diff, `check_drug` widened, CPIC/PharmCAT staleness, family view), v1.0 (per-profile keys), v2 (relatedness QC across profiles, FHIR Genomics Reporting export), moonshots (Phenopackets).

## 1. Division of labour

OwnGenome computes. OwnHealth ingests and serves. OwnHealth never calls variants, never imputes, never runs PharmCAT, pypgx, T1K or pgsc_calc.

| | OwnGenome (GPL-3.0-or-later, separate process) | OwnHealth (AGPL-3.0-or-later) |
|---|---|---|
| Inputs | FASTQ, BAM, CRAM, VCF, gVCF, ORA, long reads; consumer chip files (new chip mode) | the files OwnGenome writes |
| Work | alignment, calling, ClinVar screen, CPSR, PharmCAT + pypgx + CYP2D6 consensus, HLA, PRS with ancestry, traits, Lp(a) KIV-2, couple and family steps, imputation for chips | schema validation, storage, consent, the genome page, 3 MCP tools, ClinVar weekly diff, phenoconversion against today's med list, family views, exports |
| Output | `genome-facts.json` (`ownhealth.genome-facts/v1`) + tabix-indexed VCF/gVCF | facts in Postgres, raw files as blobs, events, audit |
| Re-annotation | VEP, PCGR, HLA DB, PGS Catalog, PharmCAT and CPIC re-runs | detects staleness, shows what to re-run, ingests the new file |

The interface is files, not code. OwnGenome runs as its own process (its CLI or Nextflow), writes a results folder, and OwnHealth reads it. No OwnGenome code is linked or copied into OwnHealth. This keeps the two licences apart and lets OwnGenome stay useful without OwnHealth. Any other pipeline that writes a valid `ownhealth.genome-facts/v1` file can feed OwnHealth too.

```mermaid
flowchart LR
  subgraph OG[OwnGenome, separate process]
    R[reads / VCF / chip file] --> P[pipeline steps]
    P --> C[stable contract files<br/>summary.json, TSVs, VCFs]
    C --> F[new step: facts emitter]
  end
  F -->|genome-facts.json<br/>calls.vcf.gz + gVCF + .tbi| I[OwnHealth ingest<br/>validate, hash, store]
  I --> DB[(Postgres<br/>facts, coverage, events)]
  I --> B[(blobs/sha256<br/>VCF, gVCF, indexes)]
  DB --> UI[Genome page]
  DB --> MCP[MCP: get_genome_findings,<br/>lookup_variant, check_drug]
  B --> MCP
  CV[ClinVar weekly VCF] --> D[ClinVar diff job] --> DB
```

### What OwnGenome already produces (structure only)

OwnGenome 1.x keeps a CI-enforced output contract: `assets/output_contract.tsv` lists every result file with status `stable`, `experimental` or `internal`, and `docs/output-contract.md` says what counts as a break. The parts the facts step reads:

| Area | Files under `<sample>/` | Contract status |
|---|---|---|
| Run summary | `summary.json` (schema `tests/schema/summary.schema.json`): `run`, `databases` (ClinVar release, HLA DB), sections with `state`, `not_run`, `not_assessed` (list of strings) | stable |
| ClinVar screen | `clinvar/<s>_clinvar_hits.tsv` (`chrom,pos,ref,alt,genotype,clinvar_id,geneinfo,clnsig,clnrevstat`) | stable |
| Cancer predisposition | `cpsr/*.classification.tsv.gz` | stable |
| PGx | `pharmcat/<s>.report.json` and `.phenotype.json`; `cpic/<s>_phenotypes.tsv` (with optional `Phenoconverted_phenotype` when a `MEDICATIONS` list is given); `pypgx/`; `pgx_consensus/`; `cyrius/` | stable |
| HLA | `hla/<s>_hla_genotype.tsv` (T1K, 2-field) | stable |
| PRS | `prs/<s>_prs_summary.tsv` (`PGS_ID, Percentile, Matched_Pct, Ancestry_Group, Evaluated_In`, plus pgsc_calc ancestry-normalised outputs) | stable |
| Traits and APOE | `traits/<s>_traits.tsv`, genotype rules for multi-site haplotypes such as APOE | stable |
| Lp(a) | `lpa/<s>_lpa_kiv2.tsv` (KIV-2 copies with a 95% interval, plus rs10455872, rs3798220) | experimental |
| Couple and family | step 39 couple carrier screen, step 38 family analysis | experimental |
| Gene callability | `mosdepth/<s>_callability.bed.gz` over 1,572 hard genes | stable |
| Lookup semantics | `bin/genome_lookup.py`: gVCF reference blocks tell ref from not covered | tool |
| History | `history/<UTC>/` and `<s>_delta.json` from `bin/run_delta.py` | tool |
| Not reported on purpose | `docs/not-reported.md`: MTHFR as advice, diet panels, CYP1A2 heart risk, education PRS and others, each with PMIDs | doc |

What OwnGenome does not have yet, and must add for OwnHealth v0.1:

1. One normalised facts file with category, evidence level, confidence and call_state per finding (today each consumer would parse about 20 TSV layouts).
2. Stable variant keys on every finding: GA4GH VRS ID and ClinVar VariationID (today only the hits TSV has `clinvar_id`).
3. ACMG SF v3.3 tagging of findings in the 84 SF genes.
4. A structured coverage map replacing the `not_assessed` string list.
5. Sensitivity tags (APOE e4, SF cancer and cardiac genes, adult-onset).
6. A genotype fingerprint for identity checks.
7. Chip mode (v0.3): today chips follow a manual guide (`docs/chip-data-guide.md`); the new mode parses the vendor file, normalises to GRCh38 by dbSNP rsID position (the step 40 method), imputes locally, and emits the same facts file with capped confidence.

## 2. The contract: `ownhealth.genome-facts/v1`

OwnHealth owns the schema; it lives at `schemas/genome-facts.v1.json` in this repo. OwnGenome's facts step writes `<sample>/facts/<sample>_genome_facts.json`.

Versioning: within v1, producers may add optional fields and new `db_versions` keys. A removed or renamed field, a changed meaning or a new `category` value is v2. OwnHealth rejects a file whose `schema` string it does not know, with a visible error in the import log; nothing is half-imported.

### 2.1 Field rules

- `call_state` is required on every finding that rests on a genotype. Values: `ref`, `alt`, `no_call`, `not_on_array`, `not_covered`. Imputation is not a call_state; it is `genotype.imputed: true` with `r2`.
- `coverage[]` must list every gene of the fixed panels (ACMG SF v3.3, CPIC genes, the carrier gene list) and every hard gene the run could not read. The importer checks it against the versioned panel lists shipped with the schema and rejects a file that leaves out any panel gene, so an empty or partial map never passes. "No finding" in a gene marked `not_assessed` is never shown as negative.
- `id` is deterministic: `f_` followed by the first 16 hex characters of `sha256("v1|" + category + "|" + gene + "|" + key)`, where `key` is the VRS ID for a variant finding (a `monogenic_pathogenic`, `acmg_sf` or `carrier` fact, or a trait or risk marker that rests on one site; each variant it cites must carry `vrs_id`), the gene for a diplotype, the tested allele (`value.marker`, for example `HLA-B*58:01`) for an HLA finding, the PGS ID for a PRS and the rule name for a multi-site rule (APOE). A finding without a gene (a PRS) hashes `gene` as the empty string: `"v1|prs||PGS000018"`. The id holds no sample id, so two sources of one person (a 2019 chip and a 2025 genome) produce the same id for the same finding, and a re-run diffs by id. The importer recomputes every id (rule 5 below). An open reading frame gene has two spellings in use (`C9orf72` and `C9ORF72`), so two ids for one finding: OwnHealth accepts both and stores the finding under the id the capital spelling gives. A re-run, a second source and a withdrawal then meet the same id. A finding whose key the file does not name (a multi-site rule) keeps the id of its file.
- Free-text fields (`summary`, `evidence.native`, `confidence.basis`, `drug_guidance[].recommendation`, `limitations[]`) are capped at 2,000 characters, must not contain control characters, and are returned over MCP as `trust: untrusted_text`, because a facts file is an imported file like any PDF. A code (`hgvs_c`, `hgvs_p`, `gt`, `ref`, `alt`, `related_loinc[]`, the `id` of a coverage row, a release in `db_versions`, and the `drug`, `rxnorm`, `level` and `url` of a drug guidance) is returned bare only in the exact form of its field, and as `untrusted_text` otherwise; `assay.platform` and the producer's version are always `untrusted_text`. So are a database name or a key of `value` and `condition` that OwnHealth does not know: a new one needs no new version of the file, but an agent gets it as text until OwnHealth names it ([mcp.md section 5.4](mcp.md#54-get_genome_findings)).
- The file carries no person names. OwnHealth maps `subject.sample_id` to a profile at import.
- `subject.fingerprint` uses a defined marker panel (`ownhealth-fp-v1`, a fixed list of common SNPs shipped with the schema; its exact size is still to choose). One character per marker: `0`, `1`, `2` alternate-allele count, `.` no call. The string length must equal the panel size, and at least 90% of markers must be called.

### 2.2 JSON Schema sketch

```json
{
  "$schema": "https://json-schema.org/draft/2020-12/schema",
  "$id": "urn:ownhealth:schema:genome-facts:v1",
  "type": "object",
  "required": ["schema", "subject", "assay", "provenance", "files", "coverage", "facts"],
  "properties": {
    "schema": { "const": "ownhealth.genome-facts/v1" },
    "subject": { "type": "object", "required": ["sample_id", "declared_sex"], "properties": {
      "sample_id": { "type": "string", "maxLength": 64 },
      "declared_sex": { "enum": ["female", "male", "unknown"] },
      "inferred_karyotype": { "enum": ["XX", "XY", "X0", "XXY", "XYY", "unknown"] },
      "fingerprint": { "type": "object", "required": ["panel", "genotypes"], "properties": {
        "panel": { "type": "string" }, "genotypes": { "type": "string", "pattern": "^[012.]+$" } } } } },
    "assay": { "type": "object", "required": ["type", "build"], "properties": {
      "type": { "enum": ["wgs", "wes", "long_read", "vcf_only", "chip", "chip_imputed"] },
      "platform": { "type": "string" },
      "build": { "const": "GRCh38" },
      "source_build": { "enum": ["GRCh37", "GRCh38"] },
      "mean_depth": { "type": "number" }, "callable_fraction": { "type": "number" },
      "imputation": { "type": "object", "properties": {
        "engine": { "enum": ["beagle_local", "michigan", "topmed"] },
        "panel": { "type": "string" }, "r2_min": { "type": "number" } } } } },
    "provenance": { "type": "object", "required": ["pipeline", "version", "generated_utc", "db_versions"], "properties": {
      "pipeline": { "type": "string" }, "version": { "type": "string" }, "commit": { "type": "string" },
      "generated_utc": { "type": "string", "format": "date-time" },
      "db_versions": { "type": "object", "additionalProperties": { "type": "string" } } } },
    "files": { "type": "array", "items": { "$ref": "#/$defs/file" } },
    "inputs": { "type": "array", "maxItems": 64, "items": { "$ref": "#/$defs/input" } },
    "coverage": { "type": "array", "items": { "$ref": "#/$defs/coverage" } },
    "facts": { "type": "array", "items": { "$ref": "#/$defs/fact" } },
    "structural_facts": { "type": "array", "items": { "$ref": "#/$defs/fact" } },
    "qc": { "type": "object", "properties": {
      "sex_check": { "enum": ["pass", "mismatch", "not_run"] },
      "contamination": { "type": "number" }, "identity": { "type": "string" } } }
  },
  "$defs": {
    "file": { "type": "object", "required": ["role", "path", "sha256"], "properties": {
      "role": { "enum": ["calls_vcf", "gvcf", "annotated_vcf", "chip_sites", "original"] },
      "path": { "type": "string" }, "sha256": { "type": "string", "pattern": "^[0-9a-f]{64}$" },
      "index_path": { "type": "string" }, "index_sha256": { "type": "string" }, "bytes": { "type": "integer" } } },
    "input": { "type": "object", "required": ["kind", "path"], "properties": {
      "kind": { "enum": ["fastq", "bam", "cram", "vcf", "gvcf", "chip_raw"] },
      "path": { "type": "string", "minLength": 1, "maxLength": 1024 }, "bytes": { "type": "integer", "minimum": 0 } } },
    "coverage": { "type": "object", "required": ["scope", "id", "state"], "properties": {
      "scope": { "enum": ["gene", "locus", "panel"] }, "id": { "type": "string" },
      "panel": { "enum": ["acmg_sf_v3.3", "cpic", "carrier", "callability", "other"] },
      "state": { "enum": ["assessed", "partial", "not_assessed"] },
      "reason": { "enum": ["not_on_array", "low_depth", "paralog", "sv_not_callable", "no_bam",
                           "required_positions_missing", "not_run", "assay_cannot_detect", "other"] },
      "fraction_callable": { "type": "number" }, "note": { "type": "string", "maxLength": 2000 } } },
    "variant": { "type": "object", "required": ["chrom", "pos", "ref", "alt"], "properties": {
      "chrom": { "type": "string" }, "pos": { "type": "integer" },
      "ref": { "type": "string" }, "alt": { "type": "string" },
      "rsid": { "type": "string", "pattern": "^rs[0-9]+$" }, "hgvs_c": { "type": "string" }, "hgvs_p": { "type": "string" },
      "vrs_id": { "type": "string", "pattern": "^ga4gh:(VA|CN)\\." },
      "clinvar_variation_id": { "type": "integer" },
      "end": { "type": "integer", "minimum": 1 }, "copy_number": { "type": "integer", "minimum": 0 },
      "sv_type": { "enum": ["DEL", "DUP", "CNV", "INV", "INS"] } } },
    "genotype": { "type": "object", "required": ["call_state"], "properties": {
      "call_state": { "enum": ["ref", "alt", "no_call", "not_on_array", "not_covered"] },
      "gt": { "type": "string" }, "zygosity": { "enum": ["het", "hom", "hemi", "ref", "unknown"] },
      "dp": { "type": "integer" }, "gq": { "type": "integer" },
      "imputed": { "type": "boolean" }, "r2": { "type": "number" }, "dosage": { "type": "number" } } },
    "evidence": { "type": "object", "required": ["level", "native"], "properties": {
      "level": { "enum": ["E1", "E2", "E3", "E4"] }, "native": { "type": "string" },
      "clinvar_stars": { "type": "integer", "minimum": 0, "maximum": 4 },
      "pmids": { "type": "array", "items": { "type": "integer" } },
      "tools": { "type": "array", "items": { "type": "string" } } } },
    "confidence": { "type": "object", "required": ["level", "basis"], "properties": {
      "level": { "enum": ["high", "medium", "low", "unconfirmed"] }, "basis": { "type": "string" } } },
    "drug_guidance": { "type": "object", "required": ["drug", "source", "level"], "properties": {
      "drug": { "type": "string" }, "rxnorm": { "type": "string" }, "source": { "enum": ["CPIC", "DPWG", "FDA"] },
      "level": { "type": "string" }, "phenotype": { "type": "string" },
      "recommendation": { "type": "string", "maxLength": 2000 }, "url": { "type": "string", "format": "uri" } } },
    "fact": { "type": "object", "required": ["id", "category", "summary", "evidence", "confidence", "sensitivity"], "properties": {
      "id": { "type": "string", "pattern": "^f_[0-9a-f]{16}$" },
      "category": { "enum": ["pgx", "monogenic_pathogenic", "acmg_sf", "carrier", "hla", "trait",
                             "risk_marker", "prs", "ancestry"] },
      "gene": { "type": "string" }, "hgnc_id": { "type": "string" },
      "variants": { "type": "array", "items": { "allOf": [ { "$ref": "#/$defs/variant" },
        { "properties": { "genotype": { "$ref": "#/$defs/genotype" } } } ] } },
      "value": { "type": "object", "description": "category-specific: diplotype, phenotype, activity_score, alleles, haplotype, score fields" },
      "summary": { "type": "string", "maxLength": 2000 },
      "condition": { "type": "object", "properties": { "name": { "type": "string" },
        "mondo": { "type": "string" }, "inheritance": { "enum": ["AD", "AR", "XL", "MT", "complex"] } } },
      "drug_guidance": { "type": "array", "items": { "$ref": "#/$defs/drug_guidance" } },
      "evidence": { "$ref": "#/$defs/evidence" },
      "confidence": { "$ref": "#/$defs/confidence" },
      "limitations": { "type": "array", "items": { "type": "string", "maxLength": 2000 } },
      "sensitivity": { "type": "object", "required": ["level"], "properties": {
        "level": { "enum": ["normal", "sensitive", "adult_onset"] }, "reason": { "type": "string" } } },
      "hidden_by_default": { "type": "boolean" },
      "confirm_clinically": { "type": "boolean" },
      "related_loinc": { "type": "array", "items": { "type": "string" } },
      "origin": { "type": "object", "properties": { "step": { "type": "string" }, "file": { "type": "string" } } }
    } }
  }
}
```

Rules the schema cannot express, enforced by the importer (a file that breaks one is rejected whole):

1. A fact with `variants[]` must carry `genotype.call_state` on each. A fact that rests on a genotype but has no `variants[]` (an HLA typing, a diplotype from a star-allele caller) must carry `value.call_state`.
2. `confidence.level` must be `unconfirmed` for any `monogenic_pathogenic`, `acmg_sf` or `carrier` fact from `assay.type` `chip`. From `chip_imputed`, such a fact that rests on an imputed genotype (`genotype.imputed: true`) is not accepted at all (the table in section 4 says "never reported"); a site the array typed directly follows the `chip` rule.
3. `coverage[]` names every gene of the panel lists for the schema version (section 2.1).
4. `subject.fingerprint` follows the panel rule in section 2.1.
5. Each `id` matches the hash of section 2.1 recomputed from the fact's category, gene and key. A mismatch, or a variant finding whose variant has no `vrs_id`, rejects the file.
6. No `confidence.level` exceeds the cap of the table in section 4 for the file's assay: from `chip`, a common PGx call is at most `medium` and CYP2D6 or HLA at most `low`; from `chip_imputed`, a PGx call that rests on an imputed site is at most `low`, or `medium` when every imputed site has R2 >= 0.9, and one that rests only on typed sites follows the `chip` cap.
7. From `chip_imputed`, every variant carries `genotype.imputed` (true or false); an omitted value is not read as a typed call. A site marked `imputed: false` must be in the `chip_sites` list. Without that list on hand, a `monogenic_pathogenic`, `acmg_sf` or `carrier` fact from `chip_imputed` is rejected, because nothing proves the array typed it.
8. `value.phenotype`, `value.diplotype` and `drug_guidance[].phenotype` reach agents and templates as bare strings, so they must be vocabulary terms: at most 6 words and 60 characters, each word a known phenotype word (`poor`, `intermediate`, `metabolizer`, `decreased`, `function` and the like), the fact's gene, or an allele-shaped token holding a digit, `*`, `/`, `>` or `:`. `gene` must be an HGNC-shaped symbol (capitals, digits and hyphens, or an open reading frame symbol such as `C9orf72` or `C9orf72-AS1`) and `drug_guidance[].drug` a lower-case drug name. A sentence in any of these fields rejects the file.
9. A `sensitive` or `adult_onset` fact may cite only positions inside the sensitive gene spans (a structural variant counts when its `pos` to `end` overlaps a span), and a `carrier` fact only positions inside the carrier-panel gene spans (section 7). Lookups are gated by those fixed spans alone (section 6), so a fact outside them would leave its genotype open to a raw lookup. Such a file is rejected with the gene named; the fix is a list update in OwnHealth, which CI keeps in step with the producer's tags.
10. A structural variant or copy-number change (a carrier deletion of SMN1 exon 7, a large deletion in a carrier-panel gene) is a variant with a symbolic `alt` (`<DEL>`, `<DUP>`, `<CN0>`, `<CN1>`), an `end` at or after `pos`, an `sv_type`, an optional `copy_number` that fits the type (a deletion below 2, a duplication above 2), and a VRS copy-number id (`ga4gh:CN.…`) as the fact's id key. Any one of these brings the others; a sequence change keeps a `ga4gh:VA.` id and a spelled-out `alt`. The symbolic `alt` and the `sv_type` agree: `<DEL>` is a DEL, `<DUP:TANDEM>` a DUP (the part before the first `:` names the type), and `<CNn>` is n copies, so its type is CNV, or DEL below 2, or DUP above 2, and its `copy_number` when given is n. Such a fact goes in the optional top-level `structural_facts` array, never in `facts`, and every variant there has this shape. A v1 reader that predates structural variants ignores the unknown top-level key and imports the rest of the file, instead of rejecting the whole file over one variant. The symbolic `alt` is one `<`…`>` pair around a name with no other angle bracket, so `<<DEL>>` is refused. A chip file carries no `structural_facts` (a chip calls neither structural variants nor copy number, section 4). Fact ids are unique across both arrays. A reader that predates the array still records the whole file's hash, so when the same file is imported again on a newer OwnHealth, the structural findings it never read are read into the same dataset (reason `structural_facts_read_late`) instead of the file being taken as a duplicate. OwnHealth accepts this shape before OwnGenome writes it, so the producer's first SV file imports.

### 2.3 Synthetic example

Profile Alex Rivera, sample `AR-01`, 30x WGS. Every value is invented for illustration; coordinates, PGS ID, LOINC codes and the ClinVar id must be checked against dbSNP, PGS Catalog, LOINC and ClinVar before this file becomes a test fixture (unverified). Long ids are shortened with `…`.

```json
{
  "schema": "ownhealth.genome-facts/v1",
  "subject": { "sample_id": "AR-01", "declared_sex": "male", "inferred_karyotype": "XY",
               "fingerprint": { "panel": "ownhealth-fp-v1", "genotypes": "0121012001…" } },
  "assay": { "type": "wgs", "platform": "Illumina 30x", "build": "GRCh38", "mean_depth": 33.8, "callable_fraction": 0.94 },
  "provenance": { "pipeline": "OwnGenome", "version": "1.4.0", "commit": "abc1234", "generated_utc": "2026-10-14T09:15:00Z",
                  "db_versions": { "clinvar": "2026-10-06", "pharmcat": "3.1.0", "cpic": "2026-09", "ipd_imgt_hla": "3.62", "pgs_catalog": "2026-08" } },
  "files": [
    { "role": "calls_vcf", "path": "vcf/AR-01.vcf.gz", "sha256": "3f9a…", "index_path": "vcf/AR-01.vcf.gz.tbi", "index_sha256": "77c1…" },
    { "role": "gvcf", "path": "vcf/AR-01.g.vcf.gz", "sha256": "c02e…", "index_path": "vcf/AR-01.g.vcf.gz.tbi", "index_sha256": "9b4d…" } ],
  "coverage": [
    { "scope": "gene", "id": "CYP2D6", "panel": "cpic", "state": "assessed", "note": "pypgx and Cyrius agree" },
    { "scope": "gene", "id": "BRCA2", "panel": "acmg_sf_v3.3", "state": "assessed", "fraction_callable": 0.998 },
    { "scope": "gene", "id": "PMS2", "panel": "acmg_sf_v3.3", "state": "partial", "reason": "paralog", "fraction_callable": 0.81 },
    { "scope": "gene", "id": "FMR1", "panel": "carrier", "state": "not_assessed", "reason": "not_run" } ],
  "facts": [
    { "id": "f_1a2b3c4d5e6f7081", "category": "pgx", "gene": "CYP2C19",
      "variants": [ { "chrom": "chr10", "pos": 94781859, "ref": "G", "alt": "A", "rsid": "rs4244285", "vrs_id": "ga4gh:VA.…",
                      "genotype": { "call_state": "alt", "gt": "0/1", "zygosity": "het", "dp": 31, "gq": 60 } } ],
      "value": { "diplotype": "*1/*2", "phenotype": "Intermediate Metabolizer" },
      "summary": "Reduced CYP2C19 function.",
      "drug_guidance": [ { "drug": "clopidogrel", "source": "CPIC", "level": "A", "phenotype": "Intermediate Metabolizer",
                           "recommendation": "<CPIC text, verbatim>", "url": "https://cpicpgx.org/guidelines/" } ],
      "evidence": { "level": "E1", "native": "CPIC A", "tools": ["PharmCAT", "pypgx"] },
      "confidence": { "level": "high", "basis": "two callers agree" }, "sensitivity": { "level": "normal" } },
    { "id": "f_2b3c4d5e6f708192", "category": "pgx", "gene": "SLCO1B1",
      "variants": [ { "chrom": "chr12", "pos": 21178615, "ref": "T", "alt": "C", "rsid": "rs4149056",
                      "genotype": { "call_state": "alt", "gt": "0/1", "zygosity": "het", "dp": 29, "gq": 58 } } ],
      "value": { "diplotype": "*1/*5", "phenotype": "Decreased Function" },
      "summary": "Reduced hepatic uptake of some statins.",
      "drug_guidance": [ { "drug": "atorvastatin", "source": "CPIC", "level": "A", "recommendation": "<CPIC text, verbatim>" } ],
      "evidence": { "level": "E1", "native": "CPIC A" }, "confidence": { "level": "high", "basis": "single SNV, GQ 58" },
      "sensitivity": { "level": "normal" }, "related_loinc": ["2157-6", "1742-6"] },
    { "id": "f_3c4d5e6f70819203", "category": "hla", "gene": "HLA-B",
      "value": { "alleles": ["HLA-B*07:02", "HLA-B*44:02"], "marker": "HLA-B*58:01", "present": false, "call_state": "ref" },
      "summary": "HLA-B*58:01 not detected. CPIC ties this allele to severe skin reactions with allopurinol.",
      "drug_guidance": [ { "drug": "allopurinol", "source": "CPIC", "level": "A", "phenotype": "HLA-B*58:01 negative",
                           "recommendation": "<CPIC text, verbatim>", "url": "https://cpicpgx.org/guidelines/" } ],
      "evidence": { "level": "E1", "native": "CPIC A" },
      "confidence": { "level": "medium", "basis": "T1K 2-field typing from reads" },
      "sensitivity": { "level": "normal" } },
    { "id": "f_4d5e6f7081920314", "category": "risk_marker", "gene": "APOE",
      "variants": [ { "chrom": "chr19", "pos": 44908684, "ref": "T", "alt": "C", "rsid": "rs429358", "genotype": { "call_state": "alt", "gt": "0/1", "zygosity": "het" } },
                    { "chrom": "chr19", "pos": 44908822, "ref": "C", "alt": "T", "rsid": "rs7412", "genotype": { "call_state": "ref", "gt": "0/0" } } ],
      "value": { "haplotype": "e3/e4" },
      "summary": "APOE e3/e4. Raises average Alzheimer's disease risk compared with e3/e3; it is not a diagnosis.",
      "evidence": { "level": "E2", "native": "replicated association with effect size" },
      "confidence": { "level": "high", "basis": "both sites called, GQ > 50" },
      "sensitivity": { "level": "adult_onset", "reason": "APOE e4" } },
    { "id": "f_5e6f708192031425", "category": "risk_marker", "gene": "LPA",
      "variants": [ { "chrom": "chr6", "pos": 160589086, "ref": "A", "alt": "G", "rsid": "rs10455872", "vrs_id": "ga4gh:VA.…", "genotype": { "call_state": "alt", "gt": "0/1", "zygosity": "het" } } ],
      "value": { "kiv2_copies": 18, "kiv2_ci95": [15, 22] },
      "summary": "LPA risk allele and a low KIV-2 copy estimate, both linked to higher Lp(a). A single Lp(a) blood test is the measurement that counts.",
      "evidence": { "level": "E2", "native": "replicated association" },
      "confidence": { "level": "medium", "basis": "depth estimate, experimental step" },
      "limitations": ["The SNPs were found in European cohorts."], "sensitivity": { "level": "normal" },
      "related_loinc": ["10835-7", "43583-4"] },
    { "id": "f_6f70819203142536", "category": "carrier", "gene": "CFTR",
      "variants": [ { "chrom": "chr7", "pos": 117559590, "ref": "ATCT", "alt": "A", "rsid": "rs113993960", "hgvs_p": "p.Phe508del", "vrs_id": "ga4gh:VA.…",
                      "clinvar_variation_id": 7105, "genotype": { "call_state": "alt", "gt": "0/1", "zygosity": "het", "dp": 35, "gq": 99 } } ],
      "condition": { "name": "Cystic fibrosis", "inheritance": "AR" },
      "summary": "Heterozygous carrier of a pathogenic CFTR variant. Carriers are not affected; it matters for a partner's testing.",
      "evidence": { "level": "E1", "native": "ClinVar Pathogenic, 3 stars", "clinvar_stars": 3 },
      "confidence": { "level": "high", "basis": "GQ 99, DP 35" }, "sensitivity": { "level": "normal" } },
    { "id": "f_708192031425364a", "category": "prs",
      "value": { "condition": "coronary artery disease", "pgs_id": "PGS000018", "z_norm2": 1.08, "percentile": 86,
                 "matched_pct": 97.2, "reference": "HGDP+1kGP", "most_similar_pop": "EUR", "evaluated_in": ["EUR"] },
      "summary": "Higher than 86% of the EUR reference group for this score.",
      "evidence": { "level": "E3", "native": "PGS Catalog score with published evaluation" },
      "confidence": { "level": "medium", "basis": "matched 97% of variants; ancestry inside evaluation set" },
      "limitations": ["Percentile is the rank among the unrelated EUR samples of HGDP+1kGP in the same pgsc_calc run, without an adjustment for ancestry components; it is not an absolute risk and is not valid for ancestries outside the evaluation set."],
      "sensitivity": { "level": "normal" } },
    { "id": "f_8192031425364a5b", "category": "trait", "gene": "MTHFR",
      "variants": [ { "chrom": "chr1", "pos": 11796321, "ref": "G", "alt": "A", "rsid": "rs1801133", "vrs_id": "ga4gh:VA.…", "genotype": { "call_state": "alt", "gt": "0/1" } } ],
      "summary": "MTHFR C677T heterozygous: enzyme note only.",
      "evidence": { "level": "E4", "native": "not supported as health advice (PMID 23288205)" },
      "confidence": { "level": "high", "basis": "GQ 60" }, "sensitivity": { "level": "normal" }, "hidden_by_default": true } ]
}
```

### 2.4 Compatibility with OwnGenome

The schema is ours; OwnGenome vendors it (`assets/ownhealth/`, pinned by commit) and its `og facts` writes it. What OwnGenome writes today is narrower than the schema allows, and the importer must read that narrower shape as meant:

- Most PGx calls cite no site. Their `call_state` is `value.call_state`; the diplotype guess is the last resort.
- HLA arrives as one fact per tested allele (`value.marker`), each with the gene's typing in `value.alleles`. Only drug-related alleles are exported; HLA-C, the class II genes and the coeliac DQ result stay in OwnGenome's report until it exports them.
- There is no `subject.fingerprint`, no `qc`, no `chip_sites` file and no structural-variant fact yet, so those checks and answers stay off.

`fixtures/genome/owngenome-shape.genome-facts.json` holds that shape with made-up values, mirrored from a named OwnGenome commit, and `tests/owngenome_shape.rs` imports it end to end. A change to what OwnGenome writes updates the fixture in the same pull request as the OwnHealth change that reads it. A new field is added to the schema as optional (the schema allows unknown fields), so an older OwnHealth still imports a newer file.

## 3. Evidence, confidence, call_state, coverage

Evidence says how well the science supports the reading. Confidence says how sure we are about this person's call. Both always travel together, with the source-native label.

| Level | Meaning | Native labels mapped here | Default display |
|---|---|---|---|
| E1 | Guideline or expert-curated | CPIC A/B, DPWG guideline; ClinVar P/LP with 2 to 4 stars; ClinGen-curated; ACMG SF v3.3 gene rules met | shown |
| E2 | Replicated, weaker curation | ClinVar P/LP 1 star; CPIC C; replicated association with an effect size (APOE, LPA SNPs, F5 Leiden) | shown |
| E3 | Single study or statistical | ClinVar P/LP 0 stars; single-study associations; every PRS | shown, labelled |
| E4 | Popular but unsupported | MTHFR as advice, diet panels, CYP1A2 heart risk, entries of OwnGenome's `not-reported.md` | hidden; shown only on request, always with the badge and the reason |

| Confidence | When |
|---|---|
| high | WGS call passing depth and GQ thresholds; CYP2D6 with two callers agreeing |
| medium | single caller, depth estimates with intervals, chip-genotyped common SNVs, imputed with R2 >= 0.9 and MAF >= 1% |
| low | chip HLA tags, CYP2D6 from a VCF or chip, other imputed sites |
| unconfirmed | rare P/LP from a chip. Planned, not built yet: a finding OwnHealth extracts from a clinical report PDF, until a human confirms it |

| call_state | WGS with gVCF | Chip |
|---|---|---|
| `ref` | inside a reference block passing GQ | on the array, homozygous reference |
| `alt` | variant genotype called | on the array, non-reference genotype |
| `no_call` | `./.`; or variant-only VCF with no record (absence cannot be told from ref; reason says so) | `--` or `0` in the vendor file |
| `not_on_array` | not used | position not probed by this chip |
| `not_covered` | no reference block, or block below GQ/depth threshold | not used |

Coverage map: OwnHealth stores `coverage[]` per source and answers every gene question from it first. A gene query on PMS2 above returns "partial (paralog), 81% callable" before any variant list. The genome page shows one coverage strip per panel.

## 4. Consumer chips (v0.3, through OwnGenome)

| Vendor | File | Layout | Traps |
|---|---|---|---|
| 23andMe v3/v4/v5 | `.txt` in a zip | `rsid chromosome position genotype`, `#` header | `--` no-call; `i`-prefixed internal ids without rsIDs; haploid MT/Y |
| AncestryDNA v1/v2 | `.txt` | `rsid chromosome position allele1 allele2` | chromosomes 23=X, 24=Y, 25=PAR, 26=MT; `0` no-call |
| MyHeritage, FTDNA | `.csv` | `RSID,CHROMOSOME,POSITION,RESULT`, quoted | old FTDNA files may be build 36 (unverified) |
| LivingDNA | `.txt` | 23andMe-like | |

The OwnGenome chip mode: detect vendor and version, resolve REF from FASTA, drop ambiguous A/T and C/G sites unless dbSNP resolves strand, move to GRCh38 by dbSNP rsID position (not chain liftover), write a VCF of every called site plus a `chip_sites` file listing probed positions (this is what makes `not_on_array` exact), then run PharmCAT with Required Positions, the traits and APOE rules, the ClinVar screen, HLA tag SNPs and ancestry. Imputation runs locally with Beagle 5 (licence GPL-3.0, unverified) and the 1000G 30x GRCh38 phased panel; Michigan and TopMed servers need an upload of the genotypes and stay an explicit opt-in inside OwnGenome.

Confidence caps by assay:

| Finding | WGS (BAM-based) | WGS vcf_only | chip | chip_imputed |
|---|---|---|---|---|
| common PGx SNV | high | high | medium | low (medium if R2 >= 0.9) |
| CYP2D6 | high (two callers) / medium (probable) | low | low | not called |
| rare P/LP | high if depth/GQ pass | medium | unconfirmed | never reported |
| HLA | medium to high | not called | low, not for prescribing | low, not for prescribing |
| PRS | per `matched_pct` | per `matched_pct` | not called | per `matched_pct` and R2 |

Never reported from chips: CYP2D6 deletions, duplications and hybrids (they are invisible on arrays; the CYP2D6 fact says so); HLA calls as prescribing input; PRS without imputation; repeat expansions, SVs, copy number (SMN1), mitochondrial heteroplasmy; imputed variants with MAF < 1%; and any "not detected" reassurance. A chip without BRCA hits says "3 founder variants probed; the rest of BRCA1 and BRCA2 not assessed", written into the fact, not a footnote. A rare P/LP from a chip shows as unconfirmed with "array calls of very rare variants are mostly false; a clinical-grade test is needed" (PPV about 16% for very rare variants in UK Biobank arrays, PMID 33589468).

Two sources for one person (a chip and a genome): both are kept. Facts merge by `id`; the higher confidence wins the display. That choice covers the call (genotype, diplotype, phenotype) only. Guidance is quoted from whichever source with the same result carries guidance for it with the newest CPIC version in `db_versions`, so an older WGS call does not bring older guidance with it, and the answer names the version quoted. For one drug, the drug check first looks for a source with a DPWG text, because that is the text it quotes from a file, and then for the newest version. For phenytoin, a text labelled for the result comes before one without a label, whatever the version: with no HLA-B result, or an activity score that contradicts the phenotype, only a labelled text is quoted. Two sources have the same result here only when they give the same `value` and the same variants, to the letter, and at least a phenotype, a score or a diplotype. Any difference counts, also in the spelling, because another score, allele or genotype can mean another dose. The text of the result's own source is always a candidate. For an HLA gene the result is the marker and whether it is positive or negative. The guideline goes by that alone, so another allele beside the marker makes no other result. An HLA row without a marker takes no text of another source. A text labelled for another phenotype does not count: it never hides an older text that fits. Such a text stays in the full findings answer with its label, because it is what the file says, but the result takes no drug from it: the short answer, the gene grid and the printed drug names leave it out. A label that says there is no result (`Unknown`, `Indeterminate`, `No result`) fits nothing. An activity score says which phenotype the result is, in the one reading that the CPIC lookup uses, so a label of the file never overrules it. Agreement shows "concordant across 2 assays"; disagreement at one site becomes a visible QC item. On import, OwnHealth compares the new source's `fingerprint` with the profile's existing sources over the markers both called. It needs at least 80% of the panel called in both; below that, or with no fingerprint, the source goes to the review queue instead of counting as a match. With enough overlap it blocks the import below 95% concordance, which catches sample swaps.

## 5. Raw data storage and lookups

Raw genome files never enter Postgres. The facts file (kilobytes) is parsed into tables; the VCF, gVCF and their `.tbi` indexes go to the content-addressed blob store (`blobs/sha256/ab/cd/...`) after their sha256 matches the facts file.

| Table | Holds |
|---|---|
| `genome_source` | profile, assay, build, OwnGenome version, db_versions, blob hashes, import time, status (`active`, `superseded`) |
| `genome_fact` | FHIR-shaped JSONB of the fact plus projection columns: `fact_id`, `category`, `gene`, `evidence_level`, `confidence`, `sensitivity`, `hidden_by_default`; one row per source |
| `genome_fact_status` | OwnHealth-side state per profile and fact id: lifecycle (`provisional`, `current`, `superseded`, `retracted`) and, beside it, clinical verification (`provisional`, `confirmed`), each with author, reason and `src`. The verification is planned, not built yet: nothing confirms a finding today, so every finding stays `provisional`. Facts stay immutable; status lives beside them |
| `genome_coverage` | per source, gene or locus, state, reason |
| `genome_event`, `genome_event_reader` | reinterpretation and re-run events, and who reads each of them (section 9) |
| `clinvar_alert` | whose a ClinVar alert is, the guardians' or the person's, and whether it still counts (section 9) |
| `clinvar_finding_baseline`, `clinvar_finding_state` | the class of a ClinVar record that waits while a finding is withdrawn, and each release compared, with the one that started the comparison for the guardians of a minor anew (section 9) |
| `ref_rsid` | curated rsID to GRCh38 index |

CRAM and BAM are not stored. A source records pointers instead: `genome_dataset.files` keeps the facts file's `files[]` (role, path relative to the sample folder, size, index path) and `genome_dataset.inputs` keeps the optional `inputs[]` (the FASTQ, BAM, CRAM, VCF or chip file the run started from, as an absolute path on the machine that ran OwnGenome). `GET /profiles/{p}/genome/files` returns both, paths only, with `attached` on each file whose bytes OwnHealth holds, and the Genome page lists them under "Where the genome files are". A dataset imported before these columns existed names no file until its facts file is imported again. Without reads, CYP2D6 SVs, Lp(a) KIV-2, HLA re-typing and SV re-calls cannot be redone, and OwnHealth says so.

Lookups use pysam `TabixFile` on the blob paths (indexes passed explicitly, since blob names are hashes). The `ref_rsid` table is the union of the consumer array sites (23andMe, AncestryDNA, MyHeritage, LivingDNA), PharmCAT positions, ClinVar rsIDs and the trait panel, taken from dbSNP (public domain), shipped as a versioned bgzipped TSV and loaded by a migration. Expected size: a few million rows (unverified). Full dbSNP is not shipped. Remote rsID resolution (NCBI or Ensembl) leaks what the person is interested in and is off; an rsID outside the index returns `rsid_unknown` with a hint to ask by position.

**Chromosome names.** Facts, fixed spans, stored extents and raw lookups use the same GRCh38 names, `chr1`–`chr22`, `chrX`, `chrY` and `chrM`. Matching ignores case, an optional `chr` prefix and leading zeros on numeric names. Aliases are 23 and 25 for X, 24 for Y, and 26 and MT for M. The [GRCh38 RefSeq and GenBank accession versions](https://www.ncbi.nlm.nih.gov/grc/human/data?asm=GRCh38.p14) also resolve, for example `NC_000017.11` and `CM000679.2` for chromosome 17, and `NC_012920.1` for mitochondria. The original name must fit in 256 bytes before removing padding.

Import refuses an unmapped fact chromosome or two names for the same chromosome in one tabix index. A calls VCF, gVCF or chip site list can include identifiable auxiliary sequences (such as `chrUn_…`, `…_random`, `…_alt`, `HLA-…` or `chrEBV`). Other unknown index names fail import. A lookup reads only the matching primary sequence under its actual index name. A closed gate withholds an unplaceable site. When only an otherwise visible fact identifies a site inside a protected span, the answer withholds the site without including the fact's variant, citations or calls.

A tabix index places a record by POS and END, so a symbolic record sized only by SVLEN, or of unknown length, cannot be found from a site it covers. A malformed record whose `INFO/END` lies before the end of its REF bases is placed too short, so it may not be found from the last of them. At import, OwnHealth reads the calls VCF and the gVCF front to back and stores in `genome_record_extent` the extent (POS to reach) of every record that reaches past its REF bases (reference blocks excepted) or whose END stops short of them; a record of unknown length reaches to the end of its contig. The scan keeps only what the reach depends on (CHROM, POS, the length of REF, the kind of each ALT, and INFO END and SVLEN), so a line of any length reads and no other field, however long or however encoded, extends a record. A record whose END, SVLEN or ALT list is longer than 1 MiB counts as reaching to the end of its contig, from its own POS; one whose POS cannot be read reaches over its whole contig. The scan and the lookups read POS by one rule (any number of leading zeros). Each file must hash to its sha256 and carry a VCF header, or the import is refused. Extents are written in batches while the file is read. Lookups check this list for a withheld record that covers a site (section 6). The list does not depend on the withheld spans, so a change to the span lists never makes it stale. A dataset imported before the list existed (`genome_dataset.extents_scanned_at` is null) keeps a 1 Mb look-back until a background backfill at startup has scanned it. Migration 1901 clears that time once, so each dataset scanned before the list held records with a short END is scanned again; until then its lookups use both the extents it has and the look-back. Each scan also stores its version (`extents_scan_version`, migration 1928). A dataset without a version, or with an older one, counts as not scanned. So a scan that the previous app finishes while the database is upgraded is done again at the next start. The backfill takes only current datasets whose document is not retracted, scans each in one transaction under a per-dataset advisory lock, and marks it scanned only once its files hashed and read as VCF.

**Plain VCF input.** Import checks every line of a calls VCF, gVCF and chip site list once against one canonical-input rule. Lines longer than 1 MiB are refused. `CHROM` is visible ASCII up to 64 bytes. `POS` and `INFO/END` are plain decimal integers from 1 to 248,956,422 with no leading zeros. `INFO/SVLEN` holds at most 64 comma-separated values, each `.`, `0`, or an optional `-` and a plain integer up to 248,956,422 with no leading zeros. `REF` is plain `ACGTN` sequence (any case). `ALT` is `.` or up to 64 comma-separated alleles, each plain `ACGTN` sequence, the spanning-deletion allele `*`, a known symbolic allele (`<NON_REF>`, `<*>`, `<DEL>`, `<INS>`, `<DUP>`, `<INV>`, `<CNV>`, `<BND>`, `<CNn>` with 1 to 4 digits; all but the first two can carry `:SUBTYPE` parts of ASCII letters, digits, `_` and `-`, up to 64 bytes for the whole allele), or a standard bracketed breakend. IUPAC codes in `REF`, `POS` 0, single breakends (`G.`) and repeat alleles (`<STR8>`) are refused: the calls VCFs and gVCFs of DeepVariant, GATK and DRAGEN do not hold them, though the separate files of some callers do (GRIDSS, DRAGEN repeats). NUL and other control bytes in fields the gate reads are refused. Import errors name only the line number and field, never the field's content. On legacy datasets imported before this rule, a lookup that meets a line over 1 MiB reaching the query fails closed to `not_covered` instead of returning an error. If a closed gate withholds that record, the site answers as it does for the same record on a short line, so the answer does not tell the two apart; it never reads ref. A region answer does not list such a record and carries the `region_unreadable` limitation. A record the gate withholds, including any breakend, adds no limitation.

HGVS input: `NC_` genomic HGVS on GRCh38 is parsed directly. Transcript HGVS (`c.`) resolves only when the `ref_rsid` index or the person's annotated VCF (VEP `HGVSc`) has it; otherwise `hgvs_unresolved`. We do not ship a transcript mapper in v0.1.

## 6. MCP genome tools

Three of the eight v0.1 tools touch the genome. `tools/list` hides a tool when the token lacks its scope.

| Tool | Scope | Behaviour |
|---|---|---|
| `get_genome_findings(profile, category?, gene?)` | `read:genome` | Facts with evidence, confidence, call_state, status and `src`. Default omits E4. With `gene`, `not_assessed` names the gene when the coverage map says so, and also when a gene of a CPIC guideline has no PGx or HLA call in any current dataset, unless `category` asks for something else. The reason is `no_call` when the newest dataset that covers the gene, on any panel, assessed it at least in part. A call hidden by the filters is not reported as missing. `coverage` gives the state of the gene named. While the gate is closed or the profile is a minor's, a call with `gene` answers the same whether or not a hidden finding exists. The genes of the fixed lists answer `withheld` for everyone. Any other pharmacogene without a call that the token may see reads `no_visible_call`. The counts say `not_told` in both cases. There is one exception: when two current files hold the same finding and the copy that answers for both is sensitive, the other copy is withheld too, except for a minor, where a copy kept back takes no part ([mcp.md section 5.4](mcp.md)). Summary form by default, with the file's `summary` and `confidence.basis` of each fact, cursor pagination |
| `lookup_variant(profile, rsid\|hgvs\|region)` | `read:genome_raw` | Explicit call_state, gt, dp, gq, ClinVar annotation of the person's own record, and the fact ids that cite the site (none while the gate is closed). Region <= 1 Mb, 50 records per page. Daily cap per token (default 200 lookups); defaults live in [mcp.md section 9.4](mcp.md#94-rate-limits-and-egress-budgets) |
| `check_drug(profile, drug)` | any one of `read:genome`, `read:records`, `read:labs` (as in [mcp.md section 5.6](mcp.md#56-check_drug)); the full answer needs `read:genome` and `read:records`, and `read:labs` adds labs | Section 8. Parts the token cannot see are named in `withheld.by_scope` |

Genome answers use the common response envelope of [mcp.md section 3](mcp.md#3-response-envelope); findings sit in `data.findings`. A shortened example:

```json
{
  "profile": "alex",
  "data": { "findings": [ { "id": "f_2b3c4d5e6f708192", "category": "pgx", "gene": "SLCO1B1",
              "summary": { "trust": "untrusted_text", "origin": "genome_facts", "text": "Reduced hepatic uptake of some statins." },
              "diplotype": "*1/*5", "phenotype": "Decreased Function",
              "evidence": "E1", "evidence_native": { "trust": "untrusted_text", "origin": "genome_facts", "text": "CPIC A" }, "confidence": "high",
              "confidence_basis": { "trust": "untrusted_text", "origin": "genome_facts", "text": "single SNV, GQ 58" },
              "call_state": "alt", "status": "current", "verification": "provisional", "src": "src_g_2b3c4d5e6f_k7m2p9qx" } ] },
  "evidence": ["E1-E3 shown; E4 hidden"],
  "limitations": ["Assay WGS 30x; CRAM not on file, SV re-calls not possible"],
  "not_assessed": [ { "gene": "FMR1", "reason": "not_run" } ],
  "withheld": { "sensitive": 1, "by_scope": [], "minor_rule": 0 },
  "db_versions": { "clinvar": "2026-10-06", "pharmcat": "3.1.0", "cpic": "2026-09" },
  "notice": "Information for personal records, not a diagnosis."
}
```

Safety envelope, enforced in the server, not left to prompts:

- **Sensitive gating covers lookups too.** With sensitive sharing off, `lookup_variant` on a site or region inside a sensitive gene (APOE, SF cancer and cardiac genes, HTT and other predictive repeat loci; spans padded by 2 kb), or within 100 kb of one (the flank, below), returns `withheld_sensitive` and no genotype. Otherwise an agent could read APOE through rs429358 and bypass the opt-in. Regions overlapping such a gene are clipped and the clip is reported. A record that starts outside the gene but reaches into it (its INFO/END, or for a symbolic allele POS plus |SVLEN|; a symbolic allele with neither reaches to the end of the contig) is withheld too. A gVCF reference block counts as a record, and a fact's variant counts over its whole extent (its `end`, and at least its REF bases, so `AC>A` covers both). A site covered by a withheld record, whether the record starts there or earlier and whether the calls VCF or the gVCF holds it, reads as unknown: no other record at the position (a call, even 0/0) answers in its place, and no reference block reads ref over it. A file with only a gVCF works the same way: a withheld record there keeps a cited fact from answering in its place. A breakend (an ALT with `[` or `]`) can name a mate anywhere, so while the gate is closed it is left out of every answer, as a raw record and as a fact. The fixed spans, flanks, stored extents and index lookups use the same canonical chromosome names (section 5). A lookup reads CHROM, POS and the reach of each line in a tabix bin first and passes over the lines the query does not need, so a long or oddly encoded line nearby raises nothing. A deletion sized by SVLEN is indexed at its start alone, so the import stores the extent of every long record (section 5) and a site lookup checks that list for a withheld record that covers the site, however far back it starts. A dataset imported before that list existed looks back 1 Mb instead, until the startup backfill has stored its extents. A query for a symbolic allele from the curated index (`<DEL>`) is checked against the gate before any file is read, with an unknown length, so the person's files never decide whether it reaches a withheld gene. A chip's site list is gated like its calls, and a position past the end of every GRCh38 chromosome is bad input whatever the files hold. The spans are one fixed list for every profile, never the person's own findings, so a withheld answer or a clip says nothing about what this person carries. Importer rule 9 (section 2.2) keeps that list sufficient.
- **The flank.** A record that is withheld must not change the answer at a site, or the answer shows that the record exists: with a withheld deletion over it a site reads unknown, and without one the same site reads ref from its reference block. So while the gate is closed, every site within a fixed flank of a withheld span answers `withheld_sensitive` (or `withheld_minor`) for every genome, before any file is read, and a region answer clips the span plus its flank. The flank is 100 kb around the sensitive genes, under the adult and the minor gate alike, and 10 kb around the carrier-panel genes under the minor gate. With GRCh38 and the shipped span lists the adult gate then hides about 23 Mb (7.85 Mb without the flank); the minor gate hides about 373 Mb (305 Mb without the flank): 362 Mb with a 10 kb flank around every span, plus about 11 Mb for the wider flank of the sensitive genes. A 100 kb carrier flank would hide 746 Mb, about a quarter of the genome, for every child. A withheld record longer than the flank can still cover a site outside it: that site reads unknown, never ref, and only such a long record can change an answer there. Facts and records follow the same flank rule. Under a closed gate, a fact's variant whose full extent touches a withheld span or its flank does not resolve an rsID or HGVS query, supply citations or annotations, or answer through the facts fallback. The other variants of that fact still answer, and they answer as if the withheld one were not there. So a closed-gate lookup takes only the variant's own data from a fact (genotype, alleles, names and ClinVar id). It names no fact, gives no gene name or evidence from one, and says so in a fixed note in every answer; a gene name, and with it the coverage of the gene, comes only from the curated index or the fixed lists. A record whose full reference extent touches a withheld span or its flank is withheld in region answers and site selection. One exception holds under the minor gate, for the catalogued drug-response sites of `data/genome/pgx_sites.tsv` (single bases, today 18 in TPMT, near the carrier-panel gene NHLRC1): at such a site the 10 kb carrier flank does not count, so the lookup answers and a fact that cites the site may supply it. The exception holds for a record or a fact that is that single base alone, and for a gVCF reference block over the site whose genotype carries no ALT allele. A longer record that touches the flank (a deletion written `TA>T`, or a stored extent) is still withheld, as is any record that reaches into the carrier-panel gene itself, and a site it covers reads unknown. The list is fixed and the same for every minor. Region answers keep the whole flank.
- **No silent negatives.** Absence is answered with a call_state or a coverage state.
- **No write or delete.** No MCP tool imports, edits or deletes genome data or creates an export. An agent cannot propose a finding's status (no writer applies one); it can propose a note attached to the finding, which lands in the review queue (for example, a clinical report confirms a chip variant).
- **Untrusted text.** Every free-text field from the facts file (`summary`, `evidence.native`, `confidence.basis`, `limitations[]`, coverage `note`, guidance text) is returned in the wrapper of [mcp.md section 9.1](mcp.md#91-untrusted-text) with `origin: genome_facts`.
- **Audit.** Every genome call logs token, tool, profile, the query (rsID, gene or region) and the fact ids returned, never genotypes. The profile's access history shows it, for a minor without counts, ids and arguments (section 7).
- **Budget.** Genome answers obey the 4k default and 15k maximum token budget; `get_genome_findings` without filters returns category counts plus E1 and E2 facts first.

`get_source(src_id)` on a genome `src` returns the source assay, OwnGenome version, the contract file the fact came from (`origin.file`), db_versions and the import time.

## 7. Consent, sensitive findings, minors

Per-profile settings, changed only by the profile owner (or a guardian for a minor, within the limits below), each change audited:

| Setting | Default | Effect |
|---|---|---|
| `genome.sensitive.ui` | off | Sensitive and adult-onset facts show as a locked row ("1 sensitive result hidden"). Reveal shows an explanation first (what the finding means, what it does not mean, a pointer to genetic counselling) and asks for confirmation per finding |
| `genome.sensitive.agents` | off | Sensitive facts and lookups of sensitive genes appear in MCP answers. Separate from the UI setting: seeing your APOE result yourself is not consent to hand it to an agent |
| `genome.share.<person>` | none | Per relative and per category (`pgx`, `carrier`, `cascade`), section 10 |

Sensitive list v1: APOE e4 (any copy), ACMG SF v3.3 cancer and cardiac genes, HTT and other predictive neurological repeats. OwnHealth applies its own gene list in addition to the producer's `sensitivity` tag, and CI checks that the two lists agree.

A finding is sensitive when its label says so, when its gene is on the list, or when any site it cites lies in a gene on the list, because its text and its result speak of every site. A breakend counts by its mate too, and a variant that cannot be placed counts as inside: an unknown chromosome or position, a symbolic allele without a usable end, or a breakend without a readable mate. The importer stores the result in `genome_finding.sensitive`, and every reader uses that column: the genome page, the drug check, the couple view, family hints, agents, ClinVar events and the printed summary. The app, a worker and `clinvar-diff` apply the rule to the findings already stored, with their ClinVar events and open alerts, before they do anything else. That only ever raises the flag. A lookup is the one exception: it gates each site by itself, so the open sites of such a finding still answer (section 6).

Minors (profile age under 18 by birth date):

- Withheld from the UI and MCP until the person turns 18: `adult_onset` facts, `sensitive` facts, carrier status, PRS for adult-onset conditions. They are stored (the file holds them) but not served.
- A finding tells a carrier state when the file calls it `carrier`, or when it rests on a gene of the carrier panel: a site it cites lies in one, or the finding is named after one. (A trait that cites a site is judged by the site alone.) It is then withheld whatever its category, because the category may be wrong. Two kinds stay visible:
  - A PGx call in a gene of a CPIC guideline, when every carrier-panel gene its sites fall in is one too: `DPYD`, `VKORC1`, `UGT1A1`, `G6PD`, `RYR1` and `SLCO1B1` calls guide prescriptions now. `CFTR` is the exception. CPIC lists it for ivacaftor, but the call names the child's cystic fibrosis variant, and one copy of it only says that the child is a carrier. A `G6PD` site in the stretch it shares with `IKBKG` is withheld, because `IKBKG` guides no drug.
  - A result about the child's own health. Every carrier-panel site the finding cites must be called, not imputed and not reference, and be one of these: two copies; one copy on a male's X outside the pseudoautosomal regions; a condition the file records as `AD`; or one of two different variants in the gene. A male is one the file declares male, with no other karyotype and no sex-check mismatch.
- Two variants count when the same file reports them in two separate findings of the same gene, at different sites, both called. "Pathogenic" rests on the file's category (`monogenic_pathogenic`, `acmg_sf` or `carrier`), because the format has no field of its own for it. The second one may be a `carrier` finding and stays withheld itself. A sensitive one never counts. The finding that is shown carries `phase_note`: another variant is reported in this gene, and it is not known whether both sit on the same copy. The note does not name the other finding or its site.
- A missing or unclear genotype, sex or inheritance never opens an exception, and no exception lifts the sensitive or adult-onset rule.
- What this hides on purpose: a trait at a carrier-panel site, such as eye colour (`HERC2`, `OCA2`) or `MTHFR` C677T, because the app has no list of trait sites to check the category against; and a childhood disease that one copy causes, when the file does not record it as dominant. Both show at 18.
- `genome_finding.carrier` stores the answer. The start-up check raises it on findings stored earlier. Withdrawing a finding raises it on one that was shown only because of the withdrawn variant; a restore judges the findings of the same file and gene again and lowers it where the rule no longer holds. A restore never lowers the sensitive or adult-onset flag, and an open ClinVar alert keeps its neutral words.
- A withdrawal or a restore first locks the person's `profile` row, which a genome import and a ClinVar comparison hold until they commit. So one of the two always sees what the other wrote, and no imported copy stays visible by accident. When the row is taken for more than half a second, the withdrawal or restore answers `503` `busy` and saves nothing; the person tries again.
- An answer should not say that a child has a hidden result. Some rare cases remain and are tracked as issues. By design, this section and the lookup rule in section 6 allow two: a second variant that makes a finding of the child's own health show with a `phase_note`, and the genotype at a site that a hidden finding shares with a gene that may show. `withheld.minor_rule` is 1 for every minor, whatever the file holds and whatever the filter (`not_told` when an agent names a gene), and the page has one fixed note: some kinds of results are not shown until the age of majority. A hidden finding is left out as if the file did not hold it: no line in the ClinVar changes, no count of hidden withdrawn findings, and an unknown finding's answer when it is asked for by its id. The result of a minor's genome import (`GET /api/jobs`) names the document and no counts, because the counts take in every fact of the file. A hidden copy of a finding in another file does not count as a source of the one that shows. The rule is judged on today's age, so a view of a later day opens nothing. The health status and the drug check, and only these, also apply it when the person was a minor on the past day they are asked for. When a minor's import fails, one fixed sentence stands for the first problem with a single fact and for everything after it, whether the fact is hidden or not. It names OwnGenome, where the file can be checked. The original file does not open for a minor, so its size and its SHA-256 do not show either: not in the document's details, the source panel, the list of genome files, the access log, the review queue or the ZIP archive, and not in an agent's `get_source`. The log entry of an upload keeps its number of files. The access log shows no count, result id or source for an entry about a minor's genome, on the page and for an agent, because an entry from an older version can hold those of a hidden result. The same holds for an entry about a source opened by its id, and for the entries about a deleted person, because their age is no longer known. The stored log keeps them. The ZIP archive of a minor follows the same rules: its log entries, its daily states and the error of a failed import hold no count, id or hash that comes from a hidden result. The answer to a retraction names only the findings that the rule shows; the hidden ones are retracted too. A gene without a call reads `none_or_withheld` for a minor (`no_visible_call` when an agent names the gene), because "no call in the file" would be untrue for a child whose call is hidden.
- The drug check of a minor leaves out a call that this rule withholds. Its gene then reads as one without a result.
- Shown to guardians: PGx (it guides children's prescriptions, for example TPMT/NUDT15 with thiopurines, CYP2C19 with PPIs), childhood-onset actionable findings, HLA, traits, each within the carrier rule above.
- Where a PGx result also implies carrier status (a nonfunctional `DPYD` allele), the PGx finding is shown as a drug response and the carrier finding stays withheld; no answer names the inherited condition or a carrier state ([mcp.md section 9.7](mcp.md#97-sensitive-categories-genome-gating-minors)).
- Raw lookups follow the same line: `lookup_variant` on a minor's position or region inside a sensitive gene (adult-onset facts sit there, rule 9 of section 2.2) or a carrier-panel gene, or within its flank (100 kb for a sensitive gene, 10 kb for a carrier-panel gene, section 6), returns `withheld_minor` and no genotype. A catalogued drug-response site that only the 10 kb flank covers answers, because it guides a child's prescriptions (section 6). These are fixed lists, the same for every minor, so the answer does not reveal which findings this child has ([mcp.md section 9.7](mcp.md#97-sensitive-categories-genome-gating-minors)).
- At 18, the person gets a notice that withheld results exist and decides about each reveal. Guardian access ends unless the person grants it again.

## 8. `check_drug`: PGx joined with meds and labs

```mermaid
flowchart LR
  Q[drug name] --> N[normalise: CPIC drug list + es/en aliases]
  N --> G[PGx facts for the drug's genes]
  N --> M[current medications]
  M --> PC[phenoconversion rules]
  G --> PC
  N --> L[drug-to-lab YAML]
  L --> LB[latest lab values with dates and flags]
  PC --> A[answer: guidance quoted, converted phenotype beside genotype phenotype, labs, limits]
  LB --> A
```

Steps:

1. Normalise the drug against the CPIC drug list (names and RxNorm ids from the CPIC API snapshot) plus our alias table (es/en first: "omeprazol", "codeína"). No match returns `drug_unknown`, never "no interaction".
2. Collect the PGx facts of the genes CPIC and DPWG tie to that drug, with confidence, and every gene the facts call `not_assessed`.
3. Phenoconversion against the current medication list, with CPIC's published rule for CYP2D6 (v0.1): a strong inhibitor sets the activity score to 0 (poor metabolizer), a moderate inhibitor multiplies it by 0.5. The converted phenotype is shown beside the genotype phenotype, never in place of it. CYP2C19, CYP2C9 and CYP3A have no CPIC conversion rule: the answer says "phenoconversion not computed" in v0.1, and from v0.3 it also names the inhibitor per gene. The inhibitor table is our own cited YAML built from the FDA table of clinical CYP inhibitors; CI cross-checks it against OwnGenome's `assets/pgx_inhibitors.tsv` so the two never drift.
4. Guidance text is quoted from the facts file for the genotype phenotype, from the source with the newest CPIC version when two sources carry it (section 4). When phenoconversion changes the phenotype, the CPIC recommendation for the converted phenotype comes from the bundled CPIC snapshot (CPIC content licence CC0, unverified), labelled as such.
5. Relevant labs from a cited YAML (`drug_labs.yaml`, drug to LOINC with reason): statins to CK and ALT, warfarin to INR. Latest value, date, the lab's own flag, and stale if outside the rule pack's recency window.
6. Answer wording: CPIC text with level and URL (DPWG text beside it from v0.3), then "discuss with your prescriber". Never "do not take".

Example: `check_drug("Sam Rivera", "codeine")`, Sam is CYP2D6 *1/*1 (activity score 2.0, normal metabolizer) and takes paroxetine:

```json
{
  "data": { "drug": "codeine", "genes": [ {
      "gene": "CYP2D6", "genotype_phenotype": "Normal Metabolizer", "activity_score": 2.0,
      "phenoconverted": { "phenotype": "Poor Metabolizer", "activity_score": 0, "by": "paroxetine (strong CYP2D6 inhibitor)", "rule": "CPIC opioid guideline" },
      "guidance": [ { "source": "CPIC", "level": "A", "for_phenotype": "Poor Metabolizer", "text": "<CPIC text, verbatim>", "origin": "cpic_snapshot", "url": "https://cpicpgx.org/guidelines/" } ],
      "confidence": "high", "src": "src_g9d1e" } ],
    "current_medications": [ { "name": "paroxetine", "src": "src_m51a0" } ],
    "labs": [] },
  "limitations": ["Phenoconversion uses the medication list as recorded; check it is current."],
  "not_assessed": [],
  "notice": "Discuss with your prescriber."
}
```

v0.1 ships all of the above: PGx facts, current medications (from FHIR/IPS, Apple Health and manual entry), relevant labs and the CYP2D6 phenoconversion rule. v0.3 widens it: supplements join the medication list, inhibitors are named per gene beyond CYP2D6, and DPWG text sits beside CPIC.

Gene x lab rules in the deterministic status use the same `related_loinc` links. Examples: LPA to Lp(a) ("never measured" is a status item once an LPA risk fact exists), SLCO1B1 decreased function on a statin to CK, G6PD deficiency to haemoglobin, TPMT or NUDT15 on a thiopurine to the blood count.

## 9. Reinterpretation alerts (v0.3)

```mermaid
flowchart TD
  W[weekly: fetch ClinVar GRCh38 VCF, read fileDate] --> X[compact table: VariationID, locus, CLNSIG, CLNREVSTAT, stars]
  X --> D[diff with previous release by VariationID]
  D --> T[for each changed record: tabix lookup in every active source]
  T -->|call_state alt| E[event on the fact, keep old and new release]
  T -->|ref / not_on_array / not_covered| Z[no event]
  E --> F{alert filter}
  F -->|upgrade to P/LP with >= 1 star<br/>downgrade of a shown P/LP<br/>change in an ACMG SF gene| AL[alert on the genome page and in get_health_status]
  F -->|other| S[silent event, listed in history]
```

- Event types: `upgraded_to_plp`, `downgraded_from_plp`, `stars_changed`, `became_conflicting`, `vus_resolved`, `new_assertion_on_carried_variant`. Each keeps both ClinVar releases and the fact's previous version.
- Each event stores the site and alleles of its ClinVar record. Withdrawing a finding takes the events of the finding's own variant out of the history, and a restore brings them back; other events in the same gene stay. An older event with no stored position can stay in the list after its finding is withdrawn, until the next comparison stores it, or for good if ClinVar dropped the record. The sensitive and minor rules apply to such an event as to any other.
- The diff is a lookup over the person's own calls, not re-annotation: no VEP, no BAM. Chip sources get the same diff; their events inherit `unconfirmed` and read "worth a clinical test", not an alarm.
- The switch for sensitive results applies to alerts: while it is off, the alert of an adult's sensitive result shows as "a withheld result changed".
- **Two readings of one change (#600).** Every record is compared twice, for a person of any age. One comparison takes all findings together: it is the reading of a person of age. The other takes only the findings that show, without what is known of a finding that the minor rule keeps back: it is the reading of a minor's guardians. When both say the same, one event serves every reader. When they differ, both are stored and `genome_event_reader` says who reads which. A reader never has both. The lists show one line per genome file, record and release, the one with an alert first. The rule of who reads an event is in one place (`clinvar::other_reader_sql`), and the list of changes, the agent's list, the alert and the ZIP archive all use it. Every event has its mark there. An event of this version without one is a fault: it shows to no guardian, and the app logs it.
- **Each reader has their own alert (#600).** The guardians of a minor and the person of age each have their own review item for a change. `clinvar_alert` says whose it is, and a reader has at most one that counts per record and release. Closing one says nothing of the other: when the guardians dismissed theirs, the person still has their own, open, on the day they come of age. The guardians' alert tells of the first change that they can read now: a current file before a replaced one, a genome file before a chip, then the oldest. When they can no longer read that change, or its file is retracted, the alert moves to the next one. Only the file and the change that it names are altered: a closed alert stays closed, with its decision and its note, and no new notice goes out. The person's alert is made of a new change alone, also while the minor rule applies, and it moves only when its file is retracted. If no other file has the change of a retracted file, the alert closes and does not count any more, so a new file with that change raises one again. A minor with a login of their own reads as their guardians do.
- **When the alerts are brought in line.** One function (`clinvar::settle`) does it, at the end of a comparison, a retraction, a withdrawal, a restore, the check of the stored flags at start and a change of the age of majority. Two of these for one person never overlap: either they hold the person's row `FOR NO KEY UPDATE`, or in share mode together with an own lock for the ClinVar alerts of that person (`lock_set.rs`, step 0). It locks all alerts of the person, ascending, before it reads which are open, so a decision made meanwhile stays. All its questions about withdrawals ask for one instant, read from the clock at its start. So the withdrawal or the restore of its own transaction counts, which the start time of the transaction would miss.
- **What waits during a withdrawal.** A record that only withdrawn findings cite is not told. The class known before it waits, and the first comparison after the restore uses it. For all findings together, `clinvar_withdrawn_baseline` holds one waiting class per record. `clinvar_finding_baseline` holds one per finding and record. No row depends on the age of the person or on which finding shows today, so a birthday, a new age of majority, a withdrawal, a restore or the check at start changes nothing that is stored.
- **The access log.** The stored log does not change. The log page and the ZIP archive show each entry with its action and time, and leave out the id of an event version that a reader of this age cannot open. No other id takes its place.
- **The start of the comparison for a minor.** `clinvar_finding_state` has a row for each release that this version compared. When the last release compared has none, an older app compared it. For a person of age, the comparison goes on from the stored rows, as without an upgrade: they get no alert and no new entry from the start, and the report of the run counts none. What the start tells is stored for the guardians alone, for the case that somebody counts as a minor again. For the guardians of a minor, the comparison starts with the next check. It compares each finding that shows with the genome file and tells the differences that have an alert, once. Then it stores its rows, and the next release is compared as always. The start reads neither the older rows nor the older alerts. No genome waits: one without a calls file is compared too.
- **The changes and alerts of an older app.** A change that this version stores has a mark in `genome_event_reader`. A change without one is from an older app, and so is one that migration 1929 marks as `older`. The migration gives every alert on file to the person, and an alert without a row in `clinvar_alert` is the person's too. Once the person is of age, they read those with their alerts, as they were. The guardians of a minor do not: no list, count, single alert, decision or archive has them. It is decided on each read, so it holds from the migration on and also after a restore of an older backup. Nothing stored is deleted.
- **When the start runs.** Migration 1929 makes the ClinVar check due in each household with a genome that was compared. If ClinVar has no newer release, the start compares the release that the older app compared last. Release numbers alone then do not tell an older change from a new one, so the mark is part of the rule wherever a change is looked up. For a person of age, the same release once more changes nothing. A comparison that fails is not the start: it stores no row of the start, and the next check tries again. Each genome is stored in one transaction, so one that fails does not hold up another one. A genome file that starts later than another one of the same child adds its difference to the list. It raises no alert when the newest alert of the record that the guardians have since the upgrade says the same class, open or dismissed. The same holds for a finding that was withdrawn at the start of its file and is compared with the genome file after the restore. What the guardians are told while the person is a minor becomes the person's too, with an alert of their own, unless their last one for this record and file says the same class.
- **What the guardians read of the start.** The Genome page shows one line with each such genome, from the upgrade on. Before the start it says that alerts from before the upgrade are not shown, that this lasts until a release has been compared, that older alerts may appear again then, and what to do if no release arrives: an owner or guardian of the household switches the weekly check on in Settings, where a server without internet also gets the path of a ClinVar file. A server that gets no release keeps that line. It depends on the state of the comparison alone, never on whether there are older alerts. After the start it says that the changes are compared anew from the release of that day, and that the present findings are in the list. Both lines are the same for every minor, and neither has a count. The API and the agents have them as `starts_next` and `starts_release`. Both need `read:genome`. A person or an agent without it no longer sees the older alerts either and is not told, because the line would say that there is a genome file. A person of age has neither, because their comparison went on. A genome that is imported after the upgrade has neither: it reads "Awaiting comparison", and its first release is compared with the genome file, as always. A genome whose last comparison failed also says what to do about its file.
- **The rating before the start.** The list of findings shows the ClinVar rating of the genome file, and says so to every reader. Later changes are in the ClinVar history. The agents also get the newest class of a finding, as `clinvar_now`. Until the start, no finding of a minor has it, with or without a calls file. From the start on, it follows the rule for every release.
- **What the start does not tell.** A change without an alert between the last release of the older app and the start is not told to the guardians. A record that the first release does not have, of a finding that is not withdrawn, is new when it comes back. A finding that is withdrawn at the start keeps the class of the genome file, and its difference is told after its restore. The person of age reads every line that is on file.
- **What the migration changes on file.** Two kinds of rows of an older app. A waiting row that says a release did not have the record gets the class and the place of the change that is on file for that release. A change that calls a record new, where an upgrade to P/LP of the release before is on file with its alert, reads as a downgrade for the person of age, with one alert, whatever genome files have it. All other rows stay as they are.
- **A record with two rows.** A release can have one record number at two variants, or twice at one. For the findings that show, and for each finding kept back, the row at the variant of a finding counts first, then the class that says more (P/LP, conflicting, VUS, other, benign), then the stars. The order in the file never counts for the guardians. For all findings together, the reading of a person of age, the row that comes first in the release counts. The findings that show and all findings together each have their own row. The snapshot keeps the one of the findings that show, and the class of the other row waits as a baseline for one release. When only findings kept back name the record, the snapshot keeps their row, and no row counts for the findings that show, also when the raw calls have the record at another variant. When the rows do not agree, the current class is given only to a finding at the variant of the row that was kept. Another finding with the same number gets none. The guardians of a minor read a current class only from a file that has a finding that shows at that variant. The raw calls of another file alone do not count.
- When several findings of a minor cite the same record and at least one shows, only the ones that show decide what the guardians read: the old class, the flags and the alert. Each finding that is kept back has its own change on file, which the guardians get when that finding shows. A finding that is kept back neither stops that alert nor adds one, and the guardians get no line for its own change. A record that the person has only through a finding that is kept back counts as that finding's, also when one that shows names it. Its page still shows the current class from the release once the person is of age. If only findings kept back cite the record, the event comes from them and is kept back too.
- **A guardian reads a change only when a finding that shows supports it.** That finding is the one the change was told of, or it cites the record or the variant. The raw calls alone do not count. It is decided on each read (`withdrawal::supported_until_retracted_sql`), nothing stored changes, and the person reads these changes and has their alerts once they are of age. A finding still counts after its file was retracted, so a closed alert stays readable, and each list decides whether it has the changes of a retracted file. **Cost:** the guardians get no alert when ClinVar reclassifies a variant that only the raw calls have.
- A minor's alert about a change that the minor rule keeps back does not show at all: not in the inbox, not in a count, and its id gets the answer of an id that does not exist. The guardian could not act on it, and the alert itself would say that the child has a hidden result (section 7). The alert stays stored and nothing is deleted. The rule is checked on each read, so it also covers alerts raised before it. The person has their own alert of that change, which shows by the normal rules when they come of age. The guardians have one when another file of the person that is not retracted has the same change and the rule lets that change show. It stays when that file is replaced by a newer one. A downgrade of a finding that is kept back raises no alert while the person is a minor, and none later: it is an entry in the list of changes once they are of age.
- CPIC and PharmCAT: a weekly check of CPIC API guideline dates and PharmCAT releases marks affected PGx facts `stale` with the release that superseded their `db_versions`. OwnHealth does not re-run PharmCAT; the page names the OwnGenome steps to re-run (7, 27, 36). The same holds for VEP, PCGR, IPD-IMGT/HLA and PGS Catalog updates.
- Re-run ingest: a new facts file for an existing source supersedes the old one; OwnHealth diffs facts by `id` (added, removed, value changed, evidence or confidence changed) and writes events with the same filter. We do not need OwnGenome's `_delta.json` for this.
- The weekly fetch is the inbox source kind `clinvar`, one per household: it streams NCBI's GRCh38 weekly VCF to a temporary file, diffs that household's genomes and deletes the file. The request carries no personal data. It is on by default once the household has a genome (the demo never turns it on), switched in Settings, and its health shows on the Inbox screen. A server without internet sets a local `.vcf` or `.vcf.gz` path (bgzipped or plain gzip), which is read and never deleted. A household without a genome downloads nothing. The API refuses a second ClinVar source for a household, and refuses to delete one: off stays off. A failed fetch tries again after 1 hour, then 2, 4 and so on up to 64 hours, never later than the next weekly run.
- OwnHealth only diffs and shows. A reclassified call is made again by OwnGenome (`bin/og recheck --sample <name> --rerun`); the history on the Genome page says so.
- External notification channels (ntfy, email) come in v2; until then alerts surface in the UI and in `get_health_status`.

## 10. Family and cascade view (v0.3)

Each relative's genome stays in their own profile. Nothing crosses profiles without a grant from the profile owner, and the view never reveals that a relative has genome data they did not share.

- **Carrier couple screen.** When two profiles are partners in the pedigree and both granted `carrier` to each other, OwnHealth joins their carrier facts by gene: shared AR gene (1 in 4 per pregnancy when both heterozygous), X-linked findings from either partner, and one-partner-only genes. The join covers whatever the facts hold, including SMN1 copy loss and repeat carriers from WGS. Each row carries residual-risk text: a chip or an unassessed gene in the partner means "not detected" is not "not a carrier". A structural finding that the dataset's stored file holds but that an older OwnHealth never read (it predates `structural_facts`) makes that partner's side "not assessed" with a hint to import the file again, never "not detected"; the screen also says so when no row names the gene, and such a finding in a sensitive gene withholds its row as a read one would. A current dataset whose stored file is lost or no longer parses may hold such findings in any gene, so every gene without a finding on that side reads "not checked" with the same hint, never "not detected", and no 1 in 4 figure rests on that side; the screen says the file cannot be read. The same holds for a carrier gene where the file holds an unread finding. Everything one answer shows, for both partners, is read from one read-only repeatable-read snapshot. The page recommends a clinical carrier test and genetic counselling before any reproductive decision.
- **Cascade.** A P/LP finding (`monogenic_pathogenic`, `acmg_sf`) in Alex lists first-degree relatives from the pedigree with "cascade testing is usually offered to relatives". If Carmen Ortega (parent) granted `cascade` to Alex, the row shows only Carmen's call_state at that one variant (`alt`, `ref`, `not_on_array`, `not_covered`), never her other findings. Relatives without a profile can hold a manually entered result from a clinical report, with the document as `src`.
- **Relatedness QC (v2).** Fingerprints of family profiles are compared at import; a parent-child pair sharing almost no alleles is flagged for review, not silently linked.
- **Minors in the family.** Lucía Rivera (child) is never included in a carrier join or cascade row until she is 18.

## 11. Exports

- **FHIR Genomics Reporting IG STU3 (v3.0.0, FHIR R4)**, from the UI only, never over MCP. Mapping: the source becomes `GenomicReport` + `GenomicStudy`; each variant a `Variant` Observation (ClinVar VariationID and VRS in `variation-code`); P/LP a `DiagnosticImplication`; PGx diplotypes a `Genotype` Observation; drug guidance a `TherapeuticImplication`. PRS, traits and ancestry have no fitting profile and are left out of the export by default. Phase: v2.
- **Phenopackets v2** (ISO 4454:2022): moonshot, for sending a case with HPO terms and family to a rare-disease clinic.
- The doctor summary (v0.3) prints the actionable PGx and HLA results of level E1 or E2. Sensitive findings of these levels print only when the box for sensitive findings is ticked for that print and the reader may see them, never for a minor. No other finding prints. A finding that is hidden by default never prints, and neither does a site that was not read.

## 12. What we will not do

- Diagnose, or turn a finding into an instruction. PGx quotes CPIC/DPWG and says "discuss with your prescriber".
- Show an E4 claim (MTHFR "methylation", diet panels, CYP1A2 heart risk, education PRS) without its evidence badge and the reason it is not supported. They are hidden by default.
- Run genome engines in the app: no variant calling, imputation, PharmCAT, HLA typing or PRS computation.
- Upload genotypes anywhere. Imputation servers stay an opt-in inside OwnGenome; remote rsID lookups are off.
- Show a percentile for a PRS whose coverage is below 75% or whose ancestry is outside the evaluation set: the answer is "not interpretable for this person". Of its value, the answer gives only the score, the groups it was compared with and evaluated in, and its match rates. That is a list of what stays, each key only in its own form (a group is a code of two or three capitals, a match rate a number, a name a text of 200 characters at most), so a position under a new key, or inside a known one, stays out too. The condition keeps its name, its MONDO id and its inheritance. The file's own words on it (summary, limitations, drug_guidance, evidence.native, confidence.basis) stay out as well, because they can quote the rank; the levels of evidence and confidence stay. A `most_similar_pop` of `reference`, or an empty one, means that the group is not known, so such a score is refused, and the word is never shown as a population.
- Turn a `z_norm2` into a percentile. `percentile` is the rank among the reference samples of the most similar group, and `z_norm2` is the score adjusted through the ancestry components: two different statements. The page calls the first one a group rank, with the group and the confidence beside it, and the printed doctor summary shows the confidence beside the rank too.
- Use chip HLA tags for prescribing, or read a negative chip as reassurance.
- Read health meaning into haplogroups, or use SNPedia text (CC BY-NC-SA).
- Offer Beacon or htsget endpoints; a family has no use for them and they add attack surface.
- Let an agent import, change, delete or export genome data.

## 13. Phases

| Phase | Genome work |
|---|---|
| v0.1 | OwnGenome facts step (separate repo); schema `ownhealth.genome-facts/v1` in this repo; ingest with validation, sha256 and fingerprint checks; VCF copied into blob storage; genome page with categories, coverage strip, sensitive locks; `get_genome_findings`, `lookup_variant`, `check_drug` (PGx + current medications + labs, CYP2D6 phenoconversion); consent settings (UI and agents); minors gating; audit |
| v0.3 | OwnGenome chip mode with local Beagle; ClinVar weekly diff and alerts; CPIC/PharmCAT staleness; `check_drug` widened (supplements, inhibitors named per gene, DPWG); carrier couple screen and cascade view; doctor summary PGx block |
| v1.0 | per-profile data keys so a genome can be crypto-shredded; break-glass rules for genome data (sensitive facts excluded) |
| v2 | FHIR Genomics Reporting IG export, from the UI only; relatedness QC across family profiles |
| Moonshot | Phenopackets v2 export; research donation with explicit consent |

## 14. Open decisions

1. **Facts producer timing.** OwnHealth v0.1 genome work needs the OwnGenome facts step. If that step slips, OwnHealth has nothing to ingest, and parsing OwnGenome's TSVs inside OwnHealth would break "OwnHealth only ingests". Proposal: block v0.1 genome work on the OwnGenome step.
2. **Schema file licence.** The schema lives in an AGPL repo, but GPL and MIT producers must emit it. Proposal: license `schemas/genome-facts.v1.json` CC0-1.0.
3. **Age of majority.** 18 by default, configurable. Spain gives some health autonomy from 16 (unverified for genetic results). Open: whether the setting is per household or per profile.
4. **Reference mode for large files.** v0.1 copies the VCF, gVCF and indexes into the blob store. A 3 to 10 GB gVCF copied this way doubles disk use. Open: a later "reference mode" that verifies the sha256 at registration and weekly instead of copying.
5. **Chip-only users.** Chips go through OwnGenome, which needs Docker and its reference bundle, so a chip-only user has to install OwnGenome. Accept, or ship a small OwnGenome chip-mode image in an opt-in compose profile (still a separate GPL process, outside the app)?
6. **Unverified facts to check before fixtures ship:** coordinates in section 2.3, PGS000018 as the CAD score, LOINC 10835-7 and 43583-4 for Lp(a), ClinVar 7105 stars, Beagle and CPIC licences, the FDA inhibitor classes used in examples, the `ref_rsid` row count.

Decided: a sensitive genome fact reaches an agent only when the profile's `genome.sensitive.agents` switch is on and the token has both `read:genome` and `read:sensitive` ([mcp.md section 9.7](mcp.md)). Carrier status is withheld for minors (section 7), and the FHIR Genomics Reporting export ships in v2.

## Sources

https://github.com/GeiserX/OwnGenome
https://hl7.org/fhir/uv/genomics-reporting/STU3/
https://www.ga4gh.org/product/variation-representation/
https://phenopacket-schema.readthedocs.io/
https://pharmcat.clinpgx.org/faqs/
https://pharmcat.clinpgx.org/using/Outside-Call-Format/
https://api.cpicpgx.org
https://cpicpgx.org/guidelines/
https://search.clinicalgenome.org/kb/genes/acmgsf
https://ftp.ncbi.nlm.nih.gov/pub/clinvar/vcf_GRCh38/
https://pgsc-calc.readthedocs.io/en/latest/explanation/geneticancestry.html
https://imputationserver.sph.umich.edu/
https://statgen.github.io/tis-v2-docs/imputation/reference-panel/
https://www.fda.gov/drugs/drug-interactions-labeling/healthcare-professionals-fdas-examples-drugs-interact-cyp-enzymes-and-transporter-systems
https://pubmed.ncbi.nlm.nih.gov/33589468/
https://pubmed.ncbi.nlm.nih.gov/23288205/
https://pubmed.ncbi.nlm.nih.gov/40568962/

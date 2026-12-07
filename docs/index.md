---
hide:
  - navigation
---

# OwnHealth { .oh-visually-hidden }

![OwnHealth](images/banner.svg)

<div class="oh-hero" markdown>
<div markdown>
<p class="oh-hero__title">The health data layer you own</p>

Labs, records, wearables and genome in one self-hosted store, with a web dashboard and an MCP server for your own agent.

<span class="oh-status">1.0.5 · AGPL-3.0-or-later</span>

[Quick start](quickstart.md){ .md-button .md-button--primary }
[MCP tool reference](mcp-tools.md){ .md-button }
</div>
<div markdown>
![Health at a glance: the household and one card per body system for Alex, of the synthetic Rivera family](images/screenshots/dashboard.png)
</div>
</div>

<p align="center">
  <a href="https://github.com/GeiserX/OwnHealth/blob/main/CHANGELOG.md"><img alt="Version" src="https://img.shields.io/github/v/tag/GeiserX/OwnHealth?style=flat-square&label=version"></a>
  <a href="https://hub.docker.com/r/drumsergio/ownhealth"><img alt="Docker Pulls" src="https://img.shields.io/docker/pulls/drumsergio/ownhealth?style=flat-square&logo=docker"></a>
  <a href="https://github.com/GeiserX/OwnHealth/stargazers"><img alt="GitHub Stars" src="https://img.shields.io/github/stars/GeiserX/OwnHealth?style=flat-square&logo=github"></a>
  <a href="https://github.com/GeiserX/OwnHealth/blob/main/LICENSE"><img alt="License: AGPL-3.0-or-later" src="https://img.shields.io/github/license/GeiserX/OwnHealth?style=flat-square"></a>
</p>

---

## Why it exists

Your health data sits in lab portals, PDFs, phone apps and a genome file, often from more than one country. OwnHealth puts it in one store on a machine you run. Each value stays linked to the page it came from. Your own agent can read the store over MCP, and every answer cites its source.

There is no AI model inside OwnHealth and no account with anyone. The agent is yours, and it sees only what its token allows.

## What it does

- One profile per person, and one dashboard for the household. Each body system shows OK, Watch, Out, Stale or No data.
- Reads lab PDFs into values you can trend. A value it is not sure of waits in a [review queue](quickstart.md#3-import-a-lab-report).
- Takes data from a mailbox, a watched folder, Paperless-ngx, a phone, FHIR and IPS bundles, Apple Health, Gadgetbridge and Nightscout. The [recipes](recipes/README.md) set up each one.
- Shows genome findings from [OwnGenome](https://github.com/GeiserX/OwnGenome) next to your medicines and labs, and quotes the CPIC guideline for a drug.
- Runs published [calculators](calculators/README.md) (eGFR, FIB-4, HOMA-IR, SCORE2, PREVENT) with their citations, or says why one does not apply.
- Serves an [MCP server](mcp-tools.md) with 10 tools, scoped per person and per token.

## What it looks like

These screens come from the running app with its demo household, the synthetic Rivera family.

<div class="oh-gallery" markdown>
<figure markdown>
![LDL cholesterol from 2021 to 2026, the usual level, the medicines taken, and every measurement with its source](images/screenshots/biomarker.png)
<figcaption>A marker over the years</figcaption>
</figure>
<figure markdown>
![A lab page with the read values boxed, and the extracted rows waiting for review](images/screenshots/import-review.png)
<figcaption>Import and review</figcaption>
</figure>
<figure markdown>
![A drug check that quotes the CPIC guideline for a CYP2C19 genotype, next to the current medicines](images/screenshots/drug-check.png)
<figcaption>Drug check</figcaption>
</figure>
<figure markdown>
![The household: members, roles and the grants between them](images/screenshots/family.png)
<figcaption>The family</figcaption>
</figure>
<figure markdown>
![Tokens with their scopes, the claude mcp add command and the audit log](images/screenshots/mcp-access.png)
<figcaption>MCP and access</figcaption>
</figure>
<figure markdown>
![Visits, labs, medicines and vaccines on one timeline, filterable by country](images/screenshots/timeline.png)
<figcaption>Timeline</figcaption>
</figure>
</div>

On a phone:

<div class="oh-gallery" markdown>
<figure markdown>
![Health at a glance on a phone](images/screenshots/dashboard-mobile.png)
<figcaption>Health at a glance</figcaption>
</figure>
<figure markdown>
![Import and review on a phone: the extracted rows and their reasons](images/screenshots/import-review-mobile.png)
<figcaption>Import and review</figcaption>
</figure>
<figure markdown>
![LDL cholesterol over the years on a phone](images/screenshots/biomarker-mobile.png)
<figcaption>A marker over the years</figcaption>
</figure>
</div>

## Start in ten minutes

You need Docker with Compose v2. Clone the repository, fill four secrets in `.env`, and run `docker compose up -d`. Open http://localhost:8080, register a passkey, and drop a lab report PDF on **Import & review**. The [quick start](quickstart.md) has every command, and a demo family to look around with first.

## What it does not do

- It does not diagnose. It keeps records and shows values with the formulas and sources they come from.
- It does not tell anyone what to take or stop. A pharmacogenomic result quotes the published guideline and links it.
- It has no cloud of its own. The app listens on `127.0.0.1` until you put a reverse proxy in front. An agent you connect over MCP sends what it reads to that agent's model provider, so pick one you trust with medical data.

## Privacy and security

Logins use passkeys. Every read through MCP goes to an append-only audit log. A token reaches only the people and the kinds of data you pick, and free text from a document reaches an agent marked as untrusted. [Security, privacy and regulation](design/security-privacy.md) says what we protect, and from whom.

## Every page

- **Get started:** [Quick start](quickstart.md), [Upgrading](https://github.com/GeiserX/OwnHealth/blob/main/UPGRADING.md) (the steps for every release), [Recipes](recipes/README.md) ([email](recipes/email.md), [Paperless-ngx](recipes/paperless-ngx.md), [scanner to folder](recipes/scanner-to-folder.md), [Health Auto Export](recipes/health-auto-export.md), [Gadgetbridge](recipes/gadgetbridge.md), [Nightscout](recipes/nightscout.md), [iOS Shortcut](recipes/ios-shortcut.md), [claude.ai connector](recipes/claude-connector.md)), [Agent-assisted extraction](agent-extraction.md).
- **Reference:** [MCP tools](mcp-tools.md), [Calculators](calculators/README.md) ([eGFR](calculators/ckd-epi-2021.md), [FIB-4](calculators/fib-4.md), [HOMA-IR](calculators/homa-ir.md), [SCORE2](calculators/score2.md), [PREVENT](calculators/prevent.md), [RCV](calculators/rcv.md), [baseline](calculators/baseline.md)), [Guideline files](guidelines.md), [OCR benchmark](ocr-benchmark.md).
- **How it works:** [architecture](design/architecture.md), [ingestion](design/ingestion.md), [connectors](design/connectors.md), [MCP design](design/mcp.md), [genome data](design/genomics.md), [security and privacy](design/security-privacy.md).

## Getting help

- Something broken: open an [issue](https://github.com/GeiserX/OwnHealth/issues) with synthetic data only.
- A security problem: follow the [security policy](https://github.com/GeiserX/OwnHealth/blob/main/SECURITY.md), never a public issue.
- What changed: the [changelog](https://github.com/GeiserX/OwnHealth/blob/main/CHANGELOG.md). What comes next: the [roadmap](https://github.com/GeiserX/OwnHealth/blob/main/docs/ROADMAP.md).

## Useful tools & discounts

Looking for a 30X WGS kit (10% off with code `OWNGENOME` or `SERGIO`) or encrypted off-site storage for your health files? See [Tools & Discounts](tools.md).

## License

OwnHealth is released under the [AGPL-3.0-or-later](https://github.com/GeiserX/OwnHealth/blob/main/LICENSE) license.

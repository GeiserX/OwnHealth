<script lang="ts">
	import { appForm } from '#lib/actions/appForm';
	// Mockup screen #genome: findings imported from OwnGenome, with evidence levels, call_state, and
	// sensitive findings behind the profile's consent switch. OwnHealth runs no genome engine.
	import '#lib/components/pages2/pages2.css';
	import { dismissReview, getGenomeFiles, getGenomeView, getGenomeWithdrawn, listReview, lookupVariant, restoreGenomeFinding, setGenomeConsent, withdrawGenomeFinding } from '#lib/api';
	import type { GenomeFiles, GenomeFindingFull, GenomeView, GenomeWithdrawn, GenomeWithdrawnItem, PgxStale, ReviewItem } from '#lib/api/types';
	import NotReady from '#lib/components/pages1/NotReady.svelte';
	import SourcePanel from '#lib/components/pages1/SourcePanel.svelte';
	import { openSource } from '#lib/components/pages1/source.svelte';
	import { errText, Loader, tf, tp } from '#lib/components/pages1/util.svelte';
	import ConfirmRow from '#lib/components/ConfirmRow.svelte';
	import CoupleCarrierCard from '#lib/components/CoupleCarrierCard.svelte';
	import GenomeComparisons from './GenomeComparisons.svelte';
	import comparisonWords from './comparison-words.json';
	import { ApiError } from '#lib/api/core';
	import { focusOnOpen } from '#lib/actions/focusOnOpen';
	import HlaFileText from '#lib/components/HlaFileText.svelte';
	import { day, plain } from '#lib/components/pages2/fmt';
	import { withStepUp } from '#lib/components/pages2/stepup.svelte';
	import { fmtNum, i18n, t, type Key } from '#lib/i18n/index.svelte';
	import { dataSize, datasetsWithFiles, draftAfterSubmit, findingTexts, genomeEmpty, genomeQuery, gridCall, groupHla, hlaConditions, hlaFileNotes, hlaMarkerText, hlaMoreInOwnGenome, hlaResult, hlaTyping, limitLines, lookupKey, releaseParts, resultCell as resultCellOf, svNote, type HlaMarker } from '#lib/logic/genome';
	import { page } from '$app/state';
	import { tick, untrack } from 'svelte';
	import { reinterpText } from '#lib/logic/inbox';
	import { app, currentProfile } from '#lib/state/app.svelte';

	const OWNGENOME = 'https://github.com/GeiserX/OwnGenome';

	function tileDetail(tile: GenomeView['tiles'][number]): string {
		if (tile.genes === undefined) return tile.detail;
		const parts = [tile.actionable ? tp('i2_actionable', tile.actionable) : '', tile.genes, tile.hidden ? tp('h1_hidden', tile.hidden) : ''];
		return parts.filter(Boolean).join(' · ');
	}
	const prof = $derived(currentProfile());
	const gen = new Loader<GenomeView>();
	const alerts = new Loader<ReviewItem[]>();
	// Findings the person withdrew as known to be wrong: listed apart, with the reason, and restorable.
	const wd = new Loader<GenomeWithdrawn>();
	// The open withdrawal form, kept with the profile it was opened for: a profile switch closes it, so a
	// reason written about one person's finding is never submitted on another's with the same fact id.
	let withdrawing = $state<{ slug: string; id: string } | null>(null);
	let wdReason = $state('');
	let wdBusy = $state(false);
	const files = new Loader<GenomeFiles>();
	const withFiles = $derived(datasetsWithFiles(files.data?.datasets));
	let actionError = $state<string | null>(null);
	let lookupOpen = $state(false);
	let rsid = $state('');
	// The profile the last lookup was asked for: its answer shows only while that profile is open.
	let lookedUp = $state<string | null>(null);
	// The answer of GET /genome/variant, as far as this page shows it; the whole answer stays under 'Raw'.
	type Call = { source?: string; assay?: string; call_state?: string | null; genotype?: string | null; zygosity?: string | null; dp?: number | null; gq?: number | null };
	type Lookup = {
		variant?: { chrom?: string; pos?: number; ref?: string; alt?: string; rsid?: string; gene?: string | null };
		calls?: Call[];
		cited_by_findings?: string[];
		limitations?: string[];
		limitation_codes?: string[];
	};
	const lookup = new Loader<Lookup>();
	function runLookup(slug: string, id: string) {
		lookedUp = slug;
		lookup.run(() => lookupVariant(slug, id) as Promise<Lookup>, lookupKey(slug, id));
	}
	// A lookup's limitation in the reader's language by its code; the server's sentence when it has none.
	const limText = (L: Lookup, i: number, text: string) => {
		const k = 'g_lim_' + (L.limitation_codes?.[i] || '-');
		return t(k) === k ? text : t(k);
	};
	// The fix of a refused lookup in the reader's language when we have one for its code.
	const fixText = (e: ApiError) => {
		const k = 'err_' + (e.code ?? '') + '_fix';
		return t(k) === k ? e.fix : t(k);
	};
	// Revealing sensitive findings widens what is on screen: it asks once, inline.
	let revealing = $state(false);

	function load() {
		const slug = prof?.slug;
		if (!slug) return;
		if (withdrawing && withdrawing.slug !== slug) {
			withdrawing = null;
			wdReason = '';
		}
		gen.run(() => getGenomeView(slug, i18n.lang), slug);
		alerts.run(async () => (await listReview({ status: 'open', profile: slug, kind: 'genome_reinterpretation' })).items, slug);
		files.run(() => getGenomeFiles(slug), slug);
		wd.run(() => getGenomeWithdrawn(slug), slug);
	}

	const drafting = (id: string) => !!withdrawing && withdrawing.slug === prof?.slug && withdrawing.id === id;

	function openWithdraw(id: string) {
		const slug = prof?.slug;
		if (!slug) return;
		withdrawing = { slug, id };
		wdReason = '';
		actionError = null;
	}

	async function withdraw(id: string) {
		const slug = prof?.slug;
		if (!slug || !wdReason.trim() || !canWrite || !drafting(id)) return;
		actionError = null;
		wdBusy = true;
		// this submission owns only the draft open now; one opened while it runs stays open
		const draft = withdrawing;
		try {
			await withdrawGenomeFinding(slug, id, wdReason.trim());
			if (draft) withdrawing = draftAfterSubmit(withdrawing, draft);
			if (lookedUp === slug) {
				lookup.clear();
				lookedUp = null;
			}
			load();
		} catch (e) {
			actionError = errText(e);
		} finally {
			wdBusy = false;
		}
	}

	// Names the withdrawal on screen: if someone has since withdrawn the finding again, the server refuses.
	async function restore(w: GenomeWithdrawnItem) {
		const slug = prof?.slug;
		if (!slug) return;
		actionError = null;
		try {
			await restoreGenomeFinding(slug, w.fact_id, w.withdrawal_id);
			if (lookedUp === slug) {
				lookup.clear();
				lookedUp = null;
			}
			load();
		} catch (e) {
			actionError = errText(e);
		}
	}
	$effect(() => {
		void prof?.slug;
		void i18n.lang;
		load();
	});

	async function consent(ui: boolean) {
		const slug = prof?.slug;
		if (!slug) return;
		actionError = null;
		try {
			await withStepUp(() => setGenomeConsent(slug, { ui }));
			revealing = false;
			load();
		} catch (e) {
			actionError = errText(e);
		}
	}

	async function markRead(id: string) {
		actionError = null;
		try {
			await dismissReview(id, 'read');
			load();
		} catch (e) {
			actionError = errText(e);
		}
	}

	const g = $derived(gen.data);
	const ds = $derived(g?.dataset ?? null);
	const v = (f: GenomeFindingFull, k: string) => f.value?.[k] as string | number | boolean | string[] | undefined;
	function variantCell(f: GenomeFindingFull & { hla_markers?: HlaMarker[] }): string {
		if (f.category === 'prs') return String(v(f, 'pgs_id') ?? '');
		if (f.hla_markers) return f.hla_markers.map((m) => m.marker).join(', ');
		if (f.category === 'hla') return String(v(f, 'marker') ?? '');
		const ids = f.variants?.length ? f.variants.map((x) => x.rsid).filter(Boolean) : [f.rsid];
		return [ids.join(', '), f.hgvs].filter(Boolean).join(' · ');
	}
	const resultCell = (f: GenomeFindingFull) => resultCellOf(f, t, tf, fmtNum);
	// One table row per HLA gene: OwnGenome writes one finding per tested allele with the same typing.
	const rows = $derived(groupHla(g?.findings ?? []));
	const rowResult = (f: GenomeFindingFull & { hla_markers?: HlaMarker[] }) =>
		f.hla_markers ? hlaResult(v(f, 'alleles') as string[] | undefined, f.hla_markers, t) : resultCell(f);
	// The finding a withdraw button acts on: each tested allele of an HLA row is its own finding.
	const wdTargets = (f: GenomeFindingFull & { hla_markers?: HlaMarker[] }) =>
		f.hla_markers && f.hla_markers.length > 1 ? f.hla_markers.map((m) => ({ id: m.id, label: m.marker.replace(/^HLA-/, '') })) : [{ id: f.id, label: '' }];
	const hlaMore = $derived(hlaMoreInOwnGenome(g?.findings ?? []));
	function noteCell(f: GenomeFindingFull): string {
		const parts = [f.evidence_native, f.clinvar ? `VariationID ${f.clinvar.variation_id}` : null, f.drugs?.length ? f.drugs.join(', ') : null];
		return parts.filter(Boolean).join(' · ');
	}
	const conf = (c: string) => (c === 'high' ? 'p-ok' : c === 'medium' ? 'p-watch' : c === 'low' ? 'p-stale' : 'p-out');
	const sub = $derived.by(() => {
		if (!ds || !prof) return prof?.display_name ?? '';
		return [prof.display_name, [ds.assay.toUpperCase(), ds.mean_depth ? `${Math.round(ds.mean_depth)}×` : null].filter(Boolean).join(' '), ds.build].join(' · ');
	});
	// Use the comparison release for the genome shown in the overview.
	let comparisonRelease = $state<{ source: string; date: string } | null>(null);
	const clinvarNow = $derived(comparisonRelease?.source === ds?.src ? comparisonRelease?.date ?? null : null);
	const subTail = $derived(ds ? [...releaseParts(ds.db_versions, clinvarNow), `${t('i2_ingested')} ${day(ds.imported_at)}`].join(' · ') : '');
	const sensitiveShown = $derived((g?.findings ?? []).filter((f) => f.sensitive));
	// The server's limitation codes in the reader's language; an unknown code keeps the server's text.
	const limits = $derived(limitLines(g?.limitations ?? [], g?.limitation_codes, tf));
	// A dataset whose findings were all retracted (or never had any) reads as no genome data at all.
	// A call the grid shows below the table's evidence level still counts as data.
	const empty = $derived(!!g && genomeEmpty(g, !!ds));
	const denied = $derived(gen.error instanceof ApiError && gen.error.status === 403);
	const canRaw = $derived(prof?.scopes.includes('read:genome_raw') ?? false);
	// Withdrawing a finding changes the record: not for a viewer, never from a token session.
	const canWrite = $derived(!!prof && prof.role !== 'viewer' && app.me?.auth.kind !== 'token');
	const catLabel = (c: string) => (t('i2_cat_' + c) === 'i2_cat_' + c ? c : t('i2_cat_' + c));
	const findingById = (id: string) => g?.findings.find((f) => f.id === id) ?? null;
	// The PGx gene grid: one box per CPIC gene, with its call or why there is none.
	const list = (xs: (string | number)[]) => new Intl.ListFormat(i18n.lang, { type: 'conjunction' }).format(xs.map(String));
	const grid = $derived(g?.pgx_grid ?? []);
	// A top-bar search hands its term over in page state (page.state.q), never in the address (#490), so
	// a gene or an rsID reaches no copied link, bookmark or history list, and a reload drops it. An rsID opens
	// the lookup with it and runs it (when this access reads raw calls); a gene is found on the page, its
	// grid cell and finding rows marked, or said missing.
	const query = $derived(genomeQuery(page.state.q));
	const qGene = $derived(query && 'gene' in query ? query.gene : null);
	const geneHit = (gene: string | null | undefined) => !!qGene && (gene ?? '').toUpperCase() === qGene.toUpperCase();
	const qMissing = $derived(!!qGene && !!g && !grid.some((r) => geneHit(r.gene)) && !g.findings.some((f) => geneHit(f.gene)) && !g.locked.some((l) => geneHit(l.gene)));
	$effect(() => {
		const q = query;
		const slug = prof?.slug;
		if (!q || !('rsid' in q) || !slug || !canRaw) return;
		untrack(() => {
			rsid = q.rsid;
			lookupOpen = true;
			runLookup(slug, q.rsid);
		});
	});
	$effect(() => {
		if (!qGene || !g) return;
		tick().then(() => document.querySelector('.qhit')?.scrollIntoView({ block: 'center' }));
	});
	const staleNote = $derived.by(() => {
		const rows = grid.filter((r) => r.stale);
		if (!rows.length) return '';
		const all = rows.map((r) => r.stale as PgxStale);
		return tf('gen_stale_note', {
			genes: list(rows.map((r) => r.gene)),
			by: list([...new Set(all.flatMap((s) => s.by))]),
			since: day(all.map((s) => s.since).sort()[0])
		});
	});
	const staleSteps = $derived(grid.find((r) => r.stale)?.stale?.rerun_steps ?? []);
	// The OwnGenome command named in the stale texts, kept on one line so it reads as one command.
	const RECHECK = 'bin/og recheck --sample <name> --rerun';
	const staleStepsText = $derived(t('gen_stale_steps').split(RECHECK));
	const staleTitle = (s: PgxStale) => tf('gen_stale_title', { by: list(s.by), steps: list(s.rerun_steps.map((x) => x.step)) });
	const coverage = $derived.by(() => {
		const c = g?.coverage ?? [];
		return { assessed: c.filter((x) => x.state === 'assessed').length, partial: c.filter((x) => x.state === 'partial').map((x) => x.target), total: c.length };
	});
</script>

<div class="ph">
	<div>
		<h1>{t('nav_gen')}</h1>
		<div class="sub">
			{#if ds}
				{sub} · <span class="mono">genome-facts.json</span> {t('i2_from')} <a href={OWNGENOME} target="_blank" rel="noopener">OwnGenome</a> {ds.source_tool.replace(/^OwnGenome\s*/, 'v')} · {subTail}
			{:else}
				{prof?.display_name ?? ''}
			{/if}
		</div>
	</div>
	<div class="right">
		{#if !canRaw}<span class="dim" style="font-size:11.5px">{t('i2_lookup_noraw')}</span>{/if}
		<button class="btn" onclick={() => (lookupOpen = !lookupOpen)} aria-expanded={lookupOpen} disabled={!canRaw}>{t('i2_lookup')}</button>
	</div>
</div>

{#if lookupOpen && prof}
	<form use:appForm class="card p2row" style="margin-bottom:12px" onsubmit={(e) => { e.preventDefault(); runLookup(prof.slug, rsid.trim()); }} use:focusOnOpen={{ oncancel: () => (lookupOpen = false) }}>
		<label for="rsid" class="dim">rsID</label>
		<input id="rsid" class="p2in mono" bind:value={rsid} placeholder="rs4244285" required pattern="rs\d+" data-hint="fv_rsid" autocomplete="off" spellcheck="false" />
		<button class="btn sm pri" type="submit" disabled={lookup.loading}>{t('i2_lookup_go')}</button>
		<span class="dim" style="font-size:11.5px">{t('i2_lookup_d')}</span>
		{#if lookup.error && lookedUp === prof.slug}
			<div class="p2err" role="alert" style="flex-basis:100%">
				{errText(lookup.error)}{#if lookup.error instanceof ApiError && lookup.error.fix}<div class="dim">{fixText(lookup.error)}</div>{/if}
			</div>
		{/if}
		{#if lookup.data && lookedUp === prof.slug}
			{@const L = lookup.data}
			<dl class="lk">
				{#if L.variant}
					<dt>{t('i2_g_gene')}</dt><dd><b>{L.variant.gene ?? '—'}</b> <span class="mono muted">{L.variant.rsid ?? ''}</span></dd>
					<dt>{t('i2_lk_pos')}</dt><dd class="mono">{L.variant.chrom}:{L.variant.pos} {L.variant.ref}&gt;{L.variant.alt}</dd>
				{/if}
				{#each L.calls ?? [] as c, i (i)}
					<dt>{t('i2_lk_call')}{(L.calls?.length ?? 0) > 1 ? ' ' + (i + 1) : ''}</dt>
					<dd>
						<b class="mono">{c.genotype ?? '—'}</b>{#if c.zygosity}{' · '}{t('i2_zyg_' + c.zygosity)}{/if}{' · '}<span class="mono">{c.call_state ?? 'n/a'}</span>{#if c.dp != null || c.gq != null}{' · '}<span class="num">{tf('i2_lk_depth', { dp: c.dp ?? '—', gq: c.gq ?? '—' })}</span>{/if}{#if c.assay}{' · '}<span class="dim">{c.assay.toUpperCase()}</span>{/if}
					</dd>
				{:else}
					<dt>{t('i2_lk_call')}</dt><dd class="dim">{t('i2_lk_nocall')}</dd>
				{/each}
				{#if L.cited_by_findings?.length}
					<dt>{t('i2_lk_cited')}</dt>
					<dd>
						{#each L.cited_by_findings as id, i (id)}{@const f = findingById(id)}{i ? ', ' : ''}<a href="#f-{id}">{f ? [f.gene, resultCell(f)].filter(Boolean).join(' · ') : id}</a>{/each}
					</dd>
				{/if}
				{#each L.limitations ?? [] as l, i (l)}<dt></dt><dd class="dim">{limText(L, i, l)}</dd>{/each}
			</dl>
			<details style="flex-basis:100%"><summary class="dim">{t('i2_lk_raw')}</summary><pre class="code mono" style="max-height:240px;overflow:auto">{JSON.stringify(L, null, 2)}</pre></details>
		{/if}
	</form>
{/if}

{#each alerts.data ?? [] as a (a.id)}
	<div class="banner" role="status">
		<svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="#e0a84a" stroke-width="2" aria-hidden="true"><path d="M12 3 2 20h20zM12 10v4M12 17v.5" /></svg>
		<div><b>{t('i2_reinterp')}</b><div class="muted" style="font-size:12px">{reinterpText(a.payload, i18n.lang)}</div></div>
		<button class="btn sm" style="margin-left:auto" onclick={() => markRead(a.id)}>{t('i2_mark_read')}</button>
	</div>
{/each}

{#if actionError}<div class="p2err" role="alert" style="margin-bottom:8px">{actionError}</div>{/if}

{#if gen.error}
	<div class="card"><NotReady error={gen.error} onretry={load} /></div>
{:else if gen.loading && !g}
	<div class="card"><div class="empty">{t('loading')}</div></div>
{:else if g && empty}
	<div class="card promo">
		<h3>{t('i2_gen_empty_t')}</h3>
		<p class="muted" style="margin:0 0 10px">{t('i2_gen_empty_d')} {t('i2_gen_from_none')}</p>
		<div class="p2row">
			<a class="btn pri" href={OWNGENOME} target="_blank" rel="noopener">{t('i2_gen_get')}</a>
			<a class="btn" href="/import-review">{t('i2_gen_import')}</a>
			<span class="dim mono" style="font-size:11.5px">{OWNGENOME}</span>
		</div>
	</div>
{:else if g}
	<div class="tiles">
		{#each g.tiles as tile (tile.key)}
			<div class="tile">
				<div class="k">{t('i2_cat_' + tile.key)}</div>
				<div class="n num">{tile.value}</div>
				<div class="d">{tileDetail(tile)}</div>
			</div>
		{/each}
	</div>
	{#if qMissing}<div class="note" role="status" style="margin-bottom:12px">{tf('gen_q_none', { gene: qGene ?? '' })}</div>{/if}
	{#if grid.length}
		<section class="card pgxgrid" aria-labelledby="pgx-grid-h">
			<div class="gh"><h2 id="pgx-grid-h">{t('gen_grid_t')}</h2><span class="dim">{t('gen_grid_d')}</span></div>
			<!-- The plain sentence first; which release, the OwnGenome command and its steps under "How". -->
			{#if staleNote}<div class="stalenote" role="note"><span class="pill p-stale"><i aria-hidden="true"></i>{t('gen_stale')}</span><span class="muted">{t('gen_stale_plain')}<details class="stalehow"><summary>{t('gen_stale_how')}</summary>{staleNote} {staleStepsText[0]}{#if staleStepsText.length > 1}<code class="mono">{RECHECK}</code>{staleStepsText.slice(1).join(RECHECK)}{/if} {#each staleSteps as s, i (s.step)}{i ? ', ' : ''}<a href={s.cite} target="_blank" rel="noopener">{s.step} {s.name}</a>{/each}.</details></span></div>{/if}
			{#if grid.some((r) => r.actionable)}<div class="glegend dim"><span class="swatch" aria-hidden="true"></span>{t('gen_grid_legend')}</div>{/if}
			<ul class="ggrid">
				{#each grid as r (r.gene)}
					<li class="gcell" class:act={r.actionable} class:none={r.status !== 'found'} class:qhit={geneHit(r.gene)}>
						<div class="gname">
							{#if r.fact_ids.length && findingById(r.fact_ids[0])}<a href="#f-{r.fact_ids[0]}"><b>{r.gene}</b></a>{:else}<b>{r.gene}</b>{/if}
							{#if r.stale}<span class="pill p-stale" title={staleTitle(r.stale)}><i aria-hidden="true"></i>{t('gen_stale')}</span>{/if}
							{#if r.status === 'found' && r.confidence && r.confidence !== 'high'}<span class="pill {conf(r.confidence)}"><i aria-hidden="true"></i>{t('i2_conf_' + r.confidence)}</span>{/if}
						</div>
						<div class="gcall">{gridCall(r, t, g.is_minor)}{#if r.actionable}<span class="sr-only"> · {t('gen_grid_act')}</span>{/if}</div>
						{#if svNote(r, t)}<div class="gsv dim">{svNote(r, t)}</div>{/if}
						{#if r.meds?.length}<div class="gmeds">{tf('gen_grid_on', { meds: r.meds.map((m) => m.name).join(', ') })}</div>{/if}
					</li>
				{/each}
			</ul>
			{#if grid.some((r) => r.meds === null)}<div class="dim" style="font-size:11.5px;margin-top:6px">{t('gen_grid_meds_hidden')}</div>{/if}
		</section>
	{/if}
	<div class="card" style="padding:4px 6px">
		<div class="tscroll">
		<table class="t gtab">
			<thead>
				<tr><th>{t('i2_g_cat')}</th><th>{t('i2_g_gene')}</th><th>{t('i2_g_var')}</th><th>{t('i2_g_res')}</th><th>{t('i2_g_ev')}</th><th>{t('i2_g_conf')}</th><th>{t('i2_g_cs')}</th><th>{t('i2_g_note')}</th></tr>
			</thead>
			<tbody>
				{#each rows as f (f.id)}
					<tr id="f-{f.id}" class:sens={f.sensitive} class:qhit={geneHit(f.gene)}>
						<td><span class="chip" title={f.category}>{catLabel(f.category)}</span>{#each (f.hla_markers ?? []).slice(1) as m (m.id)}<span id="f-{m.id}"></span>{/each}</td>
						<td><b>{f.gene ?? '—'}</b></td>
						<td class="mono muted">{variantCell(f)}</td>
						<td>
							{#if f.hla_markers && f.hla_markers.length > 1}
								<!-- Each tested allele opens its own finding's source: they may come from different genome files. -->
								{@const typing = hlaTyping(v(f, 'alleles') as string[] | undefined, f.hla_markers)}
								<span>{typing}</span>{#each f.hla_markers as m, i (m.id)}{typing || i ? ' · ' : ''}<button class="lnk" onclick={() => openSource(m.src ?? f.src)} title={t('open_src')}>{hlaMarkerText(m, t)}</button>{/each}
							{:else}
								<button class="lnk" onclick={() => openSource(f.src)} title={t('open_src')}>{rowResult(f)}</button>
							{/if}
							{#if f.stale}<span class="pill p-stale" style="margin-left:6px" title={staleTitle(f.stale)}><i aria-hidden="true"></i>{t('gen_stale')}</span>{/if}
							{#if f.prs?.reason_code}<div class="dim" style="font-size:11px">{t('gen_prs_' + f.prs.reason_code)}</div>{/if}
							{#if f.confirm_clinically || f.chip_note}<div class="dim" style="font-size:11px">{t('i2_confirm_clin')}</div>{/if}
							{#if f.chip_note}<div class="dim" style="font-size:11px">{tf('gen_chip_note', { pct: f.chip_note.ppv_pct })} <a href={f.chip_note.cite} target="_blank" rel="noopener">PubMed</a></div>{/if}
							{#if f.phase_note}<div class="dim" style="font-size:11px">{t('gen_phase_note')}</div>{/if}
							<!-- The file's own words, shown as plain text: a label alone does not say that a call is uncertain. -->
							{#each findingTexts(f) as w, i (i)}
								<div class="gsrc dim">
									{#if w.summary}<div>{w.label ? w.label + ' · ' : ''}{t('gen_src_summary')}: {w.summary}</div>{/if}
									{#if w.basis}<div>{w.label && !w.summary ? w.label + ' · ' : ''}{t('gen_src_basis')}: {w.basis}</div>{/if}
								</div>
							{/each}
							{#if f.hla_markers}<HlaFileText conditions={hlaConditions(f.hla_markers, t)} says={t('gen_src_summary')} notes={hlaFileNotes(f.hla_markers, t)} title={t('gen_hla_file_more')} none={t('gen_hla_none')} unread={t('gen_hla_unread')} />{/if}
						</td>
						<td>{#each f.hla_evidences?.length ? f.hla_evidences : [f.evidence] as ev, i (ev)}{i ? ' ' : ''}<span class="pgx ev-{ev}" title={t('i2_ev_' + ev)}>{ev}</span>{/each}</td>
						<td>{#if f.confidence}<span class="pill {conf(f.confidence)}"><i aria-hidden="true"></i>{t('i2_conf_' + f.confidence)}</span>{:else}<span class="dim">—</span>{/if}</td>
						<td class="mono" style="color:{f.call_state === 'alt' ? 'var(--text)' : 'var(--muted)'}">{f.call_state ?? 'n/a'}</td>
						<td class="muted" style="font-size:12px">
							{noteCell(f) || '—'}
							{#if f.sensitive}
								<div class="p2row" style="margin-top:4px">
									<span class="pill p-watch"><i aria-hidden="true"></i>{t('i2_sens_chip')}</span>
									<span class="dim" style="font-size:11px">{t('i2_sens_by_owner')}</span>
									<button class="btn sm" onclick={() => consent(false)}>{t('i2_hide_btn')}</button>
								</div>
							{/if}
							{#each wdTargets(f) as w (w.id)}
								{#if canWrite && !drafting(w.id)}
									<div style="margin-top:4px"><button class="btn sm" onclick={() => openWithdraw(w.id)}>{t('gen_wd_btn')}{w.label ? ' ' + w.label : ''}</button></div>
								{/if}
								{#if canWrite && drafting(w.id)}
									<form use:appForm class="wdform" onsubmit={(e) => { e.preventDefault(); withdraw(w.id); }} use:focusOnOpen={{ oncancel: () => (withdrawing = null) }}>
										<label for="wd-{w.id}" class="dim">{t('gen_wd_q')}{w.label ? ' (' + w.label + ')' : ''}</label>
										<textarea id="wd-{w.id}" class="p2in" rows="2" maxlength="2000" required autocomplete="off" bind:value={wdReason}></textarea>
										<div class="p2row">
											<button class="btn sm pri" type="submit" disabled={wdBusy || !wdReason.trim()}>{t('gen_wd_go')}</button>
											<button class="btn sm" type="button" onclick={() => (withdrawing = null)}>{t('i2_cancel')}</button>
										</div>
									</form>
								{/if}
							{/each}
						</td>
					</tr>
				{/each}
			</tbody>
		</table>
		</div>
		<div class="note" style="margin-top:6px">{comparisonWords[i18n.lang].list_rating}</div>
		{#if g.locked.length || g.withheld.minor_rule}
			<!-- Outside the scrolling table, so the reveal button and its question stay on screen at any width. -->
			<div class="locks">
				{#each g.locked as l, i (i)}
					<div class="lockline" class:qhit={geneHit(l.gene)}><span class="chip" title={l.category}>{catLabel(l.category)}</span><span class="muted"><span aria-hidden="true">{'🔒 '}</span>{tf('i2_locked', { gene: l.gene ?? '—' })}</span></div>
				{/each}
				{#if g.locked.length}
					<div class="p2row">
						{#if g.consent.can_change}<button class="btn sm" onclick={() => (revealing = true)} aria-expanded={revealing}>{t('i2_reveal')}</button>{:else}<span class="dim" style="font-size:11px">{t('i2_owner_only')}</span>{/if}
					</div>
					{#if revealing}
						<ConfirmRow text={tf('i2_reveal_confirm', { name: prof?.display_name ?? '' })} confirmLabel={t('i2_reveal_yes')} onconfirm={() => consent(true)} oncancel={() => (revealing = false)} />
					{/if}
				{/if}
				{#if g.withheld.minor_rule}
					<div class="lockline"><span class="muted"><span aria-hidden="true">{'🔒 '}</span>{t('i2_minor_rule')}</span></div>
				{/if}
			</div>
		{/if}
	</div>
	{#if sensitiveShown.length}<div class="sr-only" role="status">{t('i2_sens_shown')}</div>{/if}
{/if}
{#if !gen.error && (wd.error || wd.data?.items.length || wd.data?.withheld)}
	<section class="card wdlist" aria-labelledby="wd-h">
		<div class="gh"><h2 id="wd-h">{t('gen_wd_t')}</h2><span class="dim">{t('gen_wd_d')}</span></div>
		{#if wd.error}
			<div class="p2row" role="alert"><span class="p2err">{errText(wd.error)}</span><button class="btn sm" onclick={() => prof?.slug && wd.run(() => getGenomeWithdrawn(prof.slug), prof.slug)}>{t('retry')}</button></div>
		{/if}
		<ul>
			{#each wd.data?.items ?? [] as w (w.fact_id)}
				<li>
					<span class="chip" title={w.category}>{catLabel(w.category)}</span>
					<b>{w.gene ?? '—'}</b>
					<span class="muted">{resultCellOf(w, t, tf, fmtNum)}</span>
					{#if w.category === 'prs' && w.confidence}<span class="pill {conf(w.confidence)}"><i aria-hidden="true"></i>{t('i2_conf_' + w.confidence)}</span>{/if}
					<span class="dim">· {tf('gen_wd_on', { date: day(w.withdrawn_at) })}</span>
					<div class="wdreason">{w.reason}</div>
					{#if canWrite}<button class="btn sm" onclick={() => restore(w)}>{t('gen_wd_restore')}</button>{/if}
				</li>
			{/each}
		</ul>
		{#if wd.data?.withheld}<div class="dim" style="font-size:11.5px">{tf('gen_wd_hidden', { n: String(wd.data.withheld) })}</div>{/if}
	</section>
{/if}
<!-- Outside the findings branch: a genome with nothing to report can still carry a reclassified variant. -->
{#if !gen.error && g && prof}
	{#key prof.slug}
		<GenomeComparisons profile={prof.slug} rev={g} datasetSource={ds?.src} bind:release={comparisonRelease} />
	{/key}
{/if}

{#if !denied}
	<div class="note" style="margin-top:10px">
		<span>{t('i2_gen_from1')} <a href={OWNGENOME} target="_blank" rel="noopener">OwnGenome</a> {t('i2_gen_from2')}</span>
	</div>
{/if}
{#if g && ds && !empty}
	<div style="display:flex;gap:18px;margin-top:6px" class="note cov">
		<span>
			<b style="color:var(--text)">{t('i2_coverage')}</b>{' · '}{tf('i2_cov_line', { a: coverage.assessed, n: coverage.total })}{#if coverage.partial.length}{' · '}{t('i2_cov_partial')}: {coverage.partial.join(', ')}{/if}
			{' · '}call_state: ref / alt / no_call / not_on_array / not_covered; n/a {t('i2_cs_na')}
			{#if g.not_assessed.length}{' · '}{t('i2_not_assessed')}: {g.not_assessed.map((x) => x.gene ?? (t('i2_cat_' + x.panel) === 'i2_cat_' + x.panel ? x.panel.replace(/_/g, ' ') : t('i2_cat_' + x.panel))).join(', ')}{/if}
			{#each limits as l (l)}{' · '}{l}{/each}
		</span>
		<span style="margin-left:auto">{t('i2_ev_legend')}</span>
	</div>
	{#if hlaMore}<div class="note" style="margin-top:6px">{t('gen_hla_more')} <a href={OWNGENOME} target="_blank" rel="noopener">OwnGenome</a></div>{/if}
	<div class="note" style="margin-top:6px">{g.notice_code ? t('i2_gen_notice') : plain(g.notice)}</div>
{/if}
{#if g && !empty && withFiles.length}
	<details class="card gfiles">
		<summary>{t('gen_files_t')}</summary>
		<div class="dim gfd">{t('gen_files_d')}</div>
		{#each withFiles as d (d.src)}
			<div class="gfset">
				{#if withFiles.length > 1}<div><b>{d.sample_id}</b> · {d.assay.toUpperCase()} · {day(d.imported_at)}</div>{/if}
				<ul>
					{#each d.files as f, i (i)}
						<li><span class="mono">{f.path}</span>{#if f.index_path}{' + '}<span class="mono">{f.index_path}</span>{/if}
							<span class="dim">· {f.role.replace(/_/g, ' ')}{#if f.bytes != null} · {dataSize(f.bytes)}{/if} · {f.attached ? t('gen_files_held') : t('gen_files_away')}</span></li>
					{/each}
				</ul>
				{#if d.inputs.length}
					<div class="dim">{t('gen_files_inputs')}</div>
					<ul>
						{#each d.inputs as f, i (i)}
							<li><span class="mono">{f.path}</span> <span class="dim">· {f.kind.toUpperCase()}{#if f.bytes != null} · {dataSize(f.bytes)}{/if}</span></li>
						{/each}
					</ul>
				{/if}
			</div>
		{/each}
	</details>
{/if}

{#if g && prof}<CoupleCarrierCard profile={prof} rev={gen.data} />{/if}
<SourcePanel />

<style>
	/* On a phone the result and its confidence must show: the category chip, the variant ids and the raw
	   call state go (the result says the same in words). Desktop and tablet keep every column. */
	@media (max-width: 760px) {
		.gtab th:nth-child(1),
		.gtab td:nth-child(1),
		.gtab th:nth-child(3),
		.gtab td:nth-child(3),
		.gtab th:nth-child(7),
		.gtab td:nth-child(7) {
			display: none;
		}
	}
	/* Text from the genome file can be long or hold one long word: it wraps in its cell and never widens the page. */
	.gsrc {
		min-width: 18ch;
		max-width: 60ch;
		margin-top: 4px;
		font-size: 11px;
		overflow-wrap: anywhere;
	}
	.locks {
		display: flex;
		flex-direction: column;
		gap: 8px;
		padding: 10px 8px 8px;
		border-top: 1px solid var(--line);
		font-size: 12.5px;
	}
	.lockline {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: 6px 8px;
	}
	.lnk {
		background: none;
		border: 0;
		padding: 0;
		color: inherit;
		text-align: left;
		font: inherit;
	}
	button.lnk:hover {
		color: var(--accent);
	}
	tr.sens td {
		background: rgba(224, 168, 74, 0.06);
	}
	tr.sens td:first-child {
		box-shadow: inset 3px 0 0 var(--watch);
	}
	.lk {
		flex-basis: 100%;
		display: grid;
		grid-template-columns: max-content minmax(0, 1fr);
		gap: 4px 12px;
		margin: 4px 0 0;
		font-size: 12.5px;
	}
	.lk dt {
		color: var(--dim);
	}
	.lk dd {
		margin: 0;
	}
	.gfiles {
		margin-top: 10px;
		font-size: 12.5px;
	}
	.gfiles summary {
		cursor: pointer;
		font-weight: 600;
	}
	.gfiles .gfd {
		margin: 6px 0;
	}
	.gfiles ul {
		margin: 4px 0 8px;
		padding-left: 18px;
	}
	.gfiles .mono {
		word-break: break-all;
	}
	.pgxgrid {
		margin-bottom: 12px;
	}
	.gh {
		display: flex;
		flex-wrap: wrap;
		align-items: baseline;
		gap: 4px 10px;
		margin-bottom: 8px;
	}
	.gh h2 {
		font-size: 14px;
		margin: 0;
	}
	.gh .dim {
		font-size: 11.5px;
	}
	.stalenote {
		display: flex;
		align-items: baseline;
		gap: 8px;
		font-size: 12px;
		margin-bottom: 8px;
	}
	.stalenote .pill {
		flex: none;
	}
	.stalehow summary {
		cursor: pointer;
		color: var(--accent);
	}
	.stalenote code {
		white-space: nowrap;
	}
	.ggrid {
		list-style: none;
		margin: 0;
		padding: 0;
		display: grid;
		grid-template-columns: repeat(auto-fill, minmax(150px, 1fr));
		gap: 8px;
	}
	.qhit {
		outline: 2px solid var(--acc, #6ea8fe);
		outline-offset: -2px;
	}
	.gcell {
		border: 1px solid var(--line);
		border-radius: 8px;
		padding: 8px 10px;
		font-size: 12.5px;
		min-width: 0;
	}
	.gcell.act {
		border-color: rgba(224, 168, 74, 0.55);
		box-shadow: inset 3px 0 0 var(--watch);
	}
	.gcell.none .gcall {
		color: var(--dim);
	}
	.gname {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: 4px 6px;
	}
	.gname a {
		color: inherit;
	}
	.gname .pill {
		font-size: 10.5px;
	}
	.gcall {
		margin-top: 3px;
		overflow-wrap: anywhere;
	}
	.glegend {
		display: flex;
		align-items: center;
		gap: 6px;
		font-size: 11.5px;
		margin-bottom: 8px;
	}
	.swatch {
		width: 14px;
		height: 10px;
		border: 1px solid rgba(224, 168, 74, 0.55);
		box-shadow: inset 3px 0 0 var(--watch);
		border-radius: 3px;
	}
	.gsv {
		margin-top: 3px;
		font-size: 11.5px;
	}
	.gmeds {
		margin-top: 3px;
		font-size: 11.5px;
		color: var(--watch);
	}
	.wdform {
		display: flex;
		flex-direction: column;
		gap: 4px;
		margin-top: 6px;
	}
	.wdform textarea {
		width: 100%;
		min-width: 180px;
	}
	.wdlist {
		margin-top: 12px;
	}
	.wdlist ul {
		list-style: none;
		margin: 0;
		padding: 0;
		display: flex;
		flex-direction: column;
		gap: 8px;
		font-size: 12.5px;
	}
	.wdlist li {
		display: flex;
		flex-wrap: wrap;
		align-items: baseline;
		gap: 4px 8px;
		padding-bottom: 8px;
		border-bottom: 1px solid var(--line);
	}
	.wdreason {
		flex-basis: 100%;
		white-space: pre-wrap;
		overflow-wrap: anywhere;
	}
	.promo {
		border-color: rgba(60, 186, 221, 0.35);
	}
	.cov > span:first-child {
		flex: 1;
	}
	.cov > span:last-child {
		flex: none;
		max-width: 40%;
	}
</style>

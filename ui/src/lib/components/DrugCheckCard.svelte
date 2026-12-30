<script lang="ts">
	import { appForm } from '#lib/actions/appForm';
	// The check-a-drug box of the Medications screen (mockup #drug-check): gene × drug from OwnGenome
	// findings, phenoconversion by current medicines, relevant labs and allergies, with CPIC guidance
	// quoted verbatim, and DPWG text from the genome file beside it. Quotes, never advice. The drug
	// lives in page state (page.state.drug), never in the address (#490): a drug name reaches no copied
	// link, bookmark or history list, and a reload drops it.
	import '#lib/components/pages2/pages2.css';
	import { goto } from '$app/navigation';
	import { page } from '$app/state';
	import { getDrugCheckView, listRecords } from '#lib/api';
	import { ApiError } from '#lib/api/core';
	import type { DrugCheckView, RecordOut } from '#lib/api/types';
	import SourceChip from '#lib/components/SourceChip.svelte';
	import StatusChip from '#lib/components/StatusChip.svelte';
	import NotReady from '#lib/components/pages1/NotReady.svelte';
	import { openSource } from '#lib/components/pages1/source.svelte';
	import { Loader, tf, tp, unitLabel } from '#lib/components/pages1/util.svelte';
	import { fmtNum, i18n, t } from '#lib/i18n/index.svelte';
	import { phenotypeText } from '#lib/logic/genome';
	import { isActionable, withheldBy } from '#lib/logic/health';
	import { otherTextSrc, speaksOf } from '#lib/logic/meds';
	import { statusParts } from '#lib/logic/manual_entry';
	import { currentProfile } from '#lib/state/app.svelte';

	// `refresh` counts the changes to the medicines on the page: each one asks the check again.
	let { refresh = 0 }: { refresh?: number } = $props();
	const prof = $derived(currentProfile());
	const drug = $derived(page.state.drug ?? '');
	let query = $state('');
	$effect(() => {
		query = drug;
	});
	const check = new Loader<DrugCheckView>();
	const allergies = new Loader<RecordOut[]>();

	$effect(() => {
		const slug = prof?.slug;
		const d = drug.trim();
		const n = refresh;
		void i18n.lang;
		if (!slug || !d) return;
		check.run(() => getDrugCheckView(slug, d, i18n.lang), `${slug}/${d}/${n}`);
	});
	$effect(() => {
		const slug = prof?.slug;
		if (!slug) return;
		allergies.run(async () => (await listRecords(slug, 'allergy')).items, slug);
	});

	// Ask about `name`: a new navigation with the drug in page state, so the same drug asks again.
	function checkDrug(name: string) {
		goto(page.url.pathname, { state: { drug: name } });
	}
	function submit(e: SubmitEvent) {
		e.preventDefault();
		const q = query.trim();
		if (q) checkDrug(q);
	}
	const c = $derived(drug ? check.data : null);
	const unknown = $derived(check.error instanceof ApiError && check.error.code === 'drug_unknown');
	// what the table covers and the close names it knows, from the answer's detail
	const unknownHelp = $derived.by(() => {
		const d = unknown ? (check.error as ApiError).detail : {};
		const n = typeof d.drug_count === 'number' ? d.drug_count : null;
		const near = Array.isArray(d.suggestions) ? d.suggestions.filter((x): x is string => typeof x === 'string') : [];
		return { n, near };
	});
	const relTone = (r: string): 'watch' | 'info' | 'stale' => (r.startsWith('inhibitor') || r.startsWith('inducer') ? 'watch' : r === 'same_drug' ? 'info' : 'stale');
	const EXAMPLES = ['clopidogrel', 'codeine', 'warfarin', 'simvastatin'];
	// The answer names a lab value by its date; the chip opens the source, which shows the lab and page.
	const labSrc = (l: DrugCheckView['relevant_labs'][number]) => l.date ?? '—';
	// The API names a withheld scope with or without 'read:'.
	const withheld = (s: string) => withheldBy(c?.withheld.by_scope, s);
	// A dict word for a code, with the code itself when the dict has none.
	const word = (prefix: string, code: string) => {
		const k = prefix + code.toLowerCase().replace(/\W+/g, '_');
		return t(k) === k ? code : t(k);
	};
	// CPIC quotes are plain text; DPWG quotes come from the genome file wrapped as untrusted text.
	const quoteText = (q: DrugCheckView['guidance'][number]['quote']) => (q == null ? '' : typeof q === 'string' ? q : q.text);
	const labValue = (v: string) => (/^-?\d+(\.\d+)?$/.test(v) ? fmtNum(Number(v)) : v);
	const allergyItems = $derived((allergies.data ?? []).filter((r) => r.status === 'current' || r.status === 'provisional'));
</script>

<h2 class="medh" id="check">{t('med_check')}</h2>
<form use:appForm class="search big" role="search" onsubmit={submit}>
	<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="#9aa3b2" stroke-width="2" aria-hidden="true"><circle cx="11" cy="11" r="7" /><path d="m20 20-3.5-3.5" /></svg>
	<input bind:value={query} placeholder={t('i2_drug_ph_in')} aria-label={t('i2_drug_ph_in')} autocomplete="off" />
	{#if c}
		{#if c.drug.cpic_drug_id}<span class="chip mono">{c.drug.cpic_drug_id}</span>{/if}
		{#each c.drug.genes as gname (gname)}<span class="chip">{gname}</span>{/each}
	{/if}
</form>

{#if !drug}
	<div class="card">
		<div class="empty">
			{t('i2_drug_empty')}
			<div class="p2row" style="justify-content:center;margin-top:8px">
				<!-- the drug's name in the reader's language; the link asks for the table's own name -->
				{#each EXAMPLES as ex (ex)}<a class="chip" href={page.url.pathname} onclick={(e) => { e.preventDefault(); checkDrug(ex); }}>{t('dc_ex_' + ex)}</a>{/each}
			</div>
		</div>
	</div>
{:else if unknown}
	<div class="card">
		<div class="empty">
			<div>{tf('i2_drug_unknown', { drug })}</div>
			{#if unknownHelp.n != null}<div class="muted" style="margin-top:6px;font-size:12.5px">{tf('i2_drug_covers', { n: unknownHelp.n })}</div>{/if}
			{#if unknownHelp.near.length}
				<div class="p2row" style="justify-content:center;margin-top:8px">
					<span class="muted" style="font-size:12.5px">{t('i2_drug_near')}</span>
					{#each unknownHelp.near as ex (ex)}<a class="chip" href={page.url.pathname} onclick={(e) => { e.preventDefault(); checkDrug(ex); }}>{ex}</a>{/each}
				</div>
			{/if}
		</div>
	</div>
{:else if check.error}
	<div class="card"><NotReady error={check.error} /></div>
{:else if check.loading && !c}
	<div class="card"><div class="empty">{t('loading')}</div></div>
{:else if c}
	<div class="drug">
		<div class="grid" style="align-content:start">
			{#each c.pgx as x, i (`${x.gene}:${i}`)}
				{@const recs = c.guidance.filter((gd) => gd.source !== 'DPWG' && speaksOf(gd, x))}
				{@const dpwg = c.guidance.filter((gd) => gd.source === 'DPWG' && speaksOf(gd, x) && quoteText(gd.quote))}
				{@const missing = x.evidence == null && x.diplotype == null}
				<!-- Amber only when the phenotype changes what CPIC says: standard dosing is not a warning. -->
				{@const act = recs.length > 0 && isActionable(x.phenotype)}
				<section class="card" style={act ? 'border-color:rgba(224,168,74,.45)' : ''}>
					<h3>
						{t('i2_pgx')}
						{#if missing}<span class="pill p-stale"><i aria-hidden="true"></i>{t('i2_not_assessed')}</span>
						{:else if recs.length}<span class="pill {act ? 'p-watch' : 'p-info'}"><i aria-hidden="true"></i>{tp('i2_recs', recs.length)}</span>
						{:else}<span class="pill p-stale"><i aria-hidden="true"></i>{t(x.usual_dose_not_quoted ? 'i2_usual_not_quoted' : 'i2_no_recs')}</span>{/if}
						{#if x.cpic_level}<span class="r">{t('i2_cpic_level')} {x.cpic_level}</span>{/if}
					</h3>
					{#if missing}
						<div class="muted">{tf('i2_gene_missing', { gene: x.gene })}</div>
					{:else}
					<div style="display:flex;gap:22px;align-items:center;margin:4px 0 8px;flex-wrap:wrap">
						<div><div class="dim" style="font-size:11px">{t('i2_g_gene')}</div><div style="font-size:18px;font-weight:650">{x.gene}</div></div>
						<div><div class="dim" style="font-size:11px">{t('i2_diplotype')}</div><div style="font-size:18px;font-weight:650" class="mono">{x.diplotype ?? '—'}</div></div>
						<div><div class="dim" style="font-size:11px">{t('i2_phenotype')}</div><div style="font-size:15px;font-weight:600;color:{act ? 'var(--watch)' : 'var(--text)'}">{phenotypeText(x.phenotype, t) ?? '—'}</div></div>
						{#if x.activity_score != null}<div><div class="dim" style="font-size:11px">{t('i2_activity_score')}</div><div style="font-size:15px;font-weight:600" class="num">{labValue(x.activity_score)}</div></div>{/if}
						<div style="margin-left:auto;text-align:right">
							{#if x.evidence}<span class="pgx ev-{x.evidence}">{x.evidence}</span>{/if}
							{#if x.confidence}<span class="pill {x.confidence === 'high' ? 'p-ok' : x.confidence === 'medium' ? 'p-watch' : 'p-stale'}"><i aria-hidden="true"></i>{t('i2_conf_' + x.confidence)}</span>{/if}
							{#if x.src}<div style="margin-top:4px"><!-- The call state is a genome-page code; the chip names the source and its panel says the rest. -->
								<SourceChip label="OwnGenome" src={x.src} onopen={openSource} /></div>{/if}
						</div>
					</div>
					{/if}
					<!-- Keyed by position: CPIC repeats one quote for each population (clopidogrel, voriconazole). -->
					{#each recs as gd, i (i)}
						<div class="dim" style="font-size:11px;text-transform:uppercase;letter-spacing:.05em">{gd.source} · {gd.applies_to}{gd.population ? ' · ' + word('i2_pop_', gd.population) : ''}</div>
						<blockquote>“{quoteText(gd.quote)}” {#if gd.strength}<span class="dim" style="white-space:nowrap">{t('i2_classification')}: {word('i2_str_', gd.strength)}</span>{/if}</blockquote>
					{/each}
					{#if recs.length}
						<div class="dim" style="font-size:11px">{[...new Set(recs.map((r) => r.url))].join(' · ')}</div>
						{#if recs.length > 1}<div class="note" style="margin-top:8px">{t('i2_indication')}</div>{/if}
					{/if}
					{#each dpwg as gd, i (i)}
						{@const other = otherTextSrc(gd, x)}
						<div class="dpwg">
							<div class="dim" style="font-size:11px;text-transform:uppercase;letter-spacing:.05em">DPWG{gd.level ? ' ' + gd.level : ''} · {gd.applies_to}</div>
							<blockquote>“{quoteText(gd.quote)}” <span class="chip untrusted" title={t('med_dpwg_from_file')}>{t('fu_untrusted_chip')}</span></blockquote>
							<div class="dim" style="font-size:11px">{t('med_dpwg_from_file')}{#if gd.url}{' · '}<span style="overflow-wrap:anywhere">{gd.url}</span>{/if}</div>
							{#if other}<div class="dim" style="font-size:11px">{t('med_dpwg_other_file')} <SourceChip label="OwnGenome" src={other} onopen={openSource} /></div>{/if}
						</div>
					{/each}
				</section>
			{:else}
				<section class="card">
					<h3>{t('i2_pgx')}</h3>
					<div class="muted">{#if withheld('genome')}<span aria-hidden="true">{'🔒 '}</span>{t('i2_withheld_genome')}{:else}{t('i2_no_pgx')}{/if}</div>
				</section>
			{/each}

			{#if c.phenoconversion.length}
				<section class="card">
					<h3>{t('i2_phenoconv')}</h3>
					{#each c.phenoconversion as pc, i (`${pc.gene}:${pc.by}:${i}`)}
						<div style="display:flex;gap:10px;align-items:center">
							{#if pc.computed}<span class="pill p-info"><i aria-hidden="true"></i>{t('i2_computed')}</span>{:else}<span class="pill p-stale"><i aria-hidden="true"></i>{t('i2_not_computed')}</span>{/if}
							<span>{pc.text}</span>
							<SourceChip label="" name={pc.text} src={pc.src} onopen={openSource} />
						</div>
					{/each}
					{#if c.phenoconversion[0].rule}<div class="dim" style="font-size:11px;margin-top:4px">{tf('h1_src_rule', { rule: c.phenoconversion[0].rule })}</div>{/if}
				</section>
			{/if}

			<section class="card">
				<h3>{t('i2_rel_labs')}<span class="r">{t('i2_latest')}</span></h3>
				{#each c.relevant_labs as l (l.alias_group)}
					<div class="lab">
						<span style="flex:1">{l.name} <span class="dim" style="font-size:11px">· {l.reason}</span></span>
						{#if l.src}<SourceChip label={labSrc(l)} src={l.src} onopen={openSource} />{/if}
						<span class="num" style="font-weight:600;min-width:90px;text-align:right;white-space:nowrap">{#if l.value != null}{labValue(l.value)} <span class="muted" style="font-weight:400">{unitLabel(l.unit)}</span>{:else}<span class="dim">—</span>{/if}</span>
						<StatusChip status={l.status} hasData={l.value != null} />
					</div>
				{:else}
					<div class="muted">{#if withheld('labs')}<span aria-hidden="true">{'🔒 '}</span>{t('i2_withheld_labs')}{:else}{t('i2_no_labs')}{/if}</div>
				{/each}
			</section>
		</div>

		<div class="grid" style="align-content:start">
			<section class="card">
				<h3>{t('med_current')}</h3>
				{#if c.current_medications_relevant.length}
					<div class="tscroll">
						<table class="t">
							<tbody>
								{#each c.current_medications_relevant as m (m.src + m.name)}
									<tr>
										<td style="white-space:nowrap"><b>{m.name}</b>{#if m.kind === 'supplement'}<div style="margin-top:3px"><span class="chip">{t('med_supplement')}</span></div>{/if}</td>
										<td><StatusChip status={relTone(m.relation)} label={m.relation_text} /></td>
										<td class="muted" style="font-size:12px">
											{#if m.since}<span style="white-space:nowrap">{t('i2_since')} <span class="num">{m.since}</span></span>{/if}
											<span style="white-space:nowrap;margin-left:{m.since ? '6px' : '0'}"><SourceChip label={m.kind === 'supplement' ? '' : 'Rx'} name={m.name} src={m.src} onopen={openSource} /></span>
										</td>
									</tr>
								{/each}
							</tbody>
						</table>
					</div>
				{:else}
					<div class="muted">{#if withheld('records')}<span aria-hidden="true">{'🔒 '}</span>{t('i2_withheld_records')}{:else}{t('i2_no_meds')}{/if}</div>
				{/if}
				{#each c.not_assessed as na (na)}<div class="note" style="margin-top:6px">{t('i2_not_assessed_cap')}: {na}</div>{/each}
			</section>
			<section class="card">
				<h3>{t('i2_allergies')}</h3>
				{#if allergies.error}
					<NotReady error={allergies.error} />
				{:else if allergyItems.length}
					{#each allergyItems as a (a.id)}<div>
							<b>{a.title}</b>
							{#each statusParts('allergy', a.detail) as p (p.k)}{#if p.mark}<span class="chip">{t(p.k)}</span>{:else}<span class="dim">{t(p.k)}</span>{/if}{' '}{/each}<SourceChip label="" name={a.title} src={a.src} onopen={openSource} />
						</div>{/each}
				{:else if allergies.data}
					<div class="muted">{t('i2_no_allergy')}</div>
				{/if}
			</section>
			{#if c.limitations.length}
				<section class="card">
					<h3>{t('i2_limits')}<span class="r">CPIC {c.db_versions.cpic ?? ''}{#if c.db_versions.cpic_sha256}{' · '}<span class="mono" title={tf('dc_cpic_hash', { hash: c.db_versions.cpic_sha256 })}>{c.db_versions.cpic_sha256.slice(0, 12)}</span>{/if}</span></h3>
					{#each c.limitations as l (l)}<div class="note" style="margin-bottom:4px">{l}</div>{/each}
				</section>
			{/if}
		</div>
	</div>
{/if}

<div class="disc">
	<svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="#3cbadd" stroke-width="2" aria-hidden="true"><circle cx="12" cy="12" r="9" /><path d="M12 8v.5M12 11v5" /></svg>
	<div style="flex:1 1 300px"><b>{t('i2_disc_b')}</b> {t('i2_disc')}</div>
	<!-- The same check for an agent, folded: most readers have no use for it. -->
	{#if drug && prof}<details class="mcp-snip"><summary>{t('dc_for_agents')}</summary><span class="mono">MCP: check_drug(profile="{prof.slug}", drug="{drug}")</span></details>{/if}
</div>

<style>
	.medh {
		font-size: 15px;
		font-weight: 620;
		margin: 4px 0 10px;
		scroll-margin-top: 12px;
	}
	.search.big {
		max-width: none;
		height: 42px;
		margin-bottom: 12px;
		background: var(--raised);
	}
	.search.big input {
		font-size: 15px;
	}
	.lab {
		display: flex;
		gap: 10px;
		align-items: center;
		padding: 5px 0;
		border-top: 1px solid #1c2632;
	}
	.lab:first-of-type {
		border-top: 0;
	}
	.mcp-snip {
		margin-left: auto;
		font-size: 11px;
		color: var(--muted);
	}
	.mcp-snip summary {
		cursor: pointer;
	}
	.mcp-snip .mono {
		font-size: 11px;
		overflow-wrap: anywhere;
	}
	.dpwg {
		margin-top: 10px;
		padding-top: 8px;
		border-top: 1px solid #1c2632;
	}
	.chip.untrusted {
		font-size: 10px;
		color: var(--watch);
		border-color: rgba(224, 168, 74, 0.45);
	}
	/* On a phone the MCP call may wrap, on its own line under the disclaimer. */
	/* Below desktop the MCP call takes its own line under the disclaimer, so the text keeps its width. */
	@media (max-width: 1100px) {
		.disc {
			flex-wrap: wrap;
		}
		.mcp-snip {
			flex-basis: 100%;
			margin-left: 0;
		}
	}
	@media (max-width: 760px) {
		/* The drug's code and genes drop under the box instead of pushing the page sideways. */
		.search.big {
			flex-wrap: wrap;
			height: auto;
			min-height: 42px;
			padding-top: 6px;
			padding-bottom: 6px;
		}
		.search.big input {
			flex: 1 1 60%;
			min-width: 0;
		}
	}
</style>

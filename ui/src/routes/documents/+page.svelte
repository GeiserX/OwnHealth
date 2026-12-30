<script lang="ts">
	import { appForm } from '#lib/actions/appForm';
	// Documents vault: every file imported for the profile, newest first, by type, with full-text search
	// over the page text (needs read:documents_text; filenames are always searchable).
	import '#lib/components/pages2/pages2.css';
	import { page } from '$app/state';
	import { untrack } from 'svelte';
	import { listDocuments, listJobs, retractDocument } from '#lib/api';
	import type { DocumentSummary, JobInfo } from '#lib/api/types';
	import DocumentFileLink from '#lib/components/pages2/DocumentFileLink.svelte';
	import DocumentFacts from '#lib/components/pages2/DocumentFacts.svelte';
	import NotReady from '#lib/components/pages1/NotReady.svelte';
	import { errText, Loader, tf } from '#lib/components/pages1/util.svelte';
	import { ApiError } from '#lib/api/core';
	import { focusOnOpen } from '#lib/actions/focusOnOpen';
	import { day, plain } from '#lib/components/pages2/fmt';
	import { documentState, documentYears, scannerLayerNote } from '#lib/logic/documents';
	import { docsFilter } from '#lib/logic/search';
	import { cgmDoc } from '#lib/logic/cgm_import';
	import { t } from '#lib/i18n/index.svelte';
	import { currentProfile } from '#lib/state/app.svelte';

	const prof = $derived(currentProfile());
	const docs = new Loader<DocumentSummary[]>();
	// The newest import job per document: a file is "imported" only once its job is done.
	let jobs = $state<Record<string, JobInfo>>({});
	let q = $state('');
	let applied = $state('');
	let type = $state('');
	// The search term lives in page state only, never in the address (#490): a term that names a
	// diagnosis, a test or a person reaches no copied link, bookmark or history list, and a reload drops
	// it. The top-bar search hands its term over in page.state.q (searchNav); each top-bar search is a
	// new navigation with a new state, so the same search after a Clear applies again (#487). A
	// navigation with no term, such as the plain Documents view, clears the filter.
	$effect(() => {
		const f = docsFilter(page.state);
		untrack(() => {
			q = f.q;
			applied = f.applied;
		});
	});
	function search(term: string) {
		applied = term.trim();
	}
	let retracting = $state<string | null>(null);
	let showingFacts = $state<string | null>(null);
	let reason = $state('');
	let actionError = $state<string | null>(null);

	function load() {
		const slug = prof?.slug;
		if (!slug) return;
		docs.run(async () => (await listDocuments(slug, { q: applied || undefined, type: type || undefined })).items, slug);
		listJobs()
			.then((r) => {
				const m: Record<string, JobInfo> = {};
				for (const j of r.jobs) if (j.document_id && !m[j.document_id]) m[j.document_id] = j;
				jobs = m;
			})
			.catch(() => (jobs = {}));
	}
	$effect(() => {
		void prof?.slug;
		void applied;
		void type;
		load();
	});
	// Types seen in the unfiltered list, so the chips do not vanish once one is picked.
	let seenTypes = $state<string[]>([]);
	$effect(() => {
		for (const d of docs.data ?? []) if (d.doc_type && !seenTypes.includes(d.doc_type)) seenTypes = [...seenTypes, d.doc_type];
	});
	$effect(() => {
		void prof?.slug;
		seenTypes = [];
		showingFacts = null;
		type = '';
	});
	// A viewer reads; uploading and retracting are for the roles that write.
	const canWrite = $derived(!!prof && prof.role !== 'viewer');
	// Not shared with you: nothing on this screen can work, so only the lock shows.
	const denied = $derived(docs.error instanceof ApiError && docs.error.status === 403);
	const canText = $derived(prof?.scopes.includes('read:documents_text') ?? false);
	const rows = $derived(docs.data ?? []);
	const byYear = $derived(documentYears(rows, t('i2_undated')));
	let recoveryWarning = $state<string | null>(null);
	let recoveryAccepted = $state(false);
	function toggleRetraction(id: string) {
		retracting = retracting === id ? null : id;
		reason = '';
		actionError = null;
		recoveryWarning = null;
		recoveryAccepted = false;
	}
	let retractBusy = $state(false);
	async function retract(id: string) {
		if (retractBusy || (recoveryWarning === id && !recoveryAccepted)) return;
		retractBusy = true;
		actionError = null;
		try {
			await retractDocument(id, reason.trim(), recoveryWarning === id && recoveryAccepted);
			retracting = null;
			reason = '';
			load();
		} catch (e) {
			if (e instanceof ApiError && e.code === 'gadgetbridge_recovery_unverified') {
				recoveryWarning = id;
				recoveryAccepted = false;
			} else {
				actionError = errText(e);
			}
		} finally {
			retractBusy = false;
		}
	}
	// a LibreView or Dexcom Clarity export reads as a CGM export from its vendor, not as "Other"
	const vendorName = (p: string) => (t('fu_k_' + p) === 'fu_k_' + p ? p : t('fu_k_' + p));
	const flagWords = (f: Record<string, unknown>) => Object.keys(f).filter((k) => k === 'possible_injection' || k === 'hidden_text');
</script>

<div class="ph">
	<div>
		<h1>{t('i2_docs')}</h1>
		<div class="sub">{prof?.display_name ?? ''} · {t('i2_docs_sub')}</div>
	</div>
	<div class="right">{#if canWrite && !denied}<a class="btn pri" href="/import-review">{t('i2_upload')}</a>{/if}</div>
</div>

{#if denied}
	<div class="card"><NotReady error={docs.error} /></div>
{:else}

<form use:appForm
	class="search big"
	role="search"
	onsubmit={(e) => {
		e.preventDefault();
		search(q);
	}}
>
	<svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="#9aa3b2" stroke-width="2" aria-hidden="true"><circle cx="11" cy="11" r="7" /><path d="m20 20-3.5-3.5" /></svg>
	<input autocomplete="off" bind:value={q} placeholder={canText ? t('i2_docs_q') : t('i2_docs_q_name')} aria-label={t('i2_docs_q')} />
	{#if applied}<button type="button" class="btn sm" onclick={() => { q = ''; search(''); }}>{t('i2_clear')}</button>{/if}
</form>
<div class="filters">
	<span class="lab">{t('i2_type')}</span>
	<button class="chip" class:on={!type} aria-pressed={!type} onclick={() => (type = '')}>{t('i2_all')}</button>
	{#each seenTypes as ty (ty)}<button class="chip" class:on={type === ty} aria-pressed={type === ty} onclick={() => (type = ty)}>{t('i2_dt_' + ty)}</button>{/each}
	{#if !canText}<span class="dim" style="font-size:11.5px;margin-left:8px">{t('i2_docs_notext')}</span>{/if}
</div>

{#if docs.error}
	<div class="card"><NotReady error={docs.error} onretry={load} /></div>
{:else if docs.loading && !docs.data}
	<div class="card"><div class="empty">{t('loading')}</div></div>
{:else if !rows.length}
	<div class="card"><div class="empty">{applied ? tf('i2_docs_nohit', { q: applied }) : t('i2_docs_none')}</div></div>
{:else}
	<div class="card" style="padding:6px 6px 2px">
		<div class="tscroll">
		<table class="t stack docs">
			<thead><tr><th>{t('i2_date')}</th><th>{t('i2_type')}</th><th>{t('i2_doc')}</th><th class="wide">{t('i2_provider')}</th><th class="wide" style="text-align:right">{t('i2_pages')}</th><th>{t('i2_state')}</th><th></th></tr></thead>
			<tbody>
				{#each byYear as [year, list] (year)}
					<tr class="yr-row"><td colspan="7">{year}</td></tr>
					{#each list as d (d.id)}
						{@const cgm = cgmDoc(d.flags)}
						{@const provider = cgm ? vendorName(cgm.vendor) : d.provider_name}
						{@const docState = documentState(d, jobs[d.id]?.state)}
						<tr class:gone={d.status === 'retracted'}>
							<td class="num" style="white-space:nowrap">{day(d.evidence_day)}</td>
							<td><span class="chip">{cgm ? t('i2_dt_cgm') : t('i2_dt_' + (d.doc_type ?? 'other'))}</span></td>
							<td class="doc">
								<DocumentFileLink id={d.id} label={plain(d.filename) || d.id.slice(0, 8)} docType={d.doc_type} profile={prof} />
								<div class="dim tab">{provider ?? '—'} · {t('i2_pages')}: {d.pages ?? '—'}</div>
								{#if scannerLayerNote(d.flags)}<div class="dim snip" title={t('i2_scanner_layer_unused')}>{t('i2_scanner_layer_unused')}</div>{/if}
								{#if d.reading === 'failed' && canWrite}<div class="dim">{t('i2_reading_failed')}</div>{/if}
								{#if d.snippet}<div class="dim snip">{plain(d.snippet).replace(/<\/?b>/g, '')}</div>{/if}
							</td>
							<td class="wide" data-label={t('i2_provider')}>{provider ?? '—'}</td>
							<td class="num wide" style="text-align:right" data-label={t('i2_pages')}>{d.pages ?? '—'}</td>
							<td class="st">
								{#if docState === 'retracted'}<span class="pill p-stale"><i aria-hidden="true"></i>{t('i2_retracted')}</span>
								{:else if docState === 'review'}<a class="pill p-watch" href="/import-review?doc={d.id}"><i aria-hidden="true"></i>{tf('i2_to_review', { n: d.open_review })}</a>
								{:else if docState === 'imported'}<span class="pill p-ok"><i aria-hidden="true"></i>{t('i2_imported')}</span>
								{:else}<span class="pill {docState === 'dead' ? 'p-out' : 'p-info'}" title={d.reading ? '' : (jobs[d.id]?.last_error ?? '')}><i aria-hidden="true"></i>{t('i2_job_' + docState)}</span>{/if}
								{#each flagWords(d.flags) as fw (fw)} <span class="pill p-out" title="trust: untrusted_text"><i aria-hidden="true"></i>{t('i2_flag_' + fw)}</span>{/each}
							</td>
							<td class="acts-cell" style="text-align:right">
								{#if d.status === 'active'}
									<button class="btn sm" aria-expanded={showingFacts === d.id} onclick={() => (showingFacts = showingFacts === d.id ? null : d.id)}>{t('arc_facts')}</button>
									{#if canWrite && (d.flags?.clinical_archive || d.flags?.archive_source)}
										<a class="btn sm" href="/import-review?doc={d.id}">{t('arc_review')}</a>
									{/if}
								{/if}
								{#if canWrite && d.status !== 'retracted'}<button class="btn sm no" disabled={retractBusy} onclick={() => toggleRetraction(d.id)} aria-expanded={retracting === d.id}>{t('i2_retract')}</button>{/if}
							</td>
						</tr>
						{#if d.status === 'active' && showingFacts === d.id}
							<tr><td colspan="7"><DocumentFacts id={d.id} name={plain(d.filename)} /></td></tr>
						{/if}
						{#if retracting === d.id}
							<tr>
								<td colspan="7">
									<form use:appForm class="p2row" onsubmit={(e) => { e.preventDefault(); retract(d.id); }} use:focusOnOpen={{ oncancel: () => (retracting = null) }}>
										<span class="muted" style="font-size:12px">{t('i2_retract_d')}</span>
										{#if recoveryWarning === d.id}
											<div role="alert" class="p2err">
												<label><input type="checkbox" required bind:checked={recoveryAccepted} /> {t('i2_gadgetbridge_recovery')}</label>
											</div>
										{/if}
										<input autocomplete="off" class="p2in" style="flex:1;min-width:140px" bind:value={reason} required placeholder={t('i2_reject_reason')} aria-label={t('i2_reject_reason')} />
										<button class="btn sm" type="button" onclick={() => (retracting = null)}>{t('i2_cancel')}</button>
										<button class="btn sm no" type="submit" disabled={retractBusy || (recoveryWarning === d.id && !recoveryAccepted)}>{t('i2_retract')}</button>
									</form>
									{#if actionError}<div class="p2err" role="alert">{actionError}</div>{/if}
								</td>
							</tr>
						{/if}
					{/each}
				{/each}
			</tbody>
		</table>
		</div>
	</div>
{/if}
{/if}

<style>
	.search.big {
		max-width: none;
		height: 40px;
		margin-bottom: 10px;
		background: var(--raised);
	}
	.yr-row td {
		font-size: 12px;
		font-weight: 650;
		color: var(--muted);
		background: transparent !important;
		padding-top: 10px;
	}
	.gone td {
		opacity: 0.55;
	}
	/* width 0 with min-width 100%: the snippet takes the cell's width and never widens the table. */
	.snip {
		font-size: 11.5px;
		width: 0;
		min-width: 100%;
		max-width: 520px;
		overflow: hidden;
		text-overflow: ellipsis;
		white-space: nowrap;
	}
	a.pill {
		text-decoration: none;
	}
	.doc :global(a) {
		overflow-wrap: break-word;
	}
	.tab {
		display: none;
		font-size: 11.5px;
	}
	.st :global(.pill) {
		white-space: nowrap;
		margin: 1px 0;
	}
	/* Tablet: seven columns do not fit, so provider and pages move under the document name. */
	@media (min-width: 761px) and (max-width: 1100px) {
		.docs .wide {
			display: none;
		}
		.tab {
			display: block;
		}
	}
	/* Phone: the document name leads each block, then date, type, provider and status, then Retirar. */
	@media (max-width: 760px) {
		.docs tr:not(.yr-row) {
			display: flex;
			flex-wrap: wrap;
			align-items: center;
			gap: 2px 0;
		}
		.docs td.doc {
			order: -1;
			flex-basis: 100%;
			font-weight: 560;
			color: var(--text);
			font-size: 12.5px;
		}
		.docs td.acts-cell {
			flex-basis: 100%;
		}
		/* The date is a detail here, not the heading: it sits on the details line. */
		.docs tr:not(.yr-row) td:first-child {
			width: auto;
			font-weight: 400;
			color: var(--muted);
			font-size: 12px;
			margin-right: 10px;
		}
	}
</style>

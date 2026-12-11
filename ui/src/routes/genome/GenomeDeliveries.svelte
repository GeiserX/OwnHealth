<script lang="ts">
	// What a lab delivered: the files with their role and integrity, and the genomes they led to. The
	// owner adds a delivery from its manifest (a step-up review first, then the save) and asks for a
	// check of the files. No answer carries a file's path, only its folder's name.
	import { checkGenomeDelivery, getGenomeDeliveries, importGenomeDelivery, reviewGenomeDelivery } from '#lib/api';
	import type { GenomeAsset, GenomeDeliveries, GenomeDeliveryReview } from '#lib/api/types';
	import { ApiError } from '#lib/api/core';
	import NotReady from '#lib/components/pages1/NotReady.svelte';
	import { errText, Loader, tf, tp } from '#lib/components/pages1/util.svelte';
	import { day } from '#lib/components/pages2/fmt';
	import { withStepUp } from '#lib/components/pages2/stepup.svelte';
	import { i18n, t } from '#lib/i18n/index.svelte';
	import { intlLocale } from '#lib/i18n/langs';
	import { assayText, bytesText, canSave, problemText, reviewFits, reviewProblemText, roleText, storageText, suggestedDatasets } from '#lib/logic/genome_deliveries';

	let { profile }: { profile: string } = $props();

	const view = new Loader<GenomeDeliveries>();
	let attempt = $state(0);
	$effect(() => {
		const p = profile;
		view.run(() => getGenomeDeliveries(p), `${p}/${attempt}`);
	});
	const data = $derived(view.data);
	// No genome access: the findings above already say so.
	const failed = $derived(view.error && !(view.error instanceof ApiError && view.error.status === 403) ? view.error : null);
	const locale = $derived(intlLocale(i18n.lang));

	const tone: Record<GenomeAsset['integrity'], string> = {
		verified: 'p-ok',
		unchecked: 'p-watch',
		problem: 'p-out',
		unavailable: 'p-stale'
	};

	// ---- checking files ----
	let checkNote = $state<Record<string, string>>({});
	async function check(id: string) {
		try {
			const r = await checkGenomeDelivery(profile, id);
			checkNote = { ...checkNote, [id]: tp('gdl_check_queued', r.files) };
			attempt++;
		} catch (e) {
			checkNote = { ...checkNote, [id]: errText(e) };
		}
	}

	// ---- adding a delivery ----
	let adding = $state(false);
	let manifest = $state('');
	let review = $state<GenomeDeliveryReview | null>(null);
	// The exact manifest text `review` checked: the review shows, and saves, only while the input is
	// still that text. Any change (typing, another file, a failed review) needs a new review.
	let reviewedFor = $state<string | null>(null);
	const current = $derived(review && reviewFits(reviewedFor, manifest) ? review : null);
	let chosen = $state<string[]>([]);
	let busy = $state(false);
	let addError = $state<string | null>(null);
	let saved = $state(false);
	let fileEl = $state<HTMLInputElement>();

	function forget() {
		review = null;
		reviewedFor = null;
		chosen = [];
	}

	function reset() {
		adding = false;
		manifest = '';
		forget();
		addError = null;
	}

	async function picked() {
		forget();
		const f = fileEl?.files?.[0];
		if (f) manifest = await f.text();
	}

	function edited() {
		if (!reviewFits(reviewedFor, manifest)) forget();
	}

	async function runReview(e: SubmitEvent) {
		e.preventDefault();
		if (!manifest.trim()) return;
		const text = manifest;
		forget();
		busy = true;
		addError = null;
		saved = false;
		try {
			const r = await withStepUp(() => reviewGenomeDelivery(profile, text));
			review = r;
			reviewedFor = text;
			chosen = suggestedDatasets(r.datasets);
		} catch (err) {
			addError = errText(err);
		} finally {
			busy = false;
		}
	}

	async function save() {
		const text = reviewedFor;
		if (!current || text === null) return;
		busy = true;
		addError = null;
		try {
			await withStepUp(() => importGenomeDelivery(profile, text, chosen));
			reset();
			saved = true;
			attempt++;
		} catch (err) {
			addError = errText(err);
		} finally {
			busy = false;
		}
	}
</script>

{#if failed || (data && (data.deliveries.length || data.can_manage || data.withheld.raw + data.withheld.sensitive + data.withheld.minor_rule))}
	<section class="card gdl" aria-labelledby="gdl-h">
		<div class="top">
			<h3 id="gdl-h">{t('gdl_title')}</h3>
			{#if data?.can_manage && !adding}
				<button class="btn sm" onclick={() => ((adding = true), (saved = false))}>{t('gdl_add')}</button>
			{/if}
		</div>
		<p class="muted intro">{t('gdl_intro')}</p>
		{#if saved}<div class="note" role="status">{t('gdl_imp_saved')}</div>{/if}

		{#if adding}
			<form class="add" aria-labelledby="gdl-add-h" onsubmit={runReview}>
				<h4 id="gdl-add-h">{t('gdl_imp_title')}</h4>
				<p class="muted">{t('gdl_imp_help')}</p>
				<label class="lbl">
					<span>{t('gdl_imp_file')}</span>
					<input bind:this={fileEl} type="file" accept=".json,application/json" onchange={picked} />
				</label>
				<label class="lbl">
					<span>{t('gdl_imp_paste')}</span>
					<textarea rows="4" bind:value={manifest} oninput={edited} spellcheck="false"></textarea>
				</label>
				<div class="row">
					<button class="btn sm pri" type="submit" disabled={busy || !manifest.trim()}>{t('gdl_imp_review')}</button>
					<button class="btn sm" type="button" onclick={reset}>{t('i2_cancel')}</button>
				</div>
				{#if addError}<div class="err" role="alert">{addError}</div>{/if}
			</form>

			{#if current}
				<div class="review" role="region" aria-labelledby="gdl-rev-h">
					<h4 id="gdl-rev-h">{tf('gdl_imp_for', { name: current.profile.display_name })}</h4>
					<dl class="facts">
						<dt>{t('gdl_sample')}</dt><dd class="num">{current.delivery.sample_id}</dd>
						<dt>{t('gdl_supplier')}</dt><dd>{current.delivery.supplier}</dd>
						<dt>{t('gdl_assay')}</dt><dd>{assayText(current.delivery.assay, t)}</dd>
						<dt>{t('gdl_build')}</dt><dd>{current.delivery.build}</dd>
						{#if current.received_on}<dt>{t('gdl_received_label')}</dt><dd class="num">{current.received_on}</dd>{/if}
						{#if current.delivery.revision}<dt>{t('gdl_revision_label')}</dt><dd>{current.delivery.revision}</dd>{/if}
						{#if current.delivery.source_ref}<dt>{t('gdl_source_ref')}</dt><dd>{current.delivery.source_ref}</dd>{/if}
					</dl>
					<h5>{tp('gdl_files_n', current.files.length)}</h5>
					<ul class="files">
						{#each current.files as f (f.key)}
							<li>
								<b>{f.label ?? roleText(f.role, t)}</b>
								{#if f.label}<span class="dim">{roleText(f.role, t)}</span>{/if}
								<span class="dim">{storageText(f, t, tf)}</span>
								{#if bytesText(f.size, locale)}<span class="dim num">{bytesText(f.size, locale)}</span>{/if}
							</li>
						{/each}
					</ul>
					{#if current.problems.length}
						<ul class="problems" aria-label={t('gdl_imp_problems')}>
							{#each current.problems as pr, i (i)}
								<li><span aria-hidden="true">{'⚠ '}</span>{reviewProblemText(pr, current.files, t, tf)}</li>
							{/each}
						</ul>
					{/if}
					{#if current.datasets.length}
						<fieldset>
							<legend>{t('gdl_imp_datasets')}</legend>
							{#each current.datasets as d (d.id)}
								<label class="pick">
									<input type="checkbox" value={d.id} bind:group={chosen} />
									{tf('gdl_dataset', { assay: assayText(d.assay.toLowerCase(), t), date: day(d.imported_at) })}
									<span class="dim">{d.build}</span>
									{#if d.suggested}<span class="pill p-ok">{t('gdl_imp_suggested')}</span>{/if}
								</label>
							{/each}
						</fieldset>
					{/if}
					<div class="row">
						<button class="btn sm pri" onclick={save} disabled={busy || !canSave(current.problems)}>{t('gdl_imp_save')}</button>
						<button class="btn sm" onclick={reset}>{t('i2_cancel')}</button>
					</div>
				</div>
			{/if}
		{/if}

		{#if failed}
			<NotReady error={failed} onretry={() => attempt++} />
		{:else if data}
			{#if !data.deliveries.length}
				<div class="empty">{t('gdl_empty')}</div>
			{/if}
			<ul class="rows">
				{#each data.deliveries as d (d.id)}
					<li aria-label={tf('gdl_aria', { supplier: d.supplier, assay: assayText(d.assay, t) })}>
						<div class="head">
							<b>{d.supplier}</b>
							<span>{assayText(d.assay, t)}</span>
							<span class="dim">{d.build}</span>
							{#each Object.entries(d.integrity) as [k, n] (k)}
								{#if n}<span class="pill {tone[k as GenomeAsset['integrity']]}"><i aria-hidden="true"></i>{tp('gdl_n_' + k, n)}</span>{/if}
							{/each}
						</div>
						<div class="meta dim num">
							<span>{t('gdl_sample')} {d.sample_id}</span>
							{#if d.received_on}<span>{tf('gdl_received', { date: d.received_on })}</span>{/if}
							{#if d.revision}<span>{tf('gdl_revision', { v: d.revision })}</span>{/if}
							{#if d.source_ref}<span>{t('gdl_source_ref')} {d.source_ref}</span>{/if}
							{#if d.revisions > 1}<span>{tp('gdl_corrected', d.revisions - 1)}</span>{/if}
						</div>
						{#if d.assets.length}
							<ul class="files" aria-label={t('gdl_files')}>
								{#each d.assets as a (a.id)}
									<li>
										<b>{a.label ?? roleText(a.role, t)}</b>
										{#if a.label}<span class="dim">{roleText(a.role, t)}</span>{/if}
										<span class="pill {tone[a.integrity]}"><i aria-hidden="true"></i>{a.checking ? t('gdl_checking') : t('gdl_int_' + a.integrity)}</span>
										<span class="dim">{storageText(a, t, tf)}</span>
										{#if bytesText(a.byte_size, locale)}<span class="dim num">{bytesText(a.byte_size, locale)}</span>{/if}
										{#if a.integrity === 'problem' && problemText(a.verification_state, t)}
											<div class="warn">{problemText(a.verification_state, t)}</div>
										{/if}
									</li>
								{/each}
							</ul>
						{/if}
						<div class="meta">
							<span class="dim">{t('gdl_led_to')}</span>
							{#if d.datasets.length}
								{#each d.datasets as ds (ds.id)}
									<span>{tf('gdl_dataset', { assay: assayText(ds.assay.toLowerCase(), t), date: day(ds.imported_at) })}</span>
								{/each}
							{:else}
								<span class="muted">{t('gdl_no_datasets')}</span>
							{/if}
						</div>
						{#if data.can_manage && d.assets.some((a) => a.storage !== 'unavailable')}
							<div class="row">
								<button class="btn sm" onclick={() => check(d.id)} aria-describedby={checkNote[d.id] ? `gdl-chk-${d.id}` : undefined}>{t('gdl_check')}</button>
								{#if checkNote[d.id]}<span id="gdl-chk-{d.id}" class="muted" role="status">{checkNote[d.id]}</span>{/if}
							</div>
						{/if}
					</li>
				{/each}
			</ul>
			{#if data.withheld.raw}<div class="muted lock"><span aria-hidden="true">{'🔒 '}</span>{tp('gdl_withheld_raw', data.withheld.raw)}</div>{/if}
			{#if data.withheld.sensitive}<div class="muted lock"><span aria-hidden="true">{'🔒 '}</span>{tp('gdl_withheld_sensitive', data.withheld.sensitive)}</div>{/if}
			{#if data.withheld.minor_rule}<div class="muted lock"><span aria-hidden="true">{'🔒 '}</span>{tp('gdl_withheld_minor', data.withheld.minor_rule)}</div>{/if}
		{/if}
	</section>
{/if}

<style>
	.gdl {
		margin-top: 12px;
	}
	.top {
		display: flex;
		align-items: center;
		gap: 8px;
		justify-content: space-between;
	}
	.intro {
		margin: 4px 0 8px;
		font-size: 12px;
	}
	.rows,
	.files,
	.problems {
		list-style: none;
		margin: 0;
		padding: 0;
	}
	.rows > li {
		padding: 10px 0;
		border-top: 1px solid var(--line);
	}
	.rows > li:first-child {
		border-top: 0;
	}
	.head,
	.meta,
	.row {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: 4px 10px;
	}
	.head {
		font-size: 12.5px;
	}
	.meta {
		margin-top: 4px;
		font-size: 11.5px;
	}
	.row {
		margin-top: 8px;
	}
	.files {
		margin-top: 6px;
	}
	.files li {
		display: flex;
		flex-wrap: wrap;
		align-items: center;
		gap: 2px 10px;
		padding: 3px 0;
		font-size: 12px;
	}
	.warn {
		flex-basis: 100%;
		color: var(--out, var(--text));
		font-size: 11.5px;
	}
	.add,
	.review {
		margin: 8px 0 12px;
		padding: 10px;
		border: 1px solid var(--line);
		border-radius: 8px;
	}
	.lbl {
		display: flex;
		flex-direction: column;
		gap: 4px;
		margin-top: 8px;
		font-size: 12px;
	}
	textarea {
		font-family: var(--mono, monospace);
		font-size: 11.5px;
	}
	.facts {
		display: grid;
		grid-template-columns: max-content 1fr;
		gap: 2px 12px;
		font-size: 12px;
	}
	.facts dt {
		color: var(--dim, inherit);
	}
	.facts dd {
		margin: 0;
	}
	.problems li {
		margin-top: 4px;
		font-size: 12px;
	}
	fieldset {
		margin-top: 8px;
		border: 0;
		padding: 0;
	}
	legend {
		font-size: 12px;
		margin-bottom: 4px;
	}
	.pick {
		display: flex;
		align-items: center;
		gap: 8px;
		font-size: 12px;
	}
	.lock {
		margin-top: 6px;
		font-size: 11.5px;
	}
	.err {
		margin-top: 6px;
		color: var(--out, var(--text));
		font-size: 12px;
	}
</style>

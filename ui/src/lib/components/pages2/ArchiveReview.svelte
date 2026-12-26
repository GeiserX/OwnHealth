<script lang="ts">
	import { approveArchive, previewArchive, type ArchiveRow, type ArchiveOutcome } from '#lib/api/archive';
	import { ApiError, documentFileUrl, getReviewItem, rejectReview } from '#lib/api';
	import { errText, Loader, tf } from '#lib/components/pages1/util.svelte';
	import { t } from '#lib/i18n/index.svelte';
	import ReviewRowEditor from './ReviewRowEditor.svelte';
	import { appForm } from '#lib/actions/appForm';
	import { focusOnOpen } from '#lib/actions/focusOnOpen';
	import { asksDateOrder } from '#lib/logic/date_order';

	let { id, name, person, answers = 0, ready = true, waits = () => false, onask, ondone }: {
		id: string;
		name: string;
		person: string;
		/** How often the date order was answered here. Each answer can date the rows again, so the preview is read anew. */
		answers?: number;
		/** False until the page knows which rows wait: no row is approved or edited before. */
		ready?: boolean;
		/** Whether the date of a row waits for the date order of the document. `onask` leads to that question. */
		waits?: (key: string) => boolean;
		onask?: () => void;
		/** `refused`: this document, when the server refused a decision until its date order is answered. */
		ondone: (refused?: string) => void;
	} = $props();
	const data = new Loader<Awaited<ReturnType<typeof previewArchive>>>();
	const rows = $derived(data.data?.rows ?? []);
	const outcomes: ArchiveOutcome[] = ['exact', 'linked', 'ambiguous', 'conflict', 'unmatched', 'identity', 'source_unavailable', 'skipped'];
	const counts = $derived.by(() => {
		const counts = new Map<ArchiveOutcome, number>();
		for (const row of rows) counts.set(row.outcome, (counts.get(row.outcome) ?? 0) + 1);
		return counts;
	});
	const exact = $derived(counts.get('exact') ?? 0);
	const candidate = new Loader<Awaited<ReturnType<typeof getReviewItem>>>();
	let editing = $state<string>();
	const observation = $derived(candidate.data?.payload.observation as Record<string, string | number | null> | undefined);
	let selected = $state<string>();
	let rejecting = $state(false);
	let reason = $state('');
	let busy = $state(false);
	let error = $state('');
	let accepted = $state<number>();
	/** The preview that the server refused with the question about a saved result. A "yes" to it counts for that preview only. */
	let askedOn: string | undefined;
	function load() { return data.run(() => previewArchive(id), id); }
	function refresh() {
		error = '';
		return load();
	}
	$effect(() => { void id; void answers; error = ''; void load(); });

	/** The question of the server, when it asks if the row is another result than a saved one. The editor of the row shows it. */
	async function decide(action: () => Promise<number | undefined>): Promise<string | undefined> {
		if (busy) return;
		busy = true;
		error = '';
		const at = id;
		const version = data.data?.version;
		try {
			accepted = await action();
			selected = undefined;
			editing = undefined;
			rejecting = false;
			await load();
			ondone();
		} catch (e) {
			const question = e instanceof ApiError && e.code === 'result_may_be_saved' ? e.detail.question : undefined;
			let asks = typeof question === 'string' ? question : undefined;
			if (!asks) error = asksDateOrder(e) ? errText(e) : t('arc_error');
			await load();
			if (asks) {
				askedOn = version;
				// the rows changed meanwhile: a question about the earlier ones is no question about these
				if (data.data?.version !== version) {
					asks = undefined;
					error = t('arc_error');
				}
			}
			// the page still has the document as it was before its date order was open
			if (asksDateOrder(e)) ondone(at);
			return asks;
		} finally {
			busy = false;
		}
	}

	function approve(row?: ArchiveRow, target?: string, edits?: Record<string, unknown>, separateFor?: string) {
		const version = data.data?.version;
		if (!version) return Promise.resolve();
		if (separateFor && version !== askedOn) {
			error = t('arc_error');
			return Promise.resolve();
		}
		// a correction that is open already is sent: the server says when its date waits
		if (onask && !edits && (row ? waits(row.key) : rows.some((r) => r.outcome === 'exact' && waits(r.key)))) {
			onask();
			return Promise.resolve();
		}
		return decide(async () => (await approveArchive(id, version, row?.key, target, edits, separateFor)).accepted);
	}

	function reject(row: ArchiveRow) {
		const why = reason.trim();
		if (!why) return;
		void decide(async () => {
			await rejectReview(row.key, why);
			return undefined;
		});
	}

	function openEditor(key: string) {
		if (onask && waits(key)) return onask();
		rejecting = false;
		editing = key;
		void candidate.run(() => getReviewItem(key), key);
	}

	function toggle(row: ArchiveRow) {
		editing = undefined;
		rejecting = false;
		selected = selected === row.key ? undefined : row.key;
	}

	function reasonText(reason: string) {
		return ['invalid_line', 'unknown_field', 'needs_scope', 'bad_source', 'check_row', 'too_many_matches', 'clock_not_kept'].includes(reason)
			? t('arc_reason_' + reason)
			: t('i2_reason_' + reason);
	}

	function values(value: string | null, unit: string | null) {
		return [value, unit].filter(Boolean).join(' ');
	}
</script>

<section class="card clinical-review" aria-label={t('arc_review')}>
	<div class="p2row">
		<h2>{t('arc_review')}</h2>
		<button class="btn sm" onclick={refresh} disabled={busy || data.loading}>{t('arc_refresh')}</button>
	</div>
	<p>{person} · {name}</p>
	{#if data.loading}<p role="status">{t('loading')}</p>{/if}
	{#if data.error || error}<p role="alert">{error || t('arc_error')}</p>{/if}
	{#if accepted != null}<p role="status">{tf('arc_accepted', { n: accepted })}</p>{/if}
	{#if !data.loading && !data.error && !rows.length}
		<p>{t('arc_empty')}</p>
	{/if}
	{#if rows.length}
		<ul class="archive-summary" aria-label={t('arc_summary')}>
			{#each outcomes as outcome (outcome)}
				{#if counts.has(outcome)}
					<li>{counts.get(outcome)} · {t('arc_' + outcome)}</li>
				{/if}
			{/each}
		</ul>
	{/if}
	{#if exact}
		<button class="btn pri" onclick={() => approve()} disabled={busy || data.loading || !ready}>
			{tf('arc_batch', { n: exact })}
		</button>
		<p class="dim">{t('arc_batch_help')}</p>
	{/if}
	{#if rows.length}
		<ul class="archive-rows">
			{#each rows as row (row.key)}
				<li>
					<button class="btn sm row-toggle" aria-expanded={selected === row.key}
						aria-controls={`arc-row-${id}-${row.key}`} onclick={() => toggle(row)}>
						<span>{row.label ?? (row.line == null ? t('arc_row') : tf('arc_line', { n: row.line }))}</span>
						<span class="dim">{t('arc_' + row.outcome)}</span>
					</button>
					<div class="archive-detail" id={`arc-row-${id}-${row.key}`} hidden={selected !== row.key}>
						{#if selected === row.key}
							{#if row.kind}<div class="dim">{t('arc_kind_' + row.kind)}</div>{/if}
							{#if row.line != null}<div class="dim">{tf('arc_line', { n: row.line })}</div>{/if}
							{#if row.value || row.detail || row.date}
								<p>{[values(row.value, row.unit), row.detail, row.date].filter(Boolean).join(' · ')}</p>
							{/if}
							{#if row.reasons.length}
								<p class="dim">{row.reasons.map(reasonText).join(' · ')}</p>
							{/if}
							{#if row.document_id && row.page}
								<a href="{documentFileUrl(row.document_id)}#page={row.page}" target="_blank" rel="noopener">
									{tf('arc_page', { n: row.page })}
								</a>
							{/if}
							{#if row.matches.length}
								<p>{t('arc_saved')}</p>
								<ul>
									{#each row.matches as match, index (match.id)}
										{@const fact = data.data?.facts?.[match.id]}
										{#if fact}
											<li>
												{[fact.label, values(fact.value, fact.unit), fact.detail, fact.date].filter(Boolean).join(' · ')}
												{#if match.exact && !row.matches_truncated && ['exact', 'ambiguous', 'identity'].includes(row.outcome)}
													<button class="btn sm" disabled={busy || data.loading || !ready} onclick={() => approve(row, match.id)}
														aria-label={tf('arc_link_to', {
															n: index + 1,
															record: [fact.label, values(fact.value, fact.unit), fact.date].filter(Boolean).join(' · ')
														})}>
														{t('arc_link')}
													</button>
												{/if}
											</li>
										{/if}
									{/each}
								</ul>
							{/if}
							{#if row.line == null && (row.outcome === 'unmatched' || row.outcome === 'linked')}
								<button class="btn sm" disabled={busy || data.loading || !ready} onclick={() => approve(row)}>
									{t(row.outcome === 'linked' ? 'arc_close' : 'arc_add')}
								</button>
							{/if}
							{#if row.outcome === 'conflict'}
								<p>{t(row.can_edit ? 'arc_conflict_edit' : 'arc_conflict_check')}</p>
							{/if}
							<!-- an open correction stays on screen when a new date changes what the row matches -->
							{#if row.can_edit || editing === row.key}
								{#if editing === row.key}
									{#if candidate.error}
										<p role="alert">{t('arc_error')}</p>
										<button class="btn sm" onclick={() => openEditor(row.key)}>{t('arc_refresh')}</button>
									{:else if candidate.loading}
										<p role="status">{t('loading')}</p>
									{:else if observation}
										{#if !row.can_edit}<p role="status">{t('arc_match_changed')}</p>{/if}
										<ReviewRowEditor obs={observation} busy={busy || data.loading || !row.can_edit}
											onsave={(edits, separateFor) => approve(row, undefined, edits, separateFor)}
											oncancel={() => (editing = undefined)} />
									{/if}
								{:else}
									<button class="btn sm" disabled={busy || data.loading || !ready} onclick={() => openEditor(row.key)}>{t('i2_edit')}</button>
								{/if}
							{/if}
							{#if row.line == null}
								{#if rejecting}
									<form use:appForm class="p2row" onsubmit={(event) => { event.preventDefault(); reject(row); }}
										use:focusOnOpen={{ oncancel: () => (rejecting = false) }}>
										<input autocomplete="off" class="p2in" bind:value={reason} required aria-label={t('i2_reject_reason')}
											placeholder={t('i2_reject_reason')} />
										<button type="submit" class="btn sm no" disabled={busy || data.loading || !reason.trim()}>{t('i2_reject')}</button>
										<button type="button" class="btn sm" onclick={() => (rejecting = false)}>{t('i2_cancel')}</button>
									</form>
								{:else}
									<button class="btn sm no" disabled={busy || data.loading} onclick={() => {
										editing = undefined;
										reason = '';
										rejecting = true;
									}}>{t('i2_reject')}</button>
								{/if}
							{/if}
						{/if}
					</div>
				</li>
			{/each}
		</ul>
	{/if}
</section>

<style>
	.clinical-review { min-width: 0; align-self: start; }
	h2 { font-size: 1rem; margin: 0; }
	p { margin: .45rem 0; }
	.archive-summary { display: flex; flex-wrap: wrap; gap: .25rem .85rem; list-style: none; padding: 0; }
	.archive-rows { list-style: none; padding: 0; margin: .65rem 0 0; }
	.archive-rows > li { border-top: 1px solid var(--line); padding: .35rem 0; }
	.row-toggle { width: 100%; justify-content: space-between; display: flex; flex-wrap: wrap; gap: .3rem; text-align: left; white-space: normal; }
	.archive-detail { padding: .4rem; overflow-wrap: anywhere; }
</style>

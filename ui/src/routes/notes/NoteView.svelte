<script lang="ts">
	// One note opened: its text, what it cites, and how it changed from any earlier version.
	import { getNote, noteHistory, type NoteDetail, type NoteVersion } from '#lib/api/notes';
	import type { ProfileSummary } from '#lib/api/types';
	import SourceChip from '#lib/components/SourceChip.svelte';
	import NotReady from '#lib/components/pages1/NotReady.svelte';
	import { openSource } from '#lib/components/pages1/source.svelte';
	import { Loader, tf } from '#lib/components/pages1/util.svelte';
	import { i18n, t } from '#lib/i18n/index.svelte';
	import { intlLocale } from '#lib/i18n/langs';
	import { diffCounts, lineDiff } from '#lib/logic/notes';

	let {
		profile, id, labels, editable, onedit, onretract, onrestore
	}: {
		profile: ProfileSummary;
		id: string;
		/** A cited source's name, when it is a record this person can list. */
		labels: Map<string, string>;
		editable: boolean;
		onedit: (note: NoteDetail) => void;
		onretract: (note: NoteDetail) => void;
		/** Write a retracted note's text again as a new note; absent when this person cannot. */
		onrestore?: (note: NoteDetail) => void;
	} = $props();

	const note = new Loader<NoteDetail>();
	const history = new Loader<NoteVersion[]>();
	let against = $state('');
	const when = $derived(new Intl.DateTimeFormat(intlLocale(i18n.lang), { dateStyle: 'medium', timeStyle: 'short' }));
	const earlier = $derived((history.data ?? []).filter((version) => version.id !== id));
	const base = $derived(earlier.find((version) => version.id === against) ?? null);
	const diff = $derived(base && note.data ? lineDiff(base.body, note.data.body) : null);
	const counts = $derived(diff ? diffCounts(diff) : null);

	function load() {
		const slug = profile.slug;
		void note.run(() => getNote(slug, id), slug + id);
		void history.run(async () => (await noteHistory(slug, id)).items, slug + id);
	}

	$effect(load);

	function versionName(version: NoteVersion) {
		return when.format(new Date(version.written_at)) + ' · ' + t('notes_by_' + version.author_kind);
	}
</script>

{#if note.error}
	<NotReady error={note.error} onretry={load} />
{:else if !note.data}
	<div class="dim" role="status">{t('loading')}</div>
{:else}
	{@const detail = note.data}
	<div class="meta dim">
		{versionName(detail)}
		{#if detail.sensitivity.length}<span class="chip">{t('i2_sens_chip')}</span>{/if}
		{#if detail.status !== 'current'}<span class="chip">{t('med_st_' + detail.status)}</span>{/if}
	</div>
	{#if base && !diff}
		<p class="dim" role="status">{t('notes_diff_too_long')}</p>
		<div class="body">{detail.body}</div>
	{:else if diff && counts}
		<p class="dim" role="status">{tf('notes_diff_counts', counts)}</p>
		<ol class="diff" aria-label={t('notes_compare') + ' ' + (base ? versionName(base) : '')}>
			{#each diff as line, index (index)}
				<li class={line.op}>
					{#if line.op !== 'same'}<span class="sr">{t(line.op === 'added' ? 'notes_diff_added' : 'notes_diff_removed')}: </span>{/if}
					<span aria-hidden="true" class="mark">{line.op === 'added' ? '+' : line.op === 'removed' ? '−' : ' '}</span>{line.text}
				</li>
			{/each}
		</ol>
	{:else}
		<div class="body">{detail.body}</div>
	{/if}

	<section aria-label={t('notes_sources')}>
		<h4>{t('notes_sources')}</h4>
		{#if detail.sources.length}
			<div class="chips">
				{#each detail.sources as src (src)}
					<SourceChip label={labels.get(src) ?? ''} name={t('notes_cite_unknown')} {src} onopen={openSource} />
				{/each}
			</div>
		{:else}
			<div class="dim">{t('notes_sources_none')}</div>
		{/if}
	</section>

	{#if detail.quotes.length}
		<section aria-label={t('notes_quotes')}>
			<h4>{t('notes_quotes')}</h4>
			{#each detail.quotes as quote (quote.id)}
				<blockquote>
					<div class="p2untrusted">{quote.quoted_text}{quote.clipped ? '…' : ''}</div>
					<SourceChip label={tf('notes_page', { n: quote.page_no })} src={quote.src_id} onopen={openSource} />
				</blockquote>
			{/each}
		</section>
	{/if}

	<section aria-label={t('notes_versions')}>
		<h4>{t('notes_versions')}</h4>
		{#if history.error}
			<NotReady error={history.error} onretry={load} />
		{:else if history.data && !earlier.length}
			<div class="dim">{t('notes_compare_only')}</div>
		{:else if history.data}
			<label class="compare">
				{t('notes_compare')}
				<select class="p2in" bind:value={against}>
					<option value="">{t('notes_compare_none')}</option>
					{#each earlier as version (version.id)}
						<option value={version.id}>{versionName(version)}{version.status === 'retracted' ? ' · ' + t('med_st_retracted') : ''}</option>
					{/each}
				</select>
			</label>
		{/if}
	</section>

	{#if detail.status === 'retracted'}
		{#if detail.status_reason}<p class="dim">{tf('notes_retracted_reason', { reason: detail.status_reason })}</p>{/if}
		{#if onrestore}
			<div class="p2row">
				<button type="button" class="btn sm" aria-haspopup="dialog" aria-describedby={'nt-restore-' + detail.id} onclick={() => onrestore(detail)}>
					{t('notes_restore')}
				</button>
				<span id={'nt-restore-' + detail.id} class="dim">{t('notes_restore_hint')}</span>
			</div>
		{/if}
	{/if}

	{#if editable && detail.status === 'current'}
		<div class="p2row">
			<button type="button" class="btn sm" aria-haspopup="dialog" onclick={() => onedit(detail)}>{t('me_correct')}</button>
			<button type="button" class="btn sm no" aria-haspopup="dialog" onclick={() => onretract(detail)}>{t('me_retract')}</button>
		</div>
	{/if}
{/if}

<style>
	.meta {
		display: flex;
		flex-wrap: wrap;
		gap: 4px 8px;
		align-items: baseline;
		font-size: 12px;
		margin-bottom: 6px;
	}
	.body {
		white-space: pre-wrap;
		overflow-wrap: anywhere;
		line-height: 1.5;
	}
	h4 {
		font-size: 12px;
		color: var(--muted);
		margin: 12px 0 4px;
	}
	.chips {
		display: flex;
		flex-wrap: wrap;
		gap: 4px 10px;
	}
	blockquote {
		margin: 0 0 8px;
		padding-left: 10px;
		border-left: 2px solid var(--line);
	}
	.compare {
		display: grid;
		gap: 4px;
		max-width: 420px;
	}
	.diff {
		list-style: none;
		margin: 0;
		padding: 0;
		font-size: 13px;
		line-height: 1.5;
		overflow-wrap: anywhere;
		white-space: pre-wrap;
	}
	.diff .added {
		background: color-mix(in srgb, var(--ok, #3fb950) 18%, transparent);
	}
	.diff .removed {
		background: color-mix(in srgb, var(--bad, #f85149) 18%, transparent);
		text-decoration: line-through;
	}
	.mark {
		display: inline-block;
		width: 1.2em;
		color: var(--muted);
	}
	.sr {
		position: absolute;
		width: 1px;
		height: 1px;
		overflow: hidden;
		clip: rect(0 0 0 0);
		white-space: nowrap;
	}
</style>

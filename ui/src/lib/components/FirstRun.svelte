<script lang="ts">
	// The first steps of a new record, one at a time: what the state is, and the one thing that comes next.
	// logic/first_run.ts picks the step. A viewer adds nothing, so a viewer gets no upload step.
	import NotReady from '#lib/components/pages1/NotReady.svelte';
	import { tp } from '#lib/components/pages1/util.svelte';
	import { t } from '#lib/i18n/index.svelte';
	import type { FirstRun } from '#lib/logic/first_run';

	let {
		run,
		canAdd,
		canManage,
		pollError = null,
		onretry,
		onhide,
		onsource
	}: {
		run: FirstRun;
		canAdd: boolean;
		canManage: boolean;
		/** Why the page stopped asking about a running import; only a click on Retry asks again. */
		pollError?: unknown;
		onretry: () => void;
		onhide: () => void;
		onsource: (src: string) => void;
	} = $props();

	const start = $derived(run.step === 'empty' && canAdd);
	// a viewer has no review page to work on, and a failure without an item has no row there: the file's own state is in Documents
	const importHref = $derived(!canAdd || (run.step === 'failed' && !run.failedItem) ? '/documents' : run.failedItem ? `/import-review?item=${encodeURIComponent(run.failedItem)}` : '/import-review');
</script>

<section class="card start" aria-labelledby="start-t" data-step={run.step}>
	<div class="hd">
		<div aria-live="polite">
			<h2 id="start-t">{start ? t('h1_start_t') : t('fr_' + run.step + '_t')}</h2>
			<p class="muted">
				{#if start}{t('h1_go_d')}
				{:else if run.step === 'held'}{tp('fr_held_d', run.waiting)}
				{:else if run.step === 'partial'}{tp('fr_partial_d', run.waiting)}
				{:else if !pollError || run.step === 'failed'}{t('fr_' + run.step + '_d')}{/if}
			</p>
		</div>
		<button class="btn sm" type="button" onclick={onhide}>{t('fr_hide')}</button>
	</div>
	{#if pollError}<NotReady error={pollError} {onretry} />{/if}
	{#if start}
		<div class="go">
			<a class="btn pri" href="/import-review">{t('h1_go_upload')}</a>
			<a class="btn" href="/biomarkers?add=1">{t('h1_go_manual')}</a>
			<a class="btn" href="/inbox">{t('h1_go_inbox')}</a>
			<a class="btn" href="/genome">{t('h1_go_genome')}</a>
			{#if canManage}<a class="btn" href="/family">{t('h1_go_family')}</a>{/if}
		</div>
	{:else if run.step === 'processing'}
		<div class="go"><a class="btn pri" href={importHref}>{t('fr_processing_go')}</a></div>
	{:else if run.step === 'held' || run.step === 'partial'}
		<div class="go"><a class="btn pri" href="/import-review">{t('fr_held_go')}</a></div>
	{:else if run.step === 'failed'}
		<div class="go"><a class="btn pri" href={importHref}>{t('fr_failed_go')}</a></div>
	{:else if run.step === 'stored'}
		<div class="go"><a class="btn pri" href="/documents">{t('i2_docs_link')}</a></div>
	{:else if run.step === 'done' && run.source}
		{@const src = run.source}
		<div class="go"><button class="btn pri" type="button" onclick={() => onsource(src)}>{t('fr_done_go')}</button></div>
	{/if}
</section>

<style>
	.start {
		margin-bottom: 12px;
		padding: 16px 18px;
		border-color: rgba(60, 186, 221, 0.45);
	}
	.hd {
		display: flex;
		align-items: flex-start;
		justify-content: space-between;
		gap: 12px;
	}
	.hd .btn {
		flex: none;
	}
	.start h2 {
		margin: 0;
		font-size: 15px;
		font-weight: 620;
	}
	.start p {
		margin: 4px 0 12px;
		font-size: 12.5px;
	}
	.go {
		display: flex;
		flex-wrap: wrap;
		gap: 8px;
	}
</style>

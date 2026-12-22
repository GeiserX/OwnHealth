<script lang="ts">
	// #452: what a status assumed about the person, next to that status (logic/assumptions.ts).
	// The full form is a sentence and a link; the compact form, for table and card rows, is a short badge
	// that links to the same place and carries the sentence as its title.
	import { t } from '#lib/i18n/index.svelte';
	import { ASSUMPTION_FIX, assumed } from '#lib/logic/assumptions';

	let { list, compact = false }: { list: readonly unknown[] | null | undefined; compact?: boolean } = $props();
	const items = $derived(assumed(list));
</script>

{#each items as a (a)}
	{#if compact}
		<a class="assumed-b" href={ASSUMPTION_FIX[a]} title="{t('as_' + a)} {t('as_' + a + '_fix')}">{t('as_' + a + '_b')}</a>
	{:else}
		<div class="assumed" role="note">{t('as_' + a)} <a href={ASSUMPTION_FIX[a]}>{t('as_' + a + '_fix')}</a></div>
	{/if}
{/each}

<style>
	.assumed {
		font-size: 12px;
		color: var(--watch);
		margin: 2px 0 6px;
	}
	.assumed-b {
		display: inline-block;
		font-size: 10px;
		padding: 0 5px;
		border-radius: 4px;
		color: var(--watch);
		border: 1px dashed var(--watch);
		margin-left: 5px;
		vertical-align: 1px;
		white-space: nowrap;
		text-decoration: none;
	}
</style>

<script lang="ts">
	// What one connection has read: the account, a catch-up, the period known to be read and the earlier
	// data, each on its own line, for every account behind it (logic/connection_recovery.ts).
	import { tf } from '#lib/components/pages1/util.svelte';
	import { i18n, t } from '#lib/i18n/index.svelte';
	import { intlLocale } from '#lib/i18n/langs';
	import { recoveryLines, type Recovery } from '#lib/logic/connection_recovery';

	let { recovery, vendorName }: { recovery: Recovery; vendorName: (provider: string) => string } = $props();
	const moment = $derived(new Intl.DateTimeFormat(intlLocale(i18n.lang), { dateStyle: 'medium', timeStyle: 'short' }));
	const at = (iso: string) => moment.format(new Date(iso));
</script>

<section class="rec" aria-label={t('con_rec_title')}>
	<div class="dim title">{t('con_rec_title')}</div>
	{#each recovery.feeds as f (f.provider)}
		{#if f.provider}<b class="vendor">{vendorName(f.provider)}</b>{/if}
		<dl>
			{#each recoveryLines(f, recovery.running, at) as line (line.label)}
				<dt>{t(line.label)}</dt>
				<dd data-line={line.label}>{tf(line.text, line.vars)}</dd>
			{/each}
		</dl>
	{:else}
		<div class="dim">{t('con_rec_none')}</div>
	{/each}
</section>

<style>
	.rec {
		display: flex;
		flex-direction: column;
		gap: 4px;
		font-size: 12px;
	}
	.title {
		font-size: 11.5px;
	}
	.vendor {
		font-weight: 560;
	}
	dl {
		display: grid;
		grid-template-columns: fit-content(48%) minmax(0, 1fr);
		gap: 2px 12px;
		margin: 0;
	}
	dt {
		color: var(--dim);
		overflow-wrap: anywhere;
	}
	dd {
		margin: 0;
		min-width: 0;
		overflow-wrap: anywhere;
	}
</style>

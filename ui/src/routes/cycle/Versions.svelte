<script lang="ts">
	import { entryVersions, periodVersions, type CycleEntry, type CyclePeriod } from '#lib/api/cycle';
	import { errText, Loader } from '#lib/components/pages1/util.svelte';
	import { i18n, t } from '#lib/i18n/index.svelte';
	import { intlLocale } from '#lib/i18n/langs';

	let { profile, id, kind, describe }: {
		profile: string;
		id: string;
		kind: 'entry' | 'period';
		describe: (row: CycleEntry | CyclePeriod) => string;
	} = $props();

	const rows = new Loader<(CycleEntry | CyclePeriod)[]>();
	let open = $state(false);

	function toggle(event: Event & { currentTarget: HTMLDetailsElement }) {
		open = event.currentTarget.open;
		if (open && !rows.data && !rows.loading) {
			void rows.run(async () => (kind === 'entry' ? await entryVersions(profile, id) : await periodVersions(profile, id)).versions, id);
		}
	}
</script>

<details ontoggle={toggle}>
	<summary>{t('cp_version_history')}</summary>
	{#if rows.error}
		<div class="p2err" role="alert">{errText(rows.error)}</div>
	{:else if rows.loading && !rows.data}
		<div class="dim" role="status">{t('loading')}</div>
	{:else if rows.data}
		<ol>
			{#each rows.data as row (row.id)}
				<li>
					<span class="chip">{t('cy_v_' + row.lifecycle)}</span>
					{describe(row)}
					{#if row.lifecycle !== 'current' && row.status_reason && row.status_reason !== 'corrected'}
						<div class="dim">{t('me_reason')}: {row.status_reason}</div>
					{/if}
					<div class="dim">{new Date(row.recorded_at).toLocaleString(intlLocale(i18n.lang))}</div>
				</li>
			{/each}
		</ol>
	{/if}
</details>

<style>
	summary {
		cursor: pointer;
		color: var(--muted);
		font-size: 12px;
	}
	ol {
		margin: 6px 0;
		padding-left: 18px;
		font-size: 12px;
		display: grid;
		gap: 6px;
	}
</style>

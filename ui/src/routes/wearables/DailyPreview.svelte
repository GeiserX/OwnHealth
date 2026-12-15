<script lang="ts">
	import type { DailyPreview } from '#lib/api/derivedWearables';
	import { tf } from '#lib/components/pages1/util.svelte';
	import { fmtNum, i18n, t } from '#lib/i18n/index.svelte';
	import { intlLocale } from '#lib/i18n/langs';

	let { preview }: { preview: DailyPreview } = $props();
	const pageSize = 30;
	let page = $state(0);
	const offset = $derived(page * pageSize);
	const end = $derived(Math.min(offset + pageSize, preview.days.length));
	$effect(() => { if (preview.days.length) page = 0; });
	const time = (iso: string) =>
		new Intl.DateTimeFormat(intlLocale(i18n.lang), {
			timeZone: preview.method.timezone, dateStyle: 'short', timeStyle: 'short'
		}).format(new Date(iso));
</script>

<div class="daily-preview">
	<p>{tf('wd_preview_count', { n: preview.days.length, missing: preview.missing })}</p>
	<p>{t('wd_imported_source')} · {preview.source}</p>
	<p>{t('wd_method')} · {preview.method.method_key} ({preview.method.method_version})</p>
	{#if !preview.method.config_digest}<p>{t('wd_reported')}</p>{/if}
	<p>{t('wd_' + preview.method.boundary)} · {preview.method.timezone}</p>
	{#if preview.sensitive}<p>{t('wd_sensitive')}</p>{/if}
	<p class="dim">{t('wd_columns')} · {preview.columns.join(', ')}</p>
	{#if preview.days.length > pageSize}
		<div class="row-pages">
			<p role="status">{tf('wd_preview_range', { first: offset + 1, last: end, n: preview.days.length })}</p>
			<button class="btn sm" type="button" disabled={page === 0} onclick={() => page--}>{t('wd_prev_rows')}</button>
			<button class="btn sm" type="button" disabled={end === preview.days.length} onclick={() => page++}>{t('wd_next_rows')}</button>
		</div>
	{/if}
	<div class="tscroll">
		<table class="t">
			<caption class="dim">{t('wd_preview')}</caption>
			<thead>
				<tr>
					<th scope="col">{t('wd_csv_row')}</th><th scope="col">{t('wd_day_label')}</th>
					<th scope="col">{t('wd_metric')}</th><th scope="col">{t('wd_statistic')}</th>
					<th scope="col">{t('wd_value')}</th><th scope="col">{t('wd_period')}</th>
				</tr>
			</thead>
			<tbody>
				{#each preview.days.slice(offset, end) as r (r.row)}
					<tr>
						<td>{r.row}</td><td>{r.date}</td><td>{t('wd_' + r.metric)}</td>
						<td>{t('wd_' + r.statistic)}</td>
						<td>{r.value == null ? t('wd_missing') : fmtNum(r.value, 2)} · {r.unit}</td>
						<td>{time(r.starts_at)} → {time(r.ends_at)}</td>
					</tr>
				{/each}
			</tbody>
		</table>
	</div>
</div>

<style>
	.daily-preview { overflow-wrap: anywhere; }
	.row-pages { display: flex; align-items: center; flex-wrap: wrap; gap: 6px 8px; }
	td { white-space: nowrap; }
	caption { text-align: left; }
</style>

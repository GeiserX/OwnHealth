<script lang="ts">
	import {
		compareDaily, importDaily, listDailySeries, previewDaily, SAMPLE_CSV,
		type Comparison, type DailyPreview as Preview, type DailySeries
	} from '#lib/api/derivedWearables';
	import type { WearablesSummary } from '#lib/api/types';
	import { ApiError } from '#lib/api/core';
	import { Loader, tf } from '#lib/components/pages1/util.svelte';
	import TrendChart from '#lib/components/TrendChart.svelte';
	import { axisTicks } from '#lib/logic/axis';
	import { fmtNum, i18n, t } from '#lib/i18n/index.svelte';
	import { intlLocale } from '#lib/i18n/langs';
	import DailyPreview from './DailyPreview.svelte';

	let { slug, canImport, devices }: { slug: string; canImport: boolean; devices: WearablesSummary['devices'] } = $props();

	const catalog = new Loader<DailySeries[]>();
	const comparison = new Loader<Comparison>();
	let ready = $state<{ filename: string; csv: string; preview: Preview } | null>(null);
	let busy = $state(false);
	let result = $state('');
	let fileInput: HTMLInputElement | undefined = $state();
	let selected = $state('');
	let keyIndex = $state(0);
	let device = $state<number | null>(null);
	let deviceMetric = $state('');
	let from = $state('');
	let to = $state('');

	const series = $derived(catalog.data?.find((s) => s.id === selected));
	const key = $derived(series?.series[keyIndex]);
	const deviceChoice = $derived(devices.find((d) => d.source_id === device));
	const deviceName = (d: WearablesSummary['devices'][number]) => d.device ?? (t('fu_k_' + d.provider) === 'fu_k_' + d.provider ? d.provider : t('fu_k_' + d.provider));
	const DAY = 86_400_000;
	const dateTicks = $derived(new Intl.DateTimeFormat(intlLocale(i18n.lang), { timeZone: 'UTC' }));
	const chart = $derived.by(() => {
		if (!comparison.data || !from || !to) return null;
		const start = Date.parse(from);
		const count = (Date.parse(to) - start) / DAY + 1;
		if (!Number.isInteger(count) || count < 1 || count > 366) return null;
		const dates = Array.from({ length: count }, (_, index) => new Date(start + index * DAY).toISOString().slice(0, 10));
		const values = (points: { date: string; value: number | null }[]) => {
			const byDate = new Map(points.map((pt) => [pt.date, pt.value]));
			return dates.map((d) => byDate.get(d) ?? null);
		};
		const imported = values(comparison.data.items);
		const native = values(comparison.data.device);
		const nums = [...imported, ...native].filter((v): v is number => v != null);
		if (!nums.length) return null;
		const ticks = axisTicks(nums);
		const format = new Intl.DateTimeFormat(intlLocale(i18n.lang), { month: 'short', day: 'numeric', timeZone: 'UTC' });
		const labels = [...new Set([0, Math.floor((count - 1) / 2), count - 1])].map((i) => [i, format.format(new Date(dates[i]))] as [number, string]);
		return { ...ticks, labels, imported, native, dates };
	});

	$effect(() => { void catalog.run(() => listDailySeries(slug), slug); });
	$effect(() => {
		if (!series || !key || !from || !to) return;
		void comparison.run(
			() => compareDaily(slug, series.id, { metric: key.metric, statistic: key.statistic, from, to, device, device_metric: deviceMetric || undefined }),
			[slug, series.id, key.metric, key.statistic, from, to, device, deviceMetric].join(':')
		);
	});

	function setDates(item: DailySeries | undefined, index: number) {
		const range = item?.series[index];
		if (!range) return;
		deviceMetric = '';
		const limit = Date.parse(range.last_day) - 89 * DAY;
		from = new Date(Math.max(Date.parse(range.first_day), limit)).toISOString().slice(0, 10);
		to = range.last_day;
	}

	async function readFile(file: File | undefined) {
		ready = null;
		result = '';
		if (!file) return;
		busy = true;
		try {
			if (file.size > 1024 * 1024) {
				result = t('wd_file_limit');
				return;
			}
			const csv = new TextDecoder('utf-8', { fatal: true, ignoreBOM: true }).decode(await file.arrayBuffer());
			const preview = await previewDaily(slug, file.name, csv);
			ready = { filename: file.name, csv, preview };
		} catch (error) {
			const line = error instanceof ApiError && error.code === 'daily_csv' ? error.message.match(/^CSV line (\d+),/)?.[1] : undefined;
			result = line ? tf('wd_invalid_row', { n: line }) : t('wd_preview_error');
		} finally {
			busy = false;
		}
	}

	async function save() {
		if (!ready) return;
		busy = true;
		result = '';
		try {
			const { filename, csv, preview } = ready;
			const saved = await importDaily(slug, filename, csv, preview.checksum);
			ready = null;
			if (fileInput) fileInput.value = '';
			await catalog.run(() => listDailySeries(slug), slug);
			selected = saved.id;
			keyIndex = 0;
			setDates(catalog.data?.find((s) => s.id === selected), 0);
			result = t('wd_saved');
		} catch (error) {
			result = t(error instanceof ApiError && error.code === 'conflict' ? 'wd_conflict' : 'wd_save_error');
		} finally {
			busy = false;
		}
	}
</script>

<section class="card daily" aria-labelledby="daily-wearables-heading">
	<h2 id="daily-wearables-heading">{t('wd_title')}</h2>
	{#if canImport}
		<details>
			<summary>{t('wd_import')}</summary>
			<p>{t('wd_file_help')}</p>
			<a download="daily-wearables-example.csv" href={'data:text/csv;charset=utf-8,' + encodeURIComponent(SAMPLE_CSV)}>{t('wd_template')}</a>
			<label class="file">{t('wd_file')} <input type="file" accept=".csv,text/csv" bind:this={fileInput} disabled={busy} onchange={(e) => void readFile(e.currentTarget.files?.[0])} /></label>
			{#if busy}<p role="status">{t('loading')}</p>{/if}
			{#if result}<p role="status">{result}</p>{/if}
			{#if ready}
				<DailyPreview preview={ready.preview} />
				<button class="btn pri" disabled={busy} onclick={save}>{t('wd_save')}</button>
			{/if}
		</details>
	{/if}

	{#if catalog.loading}
		<p role="status">{t('loading')}</p>
	{:else if catalog.error}
		<p role="status">{t('wd_load_error')}</p>
		<button class="btn sm" onclick={() => catalog.run(() => listDailySeries(slug), slug)}>{t('retry')}</button>
	{:else if !catalog.data?.length}
		<p>{t('wd_empty')}</p>
	{:else}
		<div class="choices">
			<label>{t('wd_imported_source')}
				<select value={selected} onchange={(event) => {
					selected = event.currentTarget.value;
					keyIndex = 0;
					setDates(catalog.data?.find((item) => item.id === selected), 0);
				}}>
					<option value="">{t('wd_choose')}</option>
					{#each catalog.data as item (item.id)}
						<option value={item.id}>{item.source} · {item.method_key} ({item.method_version})</option>
					{/each}
				</select>
			</label>
			{#if series && key}
				<label>{t('wd_statistic')}
					<select value={keyIndex} onchange={(event) => {
						keyIndex = event.currentTarget.selectedIndex;
						setDates(series, keyIndex);
					}}>
						{#each series.series as entry, index (entry.metric + entry.statistic)}
							<option value={index}>{t('wd_' + entry.metric)} · {t('wd_' + entry.statistic)}</option>
						{/each}
					</select>
				</label>
				<label>{t('wd_device')}
					<select bind:value={device}>
						<option value={null}>{t('wd_no_device')}</option>
						{#each devices as d (d.source_id)}
							<option value={d.source_id}>{deviceName(d)}{d.device_id ? ` · ${d.device_id}` : ''}</option>
						{/each}
					</select>
				</label>
				{#if deviceChoice && key.metric.startsWith('hrv_')}
					<label>{t('wd_device_measurement')}
						<select bind:value={deviceMetric}>
							<option value="">{t('wd_' + key.metric)}</option>
							<option value={key.metric === 'hrv_rmssd' ? 'hrv_sdnn' : 'hrv_rmssd'}>{t(key.metric === 'hrv_rmssd' ? 'wd_hrv_sdnn' : 'wd_hrv_rmssd')}</option>
						</select>
					</label>
				{/if}
				<label>{t('wd_from')} <input type="date" bind:value={from} /></label>
				<label>{t('wd_to')} <input type="date" bind:value={to} /></label>
			{/if}
		</div>
	{/if}

	{#if series && key}
		<p>{t('wd_' + series.boundary)} · {series.timezone} · {key.unit} · <a href={'/api/documents/' + series.document_id + '/file'}>{t('wd_original')}</a></p>
		{#if !series.config_digest}<p class="dim">{t('wd_reported')}</p>{/if}
		{#if key.metric.startsWith('hrv_')}<p class="dim">{t('wd_hrv')}</p>{/if}
		{#if comparison.loading}
			<p role="status">{t('loading')}</p>
		{:else if comparison.error}
			<p role="status">{t('wd_window_error')}</p>
		{:else if chart}
			<p><span class="imported">{series.source}</span>{#if deviceChoice} · <span class="device">{deviceName(deviceChoice)} · {t('wd_' + (deviceMetric || key.metric))} ({t('wd_utc')})</span>{/if}</p>
			<TrendChart series={[
				{ vals: chart.imported, color: '#8fb4f6', dots: true },
				{ vals: chart.native, color: '#3fb68b', dots: true, dash: true }
			]} yMin={chart.lo} yMax={chart.hi} ticks={chart.ticks} xlabels={chart.labels}
			label={t('wd_title') + ' · ' + t('wd_' + key.metric)} fmt={fmtNum} />
			<p>{tf('wd_import_gaps', { n: chart.imported.filter((v) => v == null).length })}{#if deviceChoice}
				· {tf('wd_device_gaps', { n: chart.native.filter((v) => v == null).length })}
			{/if}</p>
			<details>
				<summary>{t('wd_values')}</summary>
				<div class="tscroll">
					<table class="t">
						<thead><tr><th scope="col">{t('wd_day_label')}</th><th scope="col">{series.source}</th>{#if deviceChoice}<th scope="col">{deviceName(deviceChoice)}</th>{/if}</tr></thead>
						<tbody>
							{#each chart.dates as date, index (date)}
								<tr>
									<th scope="row">{dateTicks.format(new Date(date))}</th>
									<td>{chart.imported[index] == null ? t('wd_missing') : fmtNum(chart.imported[index] ?? 0, 2)}</td>
									{#if deviceChoice}<td>{chart.native[index] == null ? t('wd_missing') : fmtNum(chart.native[index] ?? 0, 2)}</td>{/if}
								</tr>
							{/each}
						</tbody>
					</table>
				</div>
			</details>
		{:else}
			<p>{t('wd_no_values')}</p>
		{/if}
	{/if}
</section>

<style>
	.daily { margin: 12px 0; min-width: 0; overflow-wrap: anywhere; }
	h2 { margin: 0 0 8px; font-size: 16px; }
	details { margin: 8px 0; }
	summary { cursor: pointer; }
	.choices { display: flex; flex-wrap: wrap; gap: 8px 12px; padding: 8px 0; }
	label { display: grid; gap: 4px; max-width: 100%; }
	.file { margin: 8px 0; }
	select, input { max-width: 100%; }
	.imported { color: #8fb4f6; }
	.device { color: #3fb68b; }
</style>

<script lang="ts">
	// Wearables (mockup screen #wearables): daily rollups from GET /profiles/{p}/wearables/summary (lane C),
	// one chart per metric with its average, its coverage and the days it is missing.
	import { getWearables } from '#lib/api';
	import { getCgmSummary, type CgmSummary } from '#lib/api/inbox';
	import type { WearableMetric, WearablesSummary } from '#lib/api/types';
	import { C } from '#lib/components/colors';
	import NotReady from '#lib/components/pages1/NotReady.svelte';
	import { errCode, Loader, tf, tp } from '#lib/components/pages1/util.svelte';
	import TrendChart from '#lib/components/TrendChart.svelte';
	import { axisTicks } from '#lib/logic/axis';
	import { cgmBands } from '#lib/logic/inbox';
	import { cgmCounted, cgmOlderEnd, cgmSays, tileIds, wearShown } from '#lib/logic/cgm_import';
	import { fmtNum, i18n, t } from '#lib/i18n/index.svelte';
	import { intlLocale } from '#lib/i18n/langs';
	import { hoursMinutes } from '#lib/logic/duration';
	import { gapText, partialDays, sliceSources, sliceStats } from '#lib/logic/health';
	import { todayIso } from '#lib/logic/people';
	import { canImport } from '#lib/logic/grants';
	import { ago } from '#lib/components/pages2/fmt';
	import { currentProfile } from '#lib/state/app.svelte';
	import VendorScores from './VendorScores.svelte';
	import DailyWearables from './DailyWearables.svelte';
	import { cgmCardState, chartDays, staleLatest, DEFAULT_DAYS, historyEntry, keepWindow, localDayEnd, measurementDays, needsWindowRead, shownDayBeforeWindow, windowChoices, windowEntry, windowWordKey } from './scores';

	// How each known metric draws, as in the mockup. Unknown metrics get a plain line.
	// `max` and `minSpan` keep an axis honest: SpO2 never passes 100 %, and a 1 bpm change is not a cliff.
	type Look = { bars?: boolean; color: string; scale?: number; unit?: string; sw?: number; max?: number; minSpan?: number };
	const LOOK: Record<string, Look> = {
		sleep_asleep: { bars: true, color: '#5b84c9', scale: 1 / 60, unit: 'h' },
		sleep_in_bed: { bars: true, color: '#3f5f99', scale: 1 / 60, unit: 'h' },
		hrv_rmssd: { color: '#8fb4f6' },
		hr_resting: { color: '#e58f96', minSpan: 10 },
		hr: { color: C.accent, minSpan: 10 },
		steps: { bars: true, color: '#3fb68b' },
		vo2max: { color: '#3fb68b', sw: 2 },
		spo2: { color: C.accent, max: 100, minSpan: 10 },
		respiratory_rate: { color: C.accent, minSpan: 6 },
		weight: { color: C.accent, minSpan: 4 },
		glucose: { color: C.accent, minSpan: 40 }
	};
	const ORDER = ['sleep_asleep', 'sleep_in_bed', 'hrv_rmssd', 'hr_resting', 'steps', 'vo2max'];
	// CGM glucose has its own card below; a second line chart of it would repeat it. Its figures merge the
	// readings of every sensor, so no day there comes from one device that another one exceeds.
	const OWN_CARD = new Set(['glucose_cgm']);

	const profile = $derived(currentProfile());
	const w = new Loader<WearablesSummary>();
	const cgm = new Loader<CgmSummary>();
	let days = $state(DEFAULT_DAYS);
	// the metrics whose chart shows the days up to their latest value, because the window has none
	let upTo = $state<Record<string, boolean>>({});

	function load() {
		const slug = profile?.slug;
		const lang = i18n.lang;
		upTo = {};
		// the reader's own calendar day ends the window, not the server's UTC date
		if (slug) w.run(() => getWearables(slug, lang, undefined, todayIso()), slug);
		if (slug) cgm.run(() => getCgmSummary(slug), slug);
	}
	// No glucose and no known mark in the last 14 days but an older CGM report: the card shows the 14 days to its newest
	// reading, and says which days, so an imported old report is never "no readings yet".
	const cgmLast = $derived(w.data?.metrics.find((m) => m.metric === 'glucose_cgm')?.latest_date ?? null);
	const cgmOld = new Loader<CgmSummary>();
	const cgmOldEnd = $derived(cgmOlderEnd(cgm.data, cgmLast));
	// the newest day is the device's local day: the read ends where that day ends, not at midnight UTC
	function loadCgmOld() {
		const slug = profile?.slug;
		const end = cgmOldEnd;
		if (slug && end) cgmOld.run(() => getCgmSummary(slug, 14, localDayEnd(end)), `${slug}:${end}`);
	}
	$effect(loadCgmOld);
	// the older read's own loading and failure show too, so a failed read is never "no readings"
	const cgmCard = $derived(cgmCardState(cgm, cgmOld, cgmOldEnd));
	const cgmShown = $derived(cgmCard.data);
	// The five consensus ranges, very low to very high, as one stacked bar.
	type Band = 'very_low_pct' | 'low_pct' | 'in_range_pct' | 'high_pct' | 'very_high_pct';
	const CGM_BANDS: [Band, string, string][] = [
		['very_low_pct', 'h1_cgm_vlow', '#c0392b'],
		['low_pct', 'h1_cgm_low', '#e58f96'],
		['in_range_pct', 'h1_cgm_in', '#3fb68b'],
		['high_pct', 'h1_cgm_high', '#e0b252'],
		['very_high_pct', 'h1_cgm_vhigh', '#d9822b']
	];
	// The consensus thresholds of each band, in mg/dL.
	const CGM_MGDL: Record<Band, string> = { very_low_pct: '<54', low_pct: '54–69', in_range_pct: '70–180', high_pct: '181–250', very_high_pct: '>250' };
	$effect(load);

	const rank = (m: WearableMetric) => (ORDER.includes(m.metric) ? ORDER.indexOf(m.metric) : ORDER.length);
	const metrics = $derived([...(w.data?.metrics ?? [])].filter((m) => !OWN_CARD.has(m.metric)).sort((a, b) => rank(a) - rank(b)));
	// A device whose samples were all retracted feeds nothing: it is not listed.
	const devices = $derived((w.data?.devices ?? []).filter((d) => d.last_sample != null));
	// two tiles of one name and vendor (two sensors, one export each) show the end of their serial
	const ids = $derived(tileIds(devices));
	const providerName = (p: string) => (t('fu_k_' + p) === 'fu_k_' + p ? p : t('fu_k_' + p));
	const localTime = (iso: string) => new Intl.DateTimeFormat(intlLocale(i18n.lang), { dateStyle: 'medium', timeStyle: 'short' }).format(new Date(iso));
	const windowWord = (d: number) => {
		const [key, n] = windowWordKey(d);
		return tf(key, { n });
	};
	// The longest series, or the vendor scores' own span, decides which windows make sense; never offer a
	// window the data cannot fill. The card gives no span (null) while it reads.
	const span = $derived(Math.max(0, ...metrics.map((m) => m.series.length)));
	// The days the summary read, CGM glucose included: device coverage counts over them, so a profile
	// whose only metric is CGM glucose still names its window.
	const readSpan = $derived(Math.max(0, ...(w.data?.metrics ?? []).map((m) => m.series.length)));
	let scoreSpan = $state<number | null>(null);
	const windows = $derived(windowChoices(Math.max(span, scoreSpan ?? 0), scoreSpan ?? 0));
	// After a profile switch the chosen window may be one the new profile cannot fill: once both reads are
	// in, the page falls back to the longest window it offers. Never while one runs, when the list is short.
	$effect(() => {
		days = keepWindow(days, windows, !w.loading && scoreSpan != null);
	});
	// The days the measurement charts really show: a year opened by the scores is cut to the longest series.
	const mDays = $derived(measurementDays(days, span));
	const dayText = (day: string) => new Intl.DateTimeFormat(intlLocale(i18n.lang), { dateStyle: 'medium', timeZone: 'UTC' }).format(new Date(day));
	// An HRV chart of fewer days than the summary read may have another best source (scores.ts
	// needsWindowRead): one more summary read of those days, keyed so an older answer is never drawn.
	const wv = new Loader<WearableMetric[]>();
	let requestedWinKey = $state<string | null>(null);
	// Each summary answer is a new object, so this number moves when the summary refreshes (a retry after
	// a connector import) and the window read follows it, even when profile, days and language stay.
	const summaryGen = new WeakMap<object, number>();
	let lastGen = 0;
	const baseGen = $derived.by(() => {
		const d = w.data;
		if (!d) return 0;
		let g = summaryGen.get(d);
		if (g == null) summaryGen.set(d, (g = ++lastGen));
		return g;
	});
	const winKey = $derived.by(() => {
		const n = mDays;
		const needed = (w.data?.metrics ?? []).some((m) => needsWindowRead(m, n));
		return needed && profile?.slug ? `${profile.slug}:${n}:${i18n.lang}:${baseGen}` : null;
	});
	function loadWindow() {
		const key = winKey;
		const slug = profile?.slug;
		const lang = i18n.lang;
		const n = mDays;
		requestedWinKey = key;
		if (key && slug) wv.run(async () => (await getWearables(slug, lang, n, todayIso())).metrics, key);
	}
	$effect(loadWindow);
	const win = $derived(winKey != null && requestedWinKey === winKey ? wv : null);
	// The charts' newest measurement day when it is before the window on screen: then every chart is
	// empty although the devices have data, and the page says where the data is. Read from the entries
	// the charts draw (an HRV card may take another source from its window read), never while that read
	// runs or failed. A day is a calendar date (YYYY-MM-DD), so it is formatted in UTC.
	const oldDay = $derived(shownDayBeforeWindow(metrics, mDays, win));
	const fmtDay = (d: string) => new Intl.DateTimeFormat(intlLocale(i18n.lang), { day: 'numeric', month: 'short', timeZone: 'UTC' }).format(new Date(d));

	function chart(m: WearableMetric) {
		const look = LOOK[m.metric] ?? { color: C.accent };
		const k = look.scale ?? 1;
		const older = !!upTo[m.metric];
		const ser = chartDays(m.series, mDays, older);
		const vals = ser.map((p) => (p.value == null ? null : +(p.value * k).toFixed(2)));
		const nums = vals.filter((v): v is number => v != null);
		if (!nums.length) return null;
		// Bars start at 0 (sleep a little below its shortest night); the step comes from that span.
		const floor = !look.bars ? undefined : m.metric === 'sleep_asleep' ? Math.max(0, Math.floor(Math.min(...nums)) - 2) : 0;
		const { lo, hi, ticks } = axisTicks(nums, floor, { max: look.max, minSpan: look.minSpan });
		const n = ser.length;
		const idx = [...new Set([0, Math.round((n - 1) / 3), Math.round((2 * (n - 1)) / 3), n - 1])];
		const fmt = (v: number) => (m.metric === 'steps' ? `${fmtNum(v / 1000)}k` : look.unit ? `${fmtNum(v)}${look.unit}` : fmtNum(v));
		// The average and the coverage of the days on screen; the server's 30-day average only for 30 days.
		const st = sliceStats(ser.map((p) => p.value));
		return {
			sources: sliceSources(ser).map(providerName),
			rows: ser.map((p) => ({ date: p.date, value: p.value, device: p.device ? providerName(p.device) : null, partial: p.partial_day })),
			partial: partialDays(ser),
			avg: mDays === 30 && m.avg_30d != null && !older ? m.avg_30d : st.avg,
			older,
			last: ser.length ? ser[ser.length - 1].date : '',
			coverage: st.coverage,
			series: [{ vals, color: look.color, dots: !look.bars, sw: look.sw }],
			yMin: lo,
			yMax: hi,
			ticks,
			xlabels: idx.map((i) => [i, fmtDay(ser[i].date)] as [number, string]),
			bars: !!look.bars,
			fmt,
			missing: vals.filter((v) => v == null).length,
			unit: look.unit ?? m.unit,
			k
		};
	}
	const fmtVal = (m: WearableMetric, v: number | null, k: number, unit: string) => {
		if (v == null) return '—';
		const x = v * k;
		if (unit === 'h') return hoursMinutes(x);
		const whole = m.metric === 'steps' || unit === 'count' || unit === 'bpm' || unit === 'ms';
		return `${whole ? fmtNum(Math.round(x), 0) : fmtNum(x, 1)}${unit === 'count' ? '' : ' ' + unit}`;
	};
</script>

<div class="ph">
	<div>
		<h1>{t('title_wear')}</h1>
		<div class="sub">{tf('h1_w_sub', { name: profile?.display_name ?? '', d: mDays })}</div>
	</div>
	<div class="right">
		{#if windows.length > 1}
			<div class="seg" role="group" aria-label={t('title_wear')}>
				{#each windows as d (d)}
					<button class:on={days === d} aria-pressed={days === d} onclick={() => (days = d)}>{windowWord(d)}</button>
				{/each}
			</div>
		{/if}
	</div>
</div>

{#each w.data?.no_new_readings ?? [] as f, i (i)}
	<div class="banner" role="status">{tf('pf_quiet', { name: f.name, since: localTime(f.since) })}</div>
{/each}
{#if w.loading && !w.data}
	<div class="card"><div class="empty">{t('loading')}</div></div>
{:else if w.error}
	<div class="card"><NotReady error={w.error} onretry={load} /></div>
{:else if w.data && !w.data.metrics.length}
	<div class="card">
		<div class="empty">
			{t('h1_w_none')}
			<!-- Each way in this person can use, by name: uploading goes with the roles that import
			     (canImport, as the server decides it); phone push, Nightscout and connections with can_manage. -->
			{#if profile?.can_manage}
				{t('h1_w_options')}
				<div class="p2row" style="justify-content:center;margin-top:10px">
					<a class="btn sm pri" href="/import-review">{t('h1_w_import')}</a>
					<a class="btn sm" href="/inbox">{t('h1_w_phone')}</a>
					<a class="btn sm" href="/connections/wearables">{t('h1_w_connect')}</a>
				</div>
			{:else if profile && canImport(profile)}
				{t('h1_w_upload')}
				<div class="p2row" style="justify-content:center;margin-top:10px">
					<a class="btn sm pri" href="/import-review">{t('h1_w_import')}</a>
				</div>
				<div class="note" style="margin-top:10px">{tf('h1_w_more', { name: profile.display_name })}</div>
			{:else}
				<div class="note" style="margin-top:10px">{tf('h1_w_read_only', { name: profile?.display_name ?? '' })}</div>
			{/if}
		</div>
	</div>
{:else if w.data}
	{#if oldDay}<div class="banner" role="status">{tf('h1_w_old', { n: mDays, d: dayText(oldDay) })}</div>{/if}
	<div class="devs">
		{#each devices as d (d.source_id)}
			<div class="dev">
				<div style="flex:1;min-width:0">
					<div style="font-weight:600">{d.device ?? providerName(d.provider)}{#if ids[d.source_id]}<span class="dim num" style="font-weight:400;font-size:11px">{' · '}{ids[d.source_id]}</span>{/if}</div>
					<div class="dim" style="font-size:11px" title={d.last_sample ? localTime(d.last_sample) : undefined}>
						{#if d.device}{providerName(d.provider)}{' · '}{/if}<span style="white-space:nowrap">{tf('h1_last_sample', { d: ago(d.last_sample) })}</span>
					</div>
				</div>
				<div style="width:76px;text-align:right">
					<div class="num" style="font-weight:650">{fmtNum(d.coverage_pct, 0)}%</div>
					<div class="bar"><i style="width:{d.coverage_pct}%;background:{d.coverage_pct > 90 ? C.ok : C.watch}"></i></div>
					<div class="dim" style="font-size:10px">{tf('h1_coverage_w', { w: windowWord(readSpan) })}</div>
				</div>
			</div>
		{/each}
	</div>
	<div class="wg">
		{#each metrics as m0 (m0.metric)}
			{@const card = windowEntry(m0, mDays, win)}
			{@const hist = historyEntry(m0, mDays, win)}
			{@const m = card.data ?? (hist && upTo[m0.metric] ? hist : null)}
			{@const c = m && chart(m)}
			<div class="card">
				<h3>
					{m?.label ?? m0.label}
					<span class="r" title={c && m ? tf('h1_latest', { v: fmtVal(m, m.latest, c.k, c.unit) }) : undefined}>{#if c && m}{tf('h1_avg_w', { v: fmtVal(m, c.avg, c.k, c.unit), w: windowWord(mDays) })}{/if}</span>
				</h3>
				{#if card.error}
					<div class="empty" role="status">
						{tf('h1_hrv_window_failed', { code: errCode(card.error) })}<br />
						<button class="btn sm" style="margin-top:8px" onclick={loadWindow}>{t('retry')}</button>
					</div>
				{:else if card.loading}
					<div class="empty">{t('loading')}</div>
				{:else if c && m}
					{#if c.older}
						<div class="note" role="status" style="margin-bottom:6px">
							{tf('h1_w_up_to', { n: mDays, date: c.last })}
							<button class="btn sm" onclick={() => (upTo = { ...upTo, [m0.metric]: false })}>{t('h1_w_back_now')}</button>
						</div>
					{/if}
					<TrendChart
						series={c.series}
						yMin={c.yMin}
						yMax={c.yMax}
						ticks={c.ticks}
						xlabels={c.xlabels}
						bars={c.bars}
						fmt={c.fmt}
						label={tf('h1_chart_w', { label: m.label, avg: fmtVal(m, c.avg, c.k, c.unit), n: mDays })}
					/>
				{:else}
					<!-- an empty window with older values says when the latest one was, and offers those days -->
					{@const shown = m ?? hist}
					{@const stale = shown ? staleLatest(shown.series, mDays) : null}
					<div class="empty" role="status">
						{#if stale}
							{tf('h1_w_stale', { n: mDays, date: stale })}<br />
							<button class="btn sm" style="margin-top:8px" onclick={() => (upTo = { ...upTo, [m0.metric]: true })}>{tf('h1_w_show_last', { n: mDays })}</button>
						{:else if shown?.latest_date}
							{tf('h1_w_stale_old', { n: mDays, date: shown.latest_date })}
						{:else}
							{t('h1_nomark')}
						{/if}
					</div>
				{/if}
				{#if m}
					<div style="display:flex;justify-content:space-between;align-items:flex-start;gap:8px;margin-top:2px">
						<!-- The sources of the days on screen, never of the whole read: a switch of device shows both. -->
						{#if c && c.sources.length === 1}
							<span class="src" style="cursor:default"><svg viewBox="0 0 24 24" aria-hidden="true"><path d="M6 3h8l4 4v14H6z" /><path d="M14 3v4h4" /></svg>{c.sources[0]}</span>
						{:else if c && c.sources.length > 1}
							<span class="dim" style="font-size:11px" title={c.sources.join(' · ')}>{t('h1_several_src')}: {c.sources.join(' · ')}</span>
						{/if}
						<span class="dim" style="font-size:11px;text-align:right">
							{#if m.metric === 'vo2max'}{t('h1_estimate')}{:else if c?.missing}{tp('h1_missing', c.missing)}{:else if c}{tf('h1_cov_pct', { n: fmtNum(c.coverage, 0) })}{/if}
						</span>
					</div>
					<!-- The server's own line, in the page's language: an HRV series shows one vendor and names the rest. -->
					{#each m.limitations ?? [] as l (l)}<div class="note" style="margin-top:6px">{l}</div>{/each}
					{#if c?.partial}<div class="note" style="margin-top:6px">{tf('h1_w_partial', { n: c.partial })}</div>{/if}
					<!-- The chart's own days as text, for a keyboard or a screen reader: date, value, source. -->
					{#if c}
						<details class="days">
							<summary class="dim">{t('h1_w_table')}</summary>
							<table>
								<thead><tr><th scope="col">{t('h1_w_t_day')}</th><th scope="col">{m.label}</th><th scope="col">{t('h1_w_t_src')}</th></tr></thead>
								<tbody>
									{#each c.rows as r (r.date)}
										<tr><th scope="row">{dayText(r.date)}</th><td class="num">{r.value == null ? t('h1_w_t_none') : fmtVal(m, r.value, c.k, c.unit)}</td><td>{r.device ?? ''}{#if r.partial}<div class="dim">{tf('h1_w_t_partial', { h: r.partial.hours_with_data, o: providerName(r.partial.other_device), m: r.partial.other_hours_with_data, g: gapText(r.partial.gaps) })}</div>{/if}</td></tr>
									{/each}
								</tbody>
							</table>
						</details>
					{/if}
				{/if}
			</div>
		{/each}
	</div>
{/if}

{#if profile?.scopes.includes('read:wearables')}
	{#key profile.slug}
		<DailyWearables slug={profile.slug} canImport={profile.role !== 'viewer' && !profile.break_glass} {devices} />
	{/key}
{/if}

<!-- What the figures count and what they leave out: a Low or High mark has no number and is in none of them. -->
{#snippet counted(g: CgmSummary)}
	<div class="dim cgm-n">
		{#each cgmCounted(g) as l (l.key)}<div>{l.n == null ? t(l.key) : tp(l.key, l.n)}</div>{/each}
	</div>
{/snippet}

<!-- Outside the wearables branches: a failed or empty wearables summary never hides the CGM card. -->
<div class="wg" style="margin-top:12px">
	<div class="card cgm-card">
		<h3>{t('h1_cgm')}<span class="r">{cgmCard.old && cgmOldEnd ? tf('h1_cgm_window_to', { d: dayText(cgmOldEnd) }) : t('h1_cgm_window')}</span></h3>
		{#if cgmCard.loading && !cgmCard.data}
			<div class="empty">{t('loading')}</div>
		{:else if cgmCard.error}
			<NotReady error={cgmCard.error} onretry={cgmCard.old ? loadCgmOld : load} />
		{:else if cgmShown && cgmShown.readings > 0}
			{@const g = cgmShown}
			{@const bands = cgmBands(g, CGM_BANDS.map(([k]) => k))}
			{@const wear = wearShown(g)}
			<div class="cgm">
				<div><div class="dim">{t('h1_cgm_tir')}</div><b class="num">{g.in_range_pct == null ? '—' : fmtNum(g.in_range_pct, 1) + ' %'}</b></div>
				<div><div class="dim">{t('h1_cgm_mean')}</div><b class="num" style="white-space:nowrap">{g.mean_mg_dl == null ? '—' : fmtNum(g.mean_mg_dl, 0) + ' mg/dL'}</b></div>
				<div><div class="dim">GMI</div><b class="num">{g.gmi_percent == null ? '—' : fmtNum(g.gmi_percent, 1) + ' %'}</b></div>
				<div><div class="dim">{t('h1_cgm_wear')}</div><b class="num">{wear.below ? '< ' : ''}{fmtNum(wear.pct, 0)} %</b></div>
			</div>
			<!-- Not valid: the server gives no range figures, so no bar and no legend (a missing band is not 0 %). -->
			{#if bands}
				<div class="tir" role="img" aria-label={t('h1_cgm_tir')}>
					{#each CGM_BANDS as [k, label, color] (k)}
						{#if bands[k] > 0}<span style="width:{bands[k]}%;background:{color}" title="{t(label)}: {fmtNum(bands[k], 1)} %"></span>{/if}
					{/each}
				</div>
				<div class="dim" style="font-size:11px;display:flex;flex-wrap:wrap;gap:8px">
					{#each CGM_BANDS as [k, label, color] (k)}<span style="white-space:nowrap"><i style="background:{color}"></i>{t(label)} <span class="num">{CGM_MGDL[k]}</span> · {fmtNum(bands[k], 1)} %</span>{/each}
				</div>
			{/if}
			{#if !g.valid}<div class="note" style="margin-top:6px">{t('h1_cgm_bad_' + (g.invalid_reason ?? 'no_readings'))}</div>{/if}
			{@render counted(g)}
		{:else if cgmShown && cgmSays(cgmShown)}
			<div class="note">{t('h1_cgm_bad_no_readings')}</div>
			{@render counted(cgmShown)}
		{:else}
			<div class="empty">{t('h1_cgm_d')}</div>
		{/if}
	</div>
</div>

<!-- The vendor's own scores, apart from the measurements above (slice 27). -->
<VendorScores slug={profile?.slug} {days} bind:span={scoreSpan} />

<style>
	.cgm {
		display: grid;
		grid-template-columns: repeat(4, 1fr);
		gap: 8px;
		font-size: 12px;
		margin: 6px 0 10px;
	}
	.cgm b {
		font-size: 18px;
	}
	.cgm-n {
		margin-top: 6px;
		font-size: 11px;
	}
	/* The CGM card takes two of the three desktop columns, as in the mockup; one column under 760 px. */
	.cgm-card {
		grid-column: span 2;
	}
	@media (max-width: 760px) {
		.cgm-card {
			grid-column: auto;
		}
		.cgm {
			grid-template-columns: repeat(2, minmax(0, 1fr));
		}
	}
	.tir {
		display: flex;
		height: 12px;
		border-radius: 6px;
		overflow: hidden;
		background: var(--raised);
		margin-bottom: 6px;
	}
	.days {
		margin-top: 6px;
		font-size: 11px;
	}
	.days summary {
		cursor: pointer;
	}
	.days table {
		width: 100%;
		border-collapse: collapse;
		margin-top: 4px;
	}
	.days th,
	.days td {
		text-align: left;
		padding: 2px 4px;
		font-weight: 400;
	}
	.days thead th {
		font-weight: 600;
	}
	.dim i {
		display: inline-block;
		width: 8px;
		height: 8px;
		border-radius: 2px;
		margin-right: 4px;
	}
</style>

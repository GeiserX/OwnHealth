<script lang="ts">
	import '#lib/components/pages2/pages2.css';
	import { cycleHistory, listPeriods, type CycleEntry, type CycleHistory, type CyclePeriod } from '#lib/api/cycle';
	import NotReady from '#lib/components/pages1/NotReady.svelte';
	import { Loader, tf } from '#lib/components/pages1/util.svelte';
	import { i18n, t } from '#lib/i18n/index.svelte';
	import { intlLocale } from '#lib/i18n/langs';
	import { app, currentProfile } from '#lib/state/app.svelte';
	import { bound, closeIfCurrent, dayState, entriesByDay, iso, monthGrid, monthOf, parseIso, periodCycles, stepMonth, ViewGuard } from './cycle';
	import CycleImport from './CycleImport.svelte';
	import EntryForm from './EntryForm.svelte';
	import PeriodForm from './PeriodForm.svelte';
	import Versions from './Versions.svelte';

	const profile = $derived(currentProfile());
	// Cycle records always carry the reproductive label: both scopes, on the person's own grant.
	const readable = $derived(!!profile && profile.scopes.includes('read:records') && profile.scopes.includes('read:sensitive') && !profile.break_glass);
	const canWrite = $derived(readable && profile?.role !== 'viewer' && app.me?.auth.kind !== 'token');
	const locale = $derived(intlLocale(i18n.lang));
	const localToday = () => iso(new Date(Date.now() - new Date().getTimezoneOffset() * 60_000));
	const opened = localToday();
	// The local date moves at midnight and while the tab sleeps: it is read again then (below), so the
	// calendar, the 'log a day' button and the history's as_of follow it.
	let today = $state(opened);

	let month = $state(opened.slice(0, 7));
	let selected = $state(opened);
	// Set when a save found the record changed by someone else: the editor closes and the day reloads.
	let staleNote = $state(false);
	/** The day editor's async results apply only to the view each began on (`ViewGuard`, cycle.ts). */
	const days = new ViewGuard(() => ({ profile: profile?.slug, month, selected }));
	/** Each month load: only the latest, for the profile and month shown, says how the month loaded. */
	const months = new ViewGuard(() => ({ profile: profile?.slug, month }));
	/** Each import: it changes the page only while its profile is the one shown. */
	const imports = new ViewGuard(() => ({ profile: profile?.slug }));
	type DayKey = ReturnType<typeof days.begin>;
	type ImportKey = ReturnType<typeof imports.begin>;
	/** The stale entry whose reload is running: its old version takes no action until the reload is in. */
	let recovering = $state.raw<DayKey | null>(null);
	let entryEditor = $state<{ id: number; key: DayKey; row: CycleEntry | null; retracting?: boolean } | null>(null);
	let periodEditor = $state<{ id: number; row: CyclePeriod | null; retracting?: boolean } | null>(null);
	// Each editor opened gets its own id: a save that finishes closes only the editor it came from.
	let editorsOpened = 0;
	// The day editor takes the view it opened on: its save's outcome is about that profile, month and day.
	const openEntry = (e: { row: CycleEntry | null; retracting?: boolean }) =>
		(entryEditor = { ...e, id: ++editorsOpened, key: days.begin() });
	const openPeriod = (e: { row: CyclePeriod | null; retracting?: boolean }) => (periodEditor = { ...e, id: ++editorsOpened });

	const history = new Loader<CycleHistory>();
	const periods = new Loader<CyclePeriod[]>();
	const range = $derived(monthOf(month + '-01'));
	const byDay = $derived(entriesByDay(history.data?.entries ?? []));
	const monthPeriods = $derived(history.data?.intervals ?? []);
	const weeks = $derived(monthGrid(month));
	const selectedEntry = $derived(byDay.get(selected) ?? null);
	const cycles = $derived(periodCycles(periods.data ?? [], today));
	const catalogue = $derived(history.data?.symptoms_catalog ?? []);

	const monthTitle = $derived(new Intl.DateTimeFormat(locale, { month: 'long', year: 'numeric', timeZone: 'UTC' }).format(parseIso(range.first)));
	const dayLong = $derived(new Intl.DateTimeFormat(locale, { dateStyle: 'full', timeZone: 'UTC' }));
	const weekdays = $derived(
		Array.from({ length: 7 }, (_, i) => new Intl.DateTimeFormat(locale, { weekday: 'short', timeZone: 'UTC' }).format(parseIso(`2024-01-0${i + 1}`)))
	);

	function loadMonth() {
		const slug = profile?.slug;
		if (!slug) return;
		const { first, last } = range;
		return months.run(() => history.run(() => cycleHistory(slug, first, last, today), slug + ':' + month));
	}

	function loadPeriods() {
		const slug = profile?.slug;
		if (!slug) return;
		return periods.run(async () => (await listPeriods(slug)).items, slug);
	}

	// Another profile: no editor opened for the previous one stays open (the import keys itself on
	// the profile below).
	let editorsFor: string | undefined;
	$effect.pre(() => {
		const slug = profile?.slug;
		if (slug !== editorsFor) {
			editorsFor = slug;
			entryEditor = null;
			periodEditor = null;
			staleNote = false;
		}
	});

	$effect(() => {
		void today;
		if (readable) void loadMonth();
	});

	function refreshToday() {
		const now = localToday();
		if (now !== today) today = now;
	}

	$effect(() => {
		let timer: ReturnType<typeof setTimeout>;
		const arm = () => {
			const next = new Date();
			next.setHours(24, 0, 1, 0);
			timer = setTimeout(() => {
				refreshToday();
				arm();
			}, next.getTime() - Date.now());
		};
		arm();
		const visible = () => document.visibilityState === 'visible' && refreshToday();
		document.addEventListener('visibilitychange', visible);
		return () => {
			clearTimeout(timer);
			document.removeEventListener('visibilitychange', visible);
		};
	});
	$effect(() => {
		if (readable) void loadPeriods();
	});

	function go(by: number) {
		({ month, selected } = stepMonth(month, by, today));
		entryEditor = null;
		staleNote = false;
	}

	function pick(day: string) {
		selected = day;
		entryEditor = null;
		staleNote = false;
	}

	function refresh() {
		staleNote = false;
		void loadMonth();
		void loadPeriods();
	}

	/**
	 * An import landed: the stored records changed under any open editor, so both close. An import that
	 * finished after the page moved to another profile changes nothing here.
	 */
	function imported(key: ImportKey) {
		if (!imports.holds(key)) return;
		entryEditor = null;
		periodEditor = null;
		refresh();
	}

	/** A save finished: both lists reload; only the editor it came from closes, if it is still open. */
	function entrySaved(id: number) {
		entryEditor = closeIfCurrent(entryEditor, id);
		refresh();
	}

	function periodSaved(id: number) {
		periodEditor = closeIfCurrent(periodEditor, id);
		refresh();
	}

	/**
	 * A save refused because the entry changed meanwhile: close the editor on the old version and reload.
	 * The note that the list was refreshed shows only on the view the save was made on, and only once
	 * the month load that view shows has succeeded (a newer load of the same month is waited for); a
	 * failed load shows its error. A refusal that arrives after the person moved on only reloads.
	 */
	async function staleEntry(id: number, key: DayKey) {
		entryEditor = closeIfCurrent(entryEditor, id);
		const load = loadMonth();
		if (!days.holds(key)) return void load;
		staleNote = false;
		recovering = key;
		const shown = await months.settled();
		const loaded = !!shown && months.holds(shown) && !history.error;
		if (recovering === key) recovering = null;
		if (days.holds(key)) staleNote = loaded;
	}

	/** Arrow keys move the selection by a day or a week, across months too. */
	function onkey(event: KeyboardEvent) {
		const step = { ArrowLeft: -1, ArrowRight: 1, ArrowUp: -7, ArrowDown: 7 }[event.key];
		if (!step) return;
		event.preventDefault();
		const next = iso(new Date(parseIso(selected).getTime() + step * 86_400_000));
		if (next.slice(0, 7) !== month) month = next.slice(0, 7);
		selected = next;
		entryEditor = null;
		staleNote = false;
		requestAnimationFrame(() => document.getElementById('cy-day-' + next)?.focus());
	}

	function periodText(p: CyclePeriod) {
		const start = bound(p.start_on, p.start_precision, locale);
		return p.end_on && p.end_precision
			? tf('cy_period_range', { start, end: bound(p.end_on, p.end_precision, locale) })
			: tf('cy_period_open', { start });
	}

	function entryText(e: CycleEntry) {
		const parts = [e.flow ? t('cy_flow_' + e.flow) : null, e.pain !== null ? tf('cy_pain_value', { n: e.pain }) : null];
		parts.push(...e.symptoms.map((s) => t('cy_sym_' + s)));
		return parts.filter(Boolean).join(' · ');
	}

	const describe = (row: CycleEntry | CyclePeriod) => ('date' in row ? [entryText(row), row.note].filter(Boolean).join(' · ') : periodText(row));
	const stateLabel = (day: string) => t('cy_state_' + dayState(day, today, byDay, monthPeriods));
</script>

<div class="ph">
	<div>
		<h1>{t('cy_nav')}</h1>
		{#if profile}<div class="sub">{profile.display_name}</div>{/if}
	</div>
</div>

{#if profile}
	{#if !readable}
		<section class="card"><p class="muted">{t('cy_no_access')}</p></section>
	{:else}
		<p class="muted private">{t('cy_private')}</p>
		<div class="cycle">
			<section class="card" aria-labelledby="cy-month">
				<div class="p2row head">
					<button type="button" class="btn sm" onclick={() => go(-1)} aria-label={t('cy_prev_month')}>‹</button>
					<h2 id="cy-month" aria-live="polite">{monthTitle}</h2>
					<button type="button" class="btn sm" onclick={() => go(1)} aria-label={t('cy_next_month')}>›</button>
					<button type="button" class="btn sm" onclick={() => go(0)}>{t('cy_this_month')}</button>
				</div>
				{#if history.error}
					<NotReady error={history.error} onretry={loadMonth} />
				{:else}
					<table class="cal" aria-labelledby="cy-month" aria-busy={history.loading}>
						<thead><tr>{#each weekdays as d, i (i)}<th scope="col">{d}</th>{/each}</tr></thead>
						<tbody>
							{#each weeks as week, w (w)}
								<tr>
									{#each week as day, i (i)}
										<td>
											{#if day}
												{@const state = dayState(day, today, byDay, monthPeriods)}
												<button
													type="button"
													id={'cy-day-' + day}
													class="day {state}"
													class:sel={day === selected}
													class:today={day === today}
													aria-pressed={day === selected}
													aria-label={dayLong.format(parseIso(day)) + ': ' + t('cy_state_' + state)}
													tabindex={day === selected ? 0 : -1}
													onclick={() => pick(day)}
													onkeydown={onkey}
												>
													<span>{Number(day.slice(8))}</span>
													{#if byDay.get(day)?.flow}<i class="flow {byDay.get(day)?.flow}" aria-hidden="true"></i>{/if}
												</button>
											{/if}
										</td>
									{/each}
								</tr>
							{/each}
						</tbody>
					</table>
					<ul class="legend">
						<li><i class="sw logged" aria-hidden="true"></i>{t('cy_state_logged')}</li>
						<li><i class="sw period" aria-hidden="true"></i>{t('cy_state_period')}</li>
						<li><i class="sw unknown" aria-hidden="true"></i>{t('cy_state_unknown')}</li>
					</ul>
					{#if history.data}
						<p class="dim">
							{tf('cy_coverage', {
								logged: history.data.coverage.logged,
								period: history.data.coverage.in_period_only,
								unknown: history.data.coverage.unknown
							})}
						</p>
					{/if}
					<p class="dim">{t('cy_unknown_note')}</p>
				{/if}
			</section>

			<section class="card" aria-labelledby="cy-day">
				<h2 id="cy-day">{dayLong.format(parseIso(selected))}</h2>
				<p class="dim">{stateLabel(selected)}</p>
				{#if staleNote}<div class="p2err" role="status">{t('cp_stale')}</div>{/if}
				{#if entryEditor}
					{#each [entryEditor] as ed (ed.id)}
						<EntryForm
							profile={profile.slug}
							date={selected}
							row={ed.row}
							retracting={ed.retracting ?? false}
							{catalogue}
							onsaved={() => entrySaved(ed.id)}
							onstale={() => staleEntry(ed.id, ed.key)}
							oncancel={() => (entryEditor = closeIfCurrent(entryEditor, ed.id))}
						/>
					{/each}
				{:else if selectedEntry}
					<p>{entryText(selectedEntry) || t('i2_mc_empty')}</p>
					{#if selectedEntry.note}<p class="note">{selectedEntry.note}</p>{/if}
					{#if canWrite}
						<div class="p2row">
							<button type="button" class="btn sm" disabled={recovering !== null && days.holds(recovering)} onclick={() => openEntry({ row: selectedEntry })}>{t('me_correct')}</button>
							<button type="button" class="btn sm no" disabled={recovering !== null && days.holds(recovering)} onclick={() => openEntry({ row: selectedEntry, retracting: true })}>{t('me_retract')}</button>
						</div>
					{/if}
					{#key selectedEntry.id}<Versions profile={profile.slug} id={selectedEntry.id} kind="entry" {describe} />{/key}
				{:else if canWrite && selected <= today && history.data}
					<button type="button" class="btn sm pri" onclick={() => openEntry({ row: null })}>{t('cy_log_day')}</button>
				{/if}
			</section>

			<section class="card" aria-labelledby="cy-periods">
				<div class="p2row head">
					<h2 id="cy-periods">{t('cy_periods')}</h2>
					{#if canWrite && !periodEditor}
						<button type="button" class="btn sm" onclick={() => openPeriod({ row: null })}>{t('cy_new_period')}</button>
					{/if}
				</div>
				<p class="dim">{t('cy_periods_intro')}</p>
				{#if periodEditor}
					{#each [periodEditor] as ed (ed.id)}
						<PeriodForm
							profile={profile.slug}
							row={ed.row}
							retracting={ed.retracting ?? false}
							onsaved={() => periodSaved(ed.id)}
							oncancel={() => (periodEditor = closeIfCurrent(periodEditor, ed.id))}
						/>
					{/each}
				{/if}
				{#if periods.error}
					<NotReady error={periods.error} onretry={loadPeriods} />
				{:else if periods.loading && !periods.data}
					<div class="dim" role="status">{t('loading')}</div>
				{:else if periods.data}
					{#each periods.data as p (p.id)}
						<article class="entry">
							<div class="p2row">
								<strong>{periodText(p)}</strong>
								<span class="chip">{t('cy_basis_' + p.classification)}</span>
							</div>
							{#if canWrite}
								<div class="p2row">
									<button type="button" class="btn sm" onclick={() => openPeriod({ row: p })}>{t('me_correct')}</button>
									<button type="button" class="btn sm no" onclick={() => openPeriod({ row: p, retracting: true })}>{t('me_retract')}</button>
								</div>
							{/if}
							<Versions profile={profile.slug} id={p.id} kind="period" {describe} />
						</article>
					{:else}
						<div class="dim">{t('cy_periods_empty')}</div>
					{/each}
					{#if cycles.length}
						<h3>{t('cy_cycles')}</h3>
						<ul class="cycles">
							{#each cycles as c (c.start_on)}
								<li>
									{bound(c.start_on, c.start_precision ?? 'day', locale)}: {c.gap ? t('cy_cycle_gap') : tf('cy_cycle_days', { n: c.length_days })}
									{#if c.uncertain}<span class="chip">{t('cy_cycle_uncertain')}</span>{/if}
								</li>
							{/each}
						</ul>
					{/if}
				{/if}
			</section>

			<section class="card" aria-labelledby="cy-list">
				<h2 id="cy-list">{t('cy_logged_days')}</h2>
				{#if history.data}
					<ul class="days">
						{#each history.data.entries.filter((e) => e.lifecycle === 'current') as e (e.id)}
							<li><button type="button" class="link" onclick={() => pick(e.date)}>{dayLong.format(parseIso(e.date))}</button> · {entryText(e) || e.note}</li>
						{:else}
							<li class="dim">{t('cy_logged_empty')}</li>
						{/each}
					</ul>
				{/if}
			</section>

			{#key profile.slug}
				<CycleImport profile={profile.slug} {canWrite} begin={() => imports.begin()} onimported={imported} />
			{/key}
		</div>
	{/if}
{/if}

<style>
	.private {
		font-size: 12px;
		margin: 0 0 10px;
	}
	.cycle {
		display: grid;
		grid-template-columns: repeat(2, minmax(0, 1fr));
		gap: 12px;
		align-items: start;
	}
	/* a long preview row must not widen the track past the screen: it scrolls in its own box */
	.cycle > :global(*) {
		min-width: 0;
	}
	@media (max-width: 1100px) {
		.cycle {
			grid-template-columns: minmax(0, 1fr);
		}
	}
	.head {
		justify-content: space-between;
		margin-bottom: 8px;
	}
	h2 {
		font-size: 14px;
		margin: 0;
		flex: 1;
	}
	h3 {
		font-size: 13px;
		margin: 12px 0 4px;
	}
	.cal {
		width: 100%;
		border-collapse: separate;
		border-spacing: 3px;
		table-layout: fixed;
	}
	.cal th {
		font-size: 11px;
		font-weight: 500;
		color: var(--muted);
	}
	.day {
		width: 100%;
		min-height: 40px;
		display: grid;
		place-items: center;
		gap: 2px;
		border: 1px solid var(--line);
		border-radius: 6px;
		background: transparent;
		color: inherit;
		font: inherit;
		font-size: 12px;
		cursor: pointer;
		padding: 2px;
	}
	.day.logged {
		background: color-mix(in srgb, var(--accent, #c2185b) 22%, transparent);
	}
	.day.period {
		background: repeating-linear-gradient(135deg, transparent 0 4px, color-mix(in srgb, var(--accent, #c2185b) 25%, transparent) 4px 6px);
	}
	.day.future {
		opacity: 0.55;
	}
	.day.today {
		font-weight: 700;
	}
	.day.sel {
		outline: 2px solid var(--accent, currentColor);
		outline-offset: 1px;
	}
	.flow {
		width: 6px;
		height: 6px;
		border-radius: 50%;
		background: currentColor;
	}
	.flow.none {
		background: transparent;
		border: 1px solid currentColor;
	}
	.flow.spotting {
		opacity: 0.4;
	}
	.flow.light {
		opacity: 0.6;
	}
	.flow.medium {
		opacity: 0.8;
	}
	.legend {
		display: flex;
		flex-wrap: wrap;
		gap: 4px 14px;
		list-style: none;
		padding: 0;
		margin: 8px 0;
		font-size: 12px;
	}
	.legend li {
		display: flex;
		gap: 6px;
		align-items: center;
	}
	.sw {
		width: 14px;
		height: 14px;
		border-radius: 3px;
		border: 1px solid var(--line);
	}
	.sw.logged {
		background: color-mix(in srgb, var(--accent, #c2185b) 22%, transparent);
	}
	.sw.period {
		background: repeating-linear-gradient(135deg, transparent 0 3px, color-mix(in srgb, var(--accent, #c2185b) 25%, transparent) 3px 5px);
	}
	.entry {
		padding: 8px 0;
		border-top: 1px solid var(--line);
		display: grid;
		gap: 4px;
	}
	.note {
		white-space: pre-wrap;
		overflow-wrap: anywhere;
	}
	.cycles,
	.days {
		list-style: none;
		padding: 0;
		margin: 0;
		display: grid;
		gap: 4px;
		font-size: 12px;
	}
	.link {
		background: none;
		border: 0;
		padding: 0;
		color: var(--accent, inherit);
		text-decoration: underline;
		cursor: pointer;
		font: inherit;
	}
</style>

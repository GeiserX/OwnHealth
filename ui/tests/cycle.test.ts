import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import type { CycleEntry, CyclePeriod, ImportPlan } from '../src/lib/api/cycle.ts';
import {
	addDays,
	bound,
	closeIfCurrent,
	codedText,
	conflictLines,
	dayState,
	entriesByDay,
	entryBody,
	entryIsEmpty,
	monthGrid,
	monthOf,
	painIsValid,
	periodCycles,
	replaceClashes,
	rowValues,
	sameView,
	shiftMonth,
	stepMonth,
	storedBound,
	writes
} from '../src/routes/cycle/cycle.ts';
import * as cycle from '../src/routes/cycle/cycle.ts';
import { LANGS } from '../src/lib/i18n/langs.ts';

const version = { lifecycle: 'current', status_reason: null, supersedes: null, src: 'src_t', recorded_at: '2026-09-01T10:00:00Z' } as const;
const entry = (id: string, date: string, lifecycle: CycleEntry['lifecycle'] = 'current'): CycleEntry => ({
	...version,
	lifecycle,
	id,
	date,
	flow: 'light',
	pain: null,
	symptoms: [],
	note: null
});
const period = (start_on: string, end_on: string | null, start_precision: CyclePeriod['start_precision'] = 'day'): CyclePeriod => ({
	...version,
	id: 'p-' + start_on,
	start_on,
	end_on,
	start_precision,
	end_precision: end_on ? start_precision : null,
	classification: 'reported'
});

test('a month grid starts on Monday and pads both ends', () => {
	const weeks = monthGrid('2026-09');
	assert.equal(weeks[0][0], null); // 1 September 2026 is a Tuesday
	assert.equal(weeks[0][1], '2026-09-01');
	assert.equal(weeks.at(-1)?.filter(Boolean).at(-1), '2026-09-30');
	assert.ok(weeks.every((w) => w.length === 7));
	assert.deepEqual(monthOf('2024-02-10'), { month: '2024-02', first: '2024-02-01', last: '2024-02-29' });
	assert.equal(shiftMonth('2026-01', -1), '2025-12');
	assert.equal(shiftMonth('2026-12', 1), '2027-01');
	assert.equal(addDays('2026-02-28', 1), '2026-03-01');
});

test('a stored period never turns its days into logged days, and a day with nothing is unknown', () => {
	const entries = entriesByDay([entry('a', '2026-09-01'), entry('b', '2026-09-02', 'superseded')]);
	const periods = [period('2026-09-01', '2026-09-05'), period('2026-08-01', '2026-08-31', 'month')];
	const today = '2026-09-20';
	assert.equal(dayState('2026-09-01', today, entries, periods), 'logged');
	// the superseded version is no current entry
	assert.equal(dayState('2026-09-02', today, entries, periods), 'period');
	assert.equal(dayState('2026-09-06', today, entries, periods), 'unknown');
	// a period known only by its month says nothing about one day
	assert.equal(dayState('2026-08-10', today, entries, periods), 'unknown');
	assert.equal(dayState('2026-09-21', today, entries, periods), 'future');
	// an open period has no known days
	assert.equal(dayState('2026-09-11', today, entries, [period('2026-09-10', null)]), 'unknown');
});

test('a coarse bound shows as precisely as it is known and stores its widest day', () => {
	assert.equal(bound('2019-01-01', 'year', 'en-GB'), '2019');
	assert.equal(bound('2025-11-01', 'month', 'en-GB'), 'November 2025');
	assert.equal(bound('2025-11-01', 'month', 'es-ES'), 'noviembre de 2025');
	assert.equal(storedBound('2025-11', 'month', false), '2025-11-01');
	assert.equal(storedBound('2025-11', 'month', true), '2025-11-30');
	assert.equal(storedBound('2019', 'year', true), '2019-12-31');
	// an early year keeps its four digits, so a year start compares with a day end of that year
	assert.equal(storedBound('0099', 'year', false), '0099-01-01');
	assert.ok(storedBound('0099-12-31', 'day', true) >= storedBound('0099', 'year', false));
	assert.equal(storedBound('2025-11-14', 'day', true), '2025-11-14');
});

test('the entry form sends empty fields as null and symptoms in catalogue order', () => {
	const body = entryBody('2026-09-01', { flow: '', pain: ' ', symptoms: new Set(['fatigue', 'cramps']), note: '  ' }, ['cramps', 'headache', 'fatigue']);
	assert.deepEqual(body, { date: '2026-09-01', flow: null, pain: null, symptoms: ['cramps', 'fatigue'], note: null });
	assert.equal(entryIsEmpty(body), false);
	assert.equal(entryIsEmpty({ ...body, symptoms: [] }), true);
	assert.equal(entryBody('2026-09-01', { flow: 'heavy', pain: '0', symptoms: new Set(), note: 'x' }, []).pain, 0);
	assert.ok(painIsValid('') && painIsValid('0') && painIsValid('10'));
	assert.ok(!painIsValid('11') && !painIsValid('2.5') && !painIsValid('-1') && !painIsValid('x'));
});

test('only new, matching and replaced rows write; a kept difference writes nothing', () => {
	const row = (line: number, action: ImportPlan['rows'][number]['action']) => ({
		line,
		record: 'day' as const,
		item_id: null,
		action,
		values: null,
		existing: null,
		problems: [],
		ignored: []
	});
	const plan = {
		sha256: '',
		columns: [],
		unknown_columns: [],
		fingerprint: 'f',
		counts: { days: 5, periods: 0, new: 1, unchanged: 1, corroborate: 1, conflict: 2, invalid: 0 },
		rows: [row(2, 'new'), row(3, 'unchanged'), row(4, 'corroborate'), row(5, 'conflict'), row(6, 'conflict')]
	} satisfies ImportPlan;
	assert.deepEqual(conflictLines(plan), [5, 6]);
	assert.equal(writes(plan, {}), 2);
	assert.equal(writes(plan, { 5: 'replace', 6: 'keep' }), 3);
	assert.equal(writes({ ...plan, rows: [row(3, 'unchanged'), row(5, 'conflict')] }, { 5: 'keep' }), 0);
});

test('cycles run between period starts, newest first, and a long stretch is a gap', () => {
	const cycles = periodCycles([period('2026-09-01', '2026-09-05'), period('2026-08-04', '2026-08-08'), period('2026-01-01', '2026-01-31', 'month')]);
	assert.deepEqual(
		cycles.map((c) => [c.start_on, c.length_days, c.gap, c.uncertain]),
		[
			['2026-08-04', 28, false, false],
			['2026-01-01', 215, true, true]
		]
	);
});

// Fake words: a key shows as itself, with its values, so a test sees which label was chosen.
const words = {
	// a key with no words comes back as itself, as the i18n module does
	t: (k: string) => (k === 'cy_err_not_a_code' ? k : `[${k}]`),
	tf: (k: string, v: Record<string, string | number>) => `${k}(${Object.entries(v).map(([a, b]) => `${a}=${b}`).join(';')})`,
	locale: 'en-US'
};

test('This month shows today\'s month with today selected, so the calendar keeps its tab stop', () => {
	assert.deepEqual(stepMonth('2026-07', 0, '2026-09-14'), { month: '2026-09', selected: '2026-09-14' });
	assert.deepEqual(stepMonth('2026-07', -1, '2026-09-14'), { month: '2026-06', selected: '2026-06-01' });
	assert.deepEqual(stepMonth('2026-12', 1, '2026-09-14'), { month: '2027-01', selected: '2027-01-01' });
});

test('a preview row shows every value in the page\'s words, the note included', () => {
	const day = rowValues({ date: '2026-09-02', flow: 'medium', pain: 3, symptoms: ['cramps'], note: 'Note B' }, words);
	assert.deepEqual(day, ['Sep 2, 2026', '[cy_flow_medium]', 'cy_pain_value(n=3)', '[cy_sym_cramps]', 'cy_note_value(text=Note B)']);
	const stored = rowValues({ id: 'x', date: '2026-09-02', flow: 'medium', pain: 3, symptoms: ['cramps'], note: 'Note A' }, words);
	assert.notDeepEqual(day, stored, 'a change of note alone shows on both sides');
	const period = rowValues(
		{ start_on: '2026-09-01', end_on: '2026-09-30', start_precision: 'month', end_precision: 'month', classification: 'reported' },
		words
	);
	assert.deepEqual(period, ['cy_period_range(start=September 2026;end=September 2026)', '[cy_basis_reported]']);
	assert.deepEqual(rowValues({ start_on: '2019-01-01', end_on: null, start_precision: 'year', end_precision: null, classification: 'recorded' }, words), [
		'cy_period_open(start=2019)',
		'[cy_basis_recorded]'
	]);
	assert.deepEqual(rowValues(null, words), []);
});

test('coded refusals read in the page\'s words, with the values they name', () => {
	assert.equal(
		codedText('period_overlap', { start_on: '2026-09-01', end_on: null, start_precision: 'month', end_precision: null }, words),
		'cy_period_overlap_at(range=cy_period_open(start=September 2026))'
	);
	assert.equal(codedText('csv_too_large', { max_kb: 1024 }, words), 'cy_err_csv_too_large(kb=1024;rows=0;line=0;column=;lines=)');
	assert.equal(codedText('one_replacement', { lines: [3, 5] }, words), 'cy_err_one_replacement(kb=0;rows=0;line=0;column=;lines=3, 5)');
	assert.equal(codedText('not_a_code', {}, words), null);
});

test('two rows may not both change one stored record', () => {
	const row = (line: number, action: 'conflict' | 'corroborate' | 'new', id?: string) => ({
		line,
		record: 'period' as const,
		item_id: null,
		action,
		values: {},
		existing: id ? { id } : null,
		problems: [],
		ignored: [],
		same_record: id ? [] : undefined
	});
	const plan = { sha256: '', columns: [], unknown_columns: [], fingerprint: '', counts: {} as ImportPlan['counts'],
		rows: [row(2, 'conflict', 'p1'), row(3, 'conflict', 'p1'), row(4, 'corroborate', 'p2'), row(5, 'conflict', 'p2'), row(6, 'new')] } as ImportPlan;
	assert.deepEqual(replaceClashes(plan, { 2: 'replace', 3: 'keep' }), []);
	assert.deepEqual(replaceClashes(plan, { 2: 'replace', 3: 'replace' }), [[2, 3]]);
	assert.deepEqual(replaceClashes(plan, { 5: 'replace' }), [[4, 5]]);
	assert.deepEqual(replaceClashes(plan, { 5: 'keep' }), []);
});

test('the download link lets the server name the file, so a split export keeps its .zip name', () => {
	const source = readFileSync(new URL('../src/routes/cycle/CycleImport.svelte', import.meta.url), 'utf8');
	const link = source.match(/<a [^>]*href=\{exportUrl\(profile\)\}[^>]*>/)?.[0];
	assert.ok(link, 'the export link is there');
	assert.match(link, /\sdownload(?=[\s>])/, 'it downloads');
	assert.doesNotMatch(link, /download=/, 'with no fixed file name');
});

const cycleSource = (file: string) => readFileSync(new URL('../src/routes/cycle/' + file, import.meta.url), 'utf8');

test('a refused import says a new preview is shown only when that preview loaded', () => {
	const source = cycleSource('CycleImport.svelte');
	assert.match(source, /async function preview\([^)]*\): Promise<boolean>/, 'the preview reports whether it loaded');
	assert.match(source, /if \(await preview\(f\.name, f\.text\)\) error = t\('cy_import_stale'\)/);
	assert.equal(source.match(/cy_import_stale/g)?.length, 1, 'no other path claims a new preview');
});

test('a day saved over a newer version closes the editor and reloads the month', () => {
	const form = cycleSource('EntryForm.svelte');
	assert.match(form, /status === 409\) onstale\(\)/, 'a 409 goes to the page');
	assert.doesNotMatch(form, /cp_stale/, 'the form never claims a refresh it did not do');
	const page = cycleSource('+page.svelte');
	const stale = page.match(/function staleEntry\(id: number[^)]*\) \{[\s\S]*?\n\t\}/)?.[0] ?? '';
	assert.match(stale, /entryEditor = closeIfCurrent\(entryEditor, id\)/);
	assert.match(stale, /loadMonth\(\)/);
	assert.match(page, /onstale=\{\(\) => staleEntry\(ed\.id[,)]/);
});

test('the page reads the local date again at midnight and when the tab comes back', () => {
	const page = cycleSource('+page.svelte');
	assert.match(page, /let today = \$state\(/, 'today can change');
	assert.match(page, /setHours\(24, 0, 1, 0\)/, 'a timer for the next local midnight');
	assert.match(page, /visibilitychange/, 'and on a return to the tab');
	assert.match(page, /void today;\s*if \(readable\) void loadMonth\(\)/, 'a new date reloads the month with it as as_of');
});

test('a finished save closes only the editor it came from', () => {
	const older = { id: 1 };
	const newer = { id: 2 };
	// the editor that saved is still open: it closes
	assert.equal(closeIfCurrent(older, 1), null);
	// another editor opened since (or the other kind of editor): it stays, with its draft
	assert.equal(closeIfCurrent(newer, 1), newer);
	assert.equal(closeIfCurrent(null, 1), null);
});

test('a reload says how it went only on the view it started on', () => {
	const view = { profile: 'alex', month: '2026-09', selected: '2026-09-02' };
	assert.equal(sameView(view, { ...view }), true);
	assert.equal(sameView(view, { ...view, month: '2026-10' }), false);
	assert.equal(sameView(view, { ...view, selected: '2026-09-03' }), false);
	assert.equal(sameView(view, { ...view, profile: 'sam' }), false);
});

test('the last month of the calendar ends on its last day', () => {
	const days = monthGrid('9999-12').flat().filter((d): d is string => d !== null);
	assert.equal(days.length, 31);
	assert.equal(days[0], '9999-12-01');
	assert.equal(days.at(-1), '9999-12-31');
	// control: an ordinary month keeps its days and its padding
	const september = monthGrid('2026-09');
	assert.equal(september.flat().filter(Boolean).length, 30);
	assert.equal(september.flat().length % 7, 0);
});

// One guard for every async result of the page: the view it began on, and its place on its line.
const guard = () => {
	const shown = { profile: 'alex' as string | undefined, month: '2026-09', selected: '2026-09-02' };
	return { shown, g: new cycle.ViewGuard(() => ({ ...shown })) };
};
const deferred = () => {
	let resolve!: () => void;
	let reject!: (e: Error) => void;
	const promise = new Promise<void>((res, rej) => ((resolve = res), (reject = rej)));
	return { promise, resolve, reject };
};

test('an async result applies only to the view it began on and only while it is the latest', () => {
	const { shown, g } = guard();
	const save = g.begin();
	assert.equal(g.holds(save), true, 'nothing moved: it applies');
	// a save for the 2nd, refused after the person picked the 3rd: no notice lands on the 3rd
	shown.selected = '2026-09-03';
	assert.equal(g.holds(save), false);
	// back on the 2nd with nothing else begun: it is that view's result again
	shown.selected = '2026-09-02';
	assert.equal(g.holds(save), true);
	// a newer action on the same view takes over
	const next = g.begin();
	assert.equal(g.holds(save), false);
	assert.equal(g.latest(save), false);
	assert.equal(g.holds(next), true);
	// another profile: an import begun on alex changes nothing on sam
	const imports = new cycle.ViewGuard(() => ({ profile: shown.profile }));
	const started = imports.begin();
	shown.month = '2026-10';
	assert.equal(imports.holds(started), true, 'another month of the same profile still takes the import');
	shown.profile = 'sam';
	assert.equal(imports.holds(started), false);
});

test('a recovery waits for the load the page shows, not one a newer load replaced', async () => {
	const { g } = guard();
	assert.equal(await g.settled(), null, 'nothing ran');
	const stale = deferred();
	const midnight = deferred();
	g.run(() => stale.promise);
	const waiting = g.settled();
	let settled = false;
	void waiting.then(() => (settled = true));
	const newer = g.run(() => midnight.promise);
	stale.resolve();
	await new Promise((r) => setTimeout(r, 0));
	assert.equal(settled, false, 'the replaced reload settling is not the page reloaded');
	midnight.reject(new Error('offline'));
	await newer.catch(() => undefined);
	const key = await waiting;
	assert.ok(key && g.holds(key), 'it ends on the load the page shows, whose outcome (here a failure) decides');
});

test('a recovery follows a replacement load without waiting for an obsolete request to settle', async () => {
	const { g } = guard();
	const hung = deferred();
	const replacement = deferred();
	g.run(() => hung.promise);
	const waiting = g.settled();
	let settled = false;
	void waiting.then(() => (settled = true));
	// A newer load replaces the hung request; recovery switches to it without waiting for hung.
	g.run(() => replacement.promise);
	await new Promise((r) => setTimeout(r, 0));
	assert.equal(settled, false, 'still waiting while replacement is pending');
	replacement.resolve();
	const key = await waiting;
	assert.ok(key && g.holds(key), 'resolved on the replacement while the obsolete request is still pending');
});

test('the page keys its stale notice, its month loads and its imports with the guard', () => {
	const page = cycleSource('+page.svelte');
	assert.match(
		page,
		/if \(slug !== editorsFor\) \{[\s\S]*?staleNote = false;/,
		'switching profiles clears any stale notice from the previous profile'
	);
	assert.doesNotMatch(page, /let recoveries/, 'no second counter beside the guard');
	assert.match(page, /onstale=\{\(\) => staleEntry\(ed\.id, ed\.key\)\}/, 'a refusal names the view its editor opened on');
	assert.match(page, /key: days\.begin\(\)/, 'the day editor takes the view it opens on');
	const stale = page.match(/async function staleEntry\([^)]*\) \{[\s\S]*?\n\t\}/)?.[0] ?? '';
	assert.match(stale, /if \(!days\.holds\(key\)\) return/, 'a refusal for a view no longer shown only reloads');
	assert.match(stale, /await months\.settled\(\)/, 'the notice waits for the load the page shows');
	assert.match(stale, /months\.holds\(shown\) && !history\.error/, 'and needs it to have succeeded');
	assert.match(page, /return months\.run\(\(\) => history\.run\(/, 'every month load is on the guard\'s line');
	const imported = page.match(/function imported\([^)]*\) \{[\s\S]*?\n\t\}/)?.[0] ?? '';
	assert.match(imported, /if \(!imports\.holds\(key\)\) return;/, 'an import of another profile closes nothing');
	assert.match(page, /begin=\{\(\) => imports\.begin\(\)\} onimported=\{imported\}/);
	const importer = cycleSource('CycleImport.svelte');
	const confirm = importer.match(/async function confirm\(\) \{[\s\S]*?\n\t\}/)?.[0] ?? '';
	assert.match(confirm, /const started = begin\(\);\s*try \{\s*const done = await commitImport/, 'the key is taken when the import is sent');
	assert.match(confirm, /onimported\(started\)/);
});

test('periodCycles excludes future starts after asOf and carries start_precision', () => {
	const list = [
		period('2026-11-01', '2026-11-05', 'year'),
		period('2026-12-01', '2026-12-05', 'day'),
		period('2026-12-29', '2027-01-02', 'day')
	];
	const cycles = periodCycles(list, '2026-12-15');
	assert.equal(cycles.length, 1);
	assert.equal(cycles[0].start_on, '2026-11-01');
	assert.equal(cycles[0].start_precision, 'year');
	assert.equal(cycles[0].next_start_on, '2026-12-01');
	assert.equal(cycles[0].uncertain, true);

	const page = cycleSource('+page.svelte');
	assert.match(page, /periodCycles\(periods\.data \?\? \[\], today\)/);
	assert.match(page, /bound\(c\.start_on, c\.start_precision \?\? 'day', locale\)/);
	assert.match(page, /\{#if c\.uncertain\}<span class="chip">\{t\('cy_cycle_uncertain'\)\}<\/span>\{\/if\}/);
	assert.match(page, /disabled=\{recovering !== null && days\.holds\(recovering\)\}/);
});

test('codedText renders cycle_document_conflict with translated doc_type and retracted copy in every locale', () => {
	for (const lang of LANGS) {
		const table = lang.table as Record<string, string>;
		const words = {
			locale: lang.intl,
			t: (k: string) => table[k] ?? k,
			tf: (k: string, vars: Record<string, string | number>) =>
				(table[k] ?? k).replace(/\{(\w+)\}/g, (_, n: string) => String(vars[n] ?? `{${n}}`))
		};
		const active = codedText('cycle_document_conflict', { doc_type: 'lab_report', retracted: false }, words);
		assert.ok(active, `${lang.code}: active conflict must render`);
		assert.ok(active.includes(table.i2_dt_lab_report), `${lang.code}: must include translated doc_type: ${active}`);
		assert.ok(!active.includes('lab_report'), `${lang.code}: must not show raw slug: ${active}`);

		const fallback = codedText('cycle_document_conflict', { doc_type: 'unknown_kind', retracted: false }, words);
		assert.ok(fallback?.includes(table.i2_dt_other), `${lang.code}: unknown doc_type must fall back to i2_dt_other: ${fallback}`);

		const retracted = codedText('cycle_document_conflict', { doc_type: 'wearables', retracted: true }, words);
		assert.equal(retracted, table.cy_err_cycle_document_conflict_retracted, `${lang.code}: retracted copy`);
	}
});

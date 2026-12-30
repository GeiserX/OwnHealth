// A new record's home page says where it stands, from nothing uploaded to the first result with a source,
// with one next step each time. It can be hidden, and comes back only when the record is empty again.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { dict } from '../src/lib/i18n/dict.ts';
import { firstRun, hiddenMark, markKey, needsImports, nextMark, readMark, withFailed, type FirstRunAnswers, type Mark } from '../src/lib/logic/first_run.ts';

const read = (p: string) => readFileSync(new URL(p, import.meta.url), 'utf8');

const ME = '00000000-0000-4000-8000-00000000000a';
const OTHER = '00000000-0000-4000-8000-00000000000b';
type Over = { [K in keyof FirstRunAnswers]?: unknown };
const card = (markers: unknown[] = [], withheld = false) => ({ key: 'liver', name: 'Liver', status: 'nodata', markers, withheld });
const dash = (o: object = {}) => ({ systems: [card()], medications: [], changes: [], genome: null, review_open: 0, ...o });
const item = (kind: string, o: object = {}) => ({ id: `i-${kind}`, kind, profile_id: ME, payload: {}, ...o });
const queue = (...items: unknown[]) => ({ items, open: items.length });
const job = (state: string, o: object = {}) => ({ id: 7, kind: 'import.pdf', state, profile_id: ME, filename: 'labnorte.pdf', ...o });
const failedItem = item('job_failed', { payload: { kind: 'import.pdf', error: 'pdf_password: locked' } });
/** An empty record of a person who may upload, with `o` on top. */
const answers = (o: Over = {}): FirstRunAnswers =>
	({ profileId: ME, canAdd: true, dash: dash(), queue: queue(), jobs: [], docs: [], ...o }) as unknown as FirstRunAnswers;
const step = (o: Over = {}) => firstRun(answers(o))?.step ?? null;
const RESULT = card([{ src: 'src_1' }]);

test('nothing uploaded', () => {
	assert.equal(step(), 'empty');
	// a withdrawn file is not in the record any more
	assert.equal(step({ jobs: [job('done')], docs: [{ status: 'retracted' }] }), 'empty');
});

test('a file being processed, queued or running, is named by its job', () => {
	for (const state of ['queued', 'running']) {
		const r = firstRun(answers({ jobs: [job(state)], docs: [{ status: 'active' }] }));
		assert.deepEqual([r?.step, r?.running], ['processing', [7]]);
	}
	// another profile's import, and work that is no import, are not this record's file
	assert.equal(step({ jobs: [job('running', { profile_id: OTHER })] }), 'empty');
	assert.equal(step({ jobs: [job('running', { kind: 'rederive' })] }), 'empty');
});

test('everything held for review counts what waits, also past the first page', () => {
	const r = firstRun(answers({ queue: queue(item('candidate_row'), item('pending_document')) }));
	assert.deepEqual([r?.step, r?.waiting], ['held', 2]);
	assert.equal(firstRun(answers({ queue: { items: [item('candidate_row')], open: 31 } }))?.waiting, 31);
	// the server's count per kind covers the pages this one does not hold, and tells notices from waiting items
	const page = (o: object) => firstRun(answers({ queue: o }));
	const notices = page({ items: [item('source_gap')], open: 31, open_by_kind: { source_gap: 1, candidate_row: 30 } });
	assert.deepEqual([notices?.step, notices?.waiting], ['held', 30]);
	assert.equal(page({ items: [item('candidate_row')], open: 31, open_by_kind: { source_gap: 30, candidate_row: 1 } })?.waiting, 1);
	assert.equal(page({ items: [item('candidate_row', { profile_id: null })], open: 1, open_by_kind: { candidate_row: 1 } })?.step, 'empty');
	// notices and another profile's items are not something this person sent in
	assert.equal(step({ queue: queue(item('restore_check_failed', { profile_id: null }), item('source_gap'), item('candidate_row', { profile_id: OTHER })) }), 'empty');
});

test('part of it accepted, then a result with a source and nothing waiting', () => {
	const some = dash({ systems: [RESULT] });
	const partial = firstRun(answers({ dash: some, queue: queue(item('candidate_row')) }));
	assert.deepEqual([partial?.step, partial?.waiting], ['partial', 1]);
	const done = firstRun(answers({ dash: some }));
	assert.deepEqual([done?.step, done?.source], ['done', 'src_1']);
	// a medicine has a source too; a wearable value has none, so there is nothing to link
	assert.equal(firstRun(answers({ dash: dash({ medications: [{ name: 'x', src: 'src_2' }] }) }))?.source, 'src_2');
	assert.equal(step({ dash: dash({ systems: [card([{ src: null }])] }) }), null);
});

test('a failed import is failed, not processing, and names the item with its reason', () => {
	const r = firstRun(answers({ queue: queue(failedItem), jobs: [job('dead')], docs: [{ status: 'active' }] }));
	assert.deepEqual([r?.step, r?.failedItem], ['failed', 'i-job_failed']);
	// a new upload under way comes first; a failure a person closed is settled
	assert.equal(step({ queue: queue(failedItem), jobs: [job('running', { id: 8 }), job('dead')] }), 'processing');
	assert.equal(step({ jobs: [job('dead')], docs: [{ status: 'active' }] }), 'stored');
});

test('a stored file that gave no result is not called empty', () => {
	assert.equal(step({ jobs: [job('done')], docs: [{ status: 'active' }] }), 'stored');
});

test('a viewer learns a failure from the job, and nothing about a review queue', () => {
	assert.equal(step({ canAdd: false, jobs: [job('dead')], docs: [{ status: 'active' }] }), 'failed');
	assert.equal(step({ canAdd: false, queue: queue(item('candidate_row')) }), 'empty');
});

test('what the access hides leaves no trace', () => {
	// the server blanks the file name of a job this reader may not see
	for (const state of ['running', 'dead']) assert.equal(step({ canAdd: false, jobs: [job(state, { filename: null })], docs: [{ status: 'active' }] }), 'stored');
	assert.equal(step({ jobs: [job('running', { filename: null })] }), 'empty');
	// a card that is hidden may hold values: the page claims neither "empty" nor "no result"
	const hidden = dash({ systems: [card(), card([], true)] });
	assert.equal(step({ dash: hidden }), null);
	assert.equal(step({ dash: hidden, docs: [{ status: 'active' }] }), null);
	assert.equal(step({ dash: dash({ systems: [card([{ src: 'src_1' }], true)] }) }), null);
	// a failure whose reason was taken out of the item
	assert.equal(step({ queue: queue(item('job_failed', { payload: { kind: 'import.pdf' } })) }), 'empty');
});

test('nothing is said before the answers arrive, and they are asked for only when they decide', () => {
	assert.equal(step({ jobs: undefined, docs: undefined }), null);
	assert.equal(needsImports(answers()), true);
	assert.equal(needsImports(answers({ dash: dash({ systems: [RESULT] }) })), false);
	assert.equal(needsImports(answers({ queue: queue(item('candidate_row')) })), false);
});

const next = (m: Mark, o: Over = {}) => nextMark(m, firstRun(answers(o)));
const established = { dash: dash({ systems: [RESULT] }) };
const held = { queue: queue(item('candidate_row')) };

test('a failed request decides no step and changes no saved choice', () => {
	const file = { docs: [{ status: 'active' }] };
	for (const o of [{ jobs: null }, { docs: null }, { queue: null }, { jobs: null, ...file }, { queue: null, jobs: [job('dead')], ...file }, { queue: null, dash: dash({ review_open: 4 }) }, { queue: null, canAdd: false }]) {
		assert.equal(step(o), null, JSON.stringify(o));
		for (const m of [null, 'on', 'off', 'over'] as const) assert.equal(next(m, o), m);
	}
	assert.equal(needsImports(answers({ queue: null })), false);
	// what did arrive still counts: the job list alone tells that a file is being read
	assert.equal(step({ jobs: [job('running')], docs: null }), 'processing');
});

test('the steps start on a new record only, and follow it to its first result', () => {
	assert.equal(next(null), 'on');
	assert.equal(next(null, held), 'on');
	assert.equal(next(null, established), null);
	assert.equal(next(null, { docs: [{ status: 'active' }] }), null);
	assert.equal(next('on', established), 'on');
});

test('hidden stays hidden, and comes back only when the record is empty again', () => {
	const hide = (o: Over = {}) => hiddenMark(firstRun(answers(o))!);
	assert.equal(hide(), 'off');
	assert.equal(next('off'), 'off', 'hidden while empty: the same empty record does not bring it back');
	assert.equal(next('off', held), 'over');
	assert.equal(hide(held), 'over');
	assert.equal(next('over', held), 'over');
	assert.equal(next('over', established), 'over', 'finished stays finished');
	assert.equal(next('over'), 'on', 'empty again');
	assert.equal(nextMark('over', null), 'over');
});

test('the choice is kept per person and per profile, with ids only', () => {
	assert.equal(markKey('u1', 'p1'), 'oh.start.u1.p1');
	assert.equal(new Set([markKey('u1', 'p1'), markKey('u2', 'p1'), markKey('u1', 'p2')]).size, 3);
	for (const v of ['on', 'off', 'over']) assert.equal(readMark(v), v);
	for (const v of [null, '', 'LDL']) assert.equal(readMark(v), null);
	assert.match(read('../src/routes/+page.svelte'), /markKey\(app\.me\.user\.id, profile\.id\)/);
});

test('the empty step leads with an upload button and the other ways in, for who may add data', () => {
	const c = read('../src/lib/components/FirstRun.svelte');
	const go = c.slice(c.indexOf('{#if start}\n'), c.indexOf("{:else if run.step === 'processing'}"));
	assert.match(go, /<a class="btn pri" href="\/import-review">\{t\('h1_go_upload'\)\}<\/a>/);
	for (const to of ['/biomarkers?add=1', '/inbox', '/genome', '/family']) assert.ok(go.includes(`href="${to}"`), to);
	assert.match(c, /const start = \$derived\(run\.step === 'empty' && canAdd\)/);
	assert.match(read('../src/routes/+page.svelte'), /const canAdd = \$derived\(!!profile && profile\.role !== 'viewer'/);
});

test('a failed import without an item leads to Documents', () => {
	assert.match(read('../src/lib/components/FirstRun.svelte'), /!canAdd \|\| \(run\.step === 'failed' && !run\.failedItem\) \? '\/documents'/);
});

test('?add=1 opens the hand-entry form on Biomarkers', () => {
	assert.match(read('../src/routes/biomarkers/+page.svelte'), /let adding = \$state\(page\.url\.searchParams\.get\('add'\) === '1'\)/);
});

test('every step has its words in English and Spanish', () => {
	const keys = ['empty', 'processing', 'held', 'failed', 'stored', 'partial', 'done'].flatMap((s) => [`fr_${s}_t`, `fr_${s}_d`]);
	for (const k of [...keys, 'h1_go_upload', 'h1_go_manual', 'h1_go_inbox', 'h1_go_genome', 'h1_go_family', 'h1_go_d'])
		for (const table of [dict.en, dict.es] as Record<string, string>[]) assert.ok(table[k], k);
});

test('a failure shows before its end is recorded, and the page goes on asking about it', () => {
	const docs = [{ status: 'active' }];
	const look = (o: Over) => {
		const r = firstRun(answers(o));
		return [r?.step, r?.failedItem, r?.running];
	};
	// with a stored file or without one, and beside the item of an older failure, which is not its reason
	assert.deepEqual(look({ jobs: [job('failed')], docs }), ['failed', null, [7]]);
	assert.deepEqual(look({ jobs: [job('failed')] }), ['failed', null, [7]]);
	assert.deepEqual(look({ jobs: [job('failed')], docs, queue: queue(failedItem) }), ['failed', null, [7]]);
	// its end: the item with the reason, or an import that was saved after all
	assert.deepEqual(look({ jobs: [job('dead')], docs, queue: queue(failedItem) }), ['failed', 'i-job_failed', []]);
	assert.deepEqual(look({ jobs: [job('done')], docs }), ['stored', null, []]);
	// a file still being read comes first, and both are asked about
	assert.deepEqual(look({ jobs: [job('running', { id: 8 }), job('failed')], docs }), ['processing', null, [8, 7]]);
	// a viewer learns it from the job, as before, and the page asks on
	assert.deepEqual(look({ canAdd: false, jobs: [job('failed')], docs }), ['failed', null, [7]]);
	// a job whose file this reader may not see is still not told
	assert.deepEqual(look({ jobs: [job('failed', { filename: null })], docs }), ['stored', null, []]);
});

test('a later answer turns a running job of the list into a failed one, and nothing else', () => {
	const jobs = [job('running'), job('done', { id: 8 }), job('queued', { id: 9 })] as unknown as NonNullable<FirstRunAnswers['jobs']>;
	assert.deepEqual(withFailed(jobs, [7, 8])?.map((j) => j.state), ['failed', 'done', 'queued']);
	assert.deepEqual(withFailed(jobs, []), jobs);
	assert.equal(withFailed(null, [7]), null);
});

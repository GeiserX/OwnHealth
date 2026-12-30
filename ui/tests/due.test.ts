// The Due card and the Due screen: one list from the prevention document and the older lab-gap rows,
// with nothing shown twice.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { dateParts, dueCard, dueCardView, dueColor, dueScreenOpen, gapShortKey, glanceKey, isOpen, lockedScopes, partialScopes, type DueItem, type GlanceDue } from '../src/lib/logic/due.ts';

const item = (key: string, status: DueItem['status'], extra: Partial<DueItem> = {}): DueItem => ({
	key,
	rule: key,
	area: 'screening',
	kind: 'every_n_months',
	status,
	src: [],
	title: key,
	why: 'why',
	...extra
});
const hcvRow: GlanceDue = { title: 'Hepatitis C antibody', why: 'never', status: 'watch', kind: 'lab', phase: null, rule: 'infect.hcv.once_adult' };
const thyroidRow: GlanceDue = { title: 'Retest TSH + FT4', why: 'stale', status: 'stale', kind: 'lab', phase: null, rule: 'recency.thyroid' };

test('a lab gap the prevention list holds shows once, from the prevention list', () => {
	const prevention = [
		item('es.cancer.breast', 'due'),
		item('never:infect.hcv.once_adult:hcv_ab', 'due', { rule: 'infect.hcv.once_adult', area: 'lab', kind: 'never_measured', title: 'Hepatitis C antibody' }),
		item('stale:recency.thyroid:tsh', 'overdue', { rule: 'recency.thyroid', area: 'lab', kind: 'recency' })
	];
	const rows = dueCard([hcvRow, thyroidRow], prevention);
	assert.deepEqual(
		rows.map((r) => r.key),
		['es.cancer.breast', 'never:infect.hcv.once_adult:hcv_ab', 'stale:recency.thyroid:tsh']
	);
	assert.equal(rows.filter((r) => r.title === 'Hepatitis C antibody').length, 1);
});

test('without prevention items (no read:records) the older lab rows stay', () => {
	assert.deepEqual(
		dueCard([hcvRow, thyroidRow], []).map((r) => [r.title, r.color, r.word]),
		[
			['Hepatitis C antibody', 'watch', 'watch'],
			['Retest TSH + FT4', 'stale', 'stale']
		]
	);
	assert.equal(dueCard([hcvRow], undefined).length, 1, 'an older server without the key');
});

test('a lab gap the person snoozed stays off the card: its older row does not come back', () => {
	// the only HCV analyte is snoozed, so the prevention list shows no item of that rule
	const prevention = [item('es.cancer.breast', 'due')];
	assert.deepEqual(
		dueCard([hcvRow, thyroidRow], prevention, []).map((r) => r.key),
		['es.cancer.breast']
	);
	assert.deepEqual(
		dueCard([hcvRow], [], ['read:records']).map((r) => r.title),
		['Hepatitis C antibody'],
		'a token without read:records keeps the older rows'
	);
});

test('the older rows of one rule that misses several analytes each get their own key', () => {
	const rule = 'genelab.thiopurine.blood_count';
	const never = (title: string): GlanceDue => ({ title, why: 'never', status: 'watch', kind: 'lab', phase: null, rule });
	const stale: GlanceDue = { title: 'White blood cells retest', why: 'stale', status: 'stale', kind: 'lab', phase: null, rule };
	const rows = dueCard([never('White blood cells'), never('Platelets'), never('Haemoglobin'), stale], []);
	const keys = rows.map((r) => r.key);
	assert.equal(new Set(keys).size, 4, keys.join(' '));
	assert.equal(keys[0], 'glance:genelab.thiopurine.blood_count:White blood cells');
	assert.equal(glanceKey({ ...stale, rule: undefined }), 'glance::White blood cells retest');
});

test('the card lists open items only, each with its colour and word', () => {
	const rows = dueCard([], [item('a', 'overdue'), item('b', 'up_to_date'), item('c', 'upcoming'), item('d', 'not_assessed')]);
	assert.deepEqual(
		rows.map((r) => [r.key, r.color, r.word]),
		[
			['a', 'out', 'due_st_overdue'],
			['c', 'stale', 'due_st_upcoming']
		]
	);
	assert.equal(isOpen({ status: 'due' }), true);
	assert.equal(isOpen({ status: 'up_to_date' }), false);
	assert.equal(dueColor('up_to_date'), 'ok');
	assert.equal(dueColor('not_assessed'), 'nodata');
});

test('an empty Due card that withholds items names the scopes, and a card with rows does not', () => {
	assert.equal(lockedScopes([], ['read:records']), 'read:records');
	assert.equal(lockedScopes([], ['read:labs', 'read:records']), 'read:labs, read:records');
	assert.equal(lockedScopes([], []), null);
	assert.equal(lockedScopes([], undefined), null);
	assert.equal(lockedScopes(dueCard([hcvRow], []), ['read:records']), null);
});

test('a Due card with rows still names the scopes of the items it leaves out', () => {
	assert.equal(partialScopes(dueCard([hcvRow], []), ['read:labs']), 'read:labs');
	assert.equal(partialScopes(dueCard([hcvRow], []), []), null);
	assert.equal(partialScopes(dueCard([hcvRow], []), undefined), null);
	assert.equal(partialScopes([], ['read:labs']), null);
});

test('the Due card links to the Due screen only when the caller can read what it lists', () => {
	assert.equal(dueScreenOpen(undefined), true);
	assert.equal(dueScreenOpen([]), true);
	assert.equal(dueScreenOpen(['read:labs']), true);
	assert.equal(dueScreenOpen(['read:records']), false);
	assert.equal(dueScreenOpen(['read:labs', 'read:records']), false);
});

// The dashboard's Due card lists six rows. With the Due screen open to the caller the rest are a
// link away; without read:records there is no screen, so the card itself reveals them.
test('the Due card reveals its hidden rows when the Due screen is closed to the caller', () => {
	const rows = Array.from({ length: 8 }, (_, n) => ({ key: `k${n}`, title: `t${n}`, why: '', color: 'watch', word: 'due', area: 'lab', phase: null }));
	assert.deepEqual(
		[dueCardView(rows, 6, true, false)].map((v) => [v.rows.length, v.more, v.action]),
		[[6, 2, 'link']]
	);
	const shut = dueCardView(rows, 6, false, false);
	assert.deepEqual([shut.rows.length, shut.more, shut.action], [6, 2, 'expand']);
	const all = dueCardView(rows, 6, false, true);
	assert.deepEqual([all.rows.length, all.more, all.action], [8, 0, 'collapse']);
	const few = dueCardView(rows.slice(0, 4), 6, false, false);
	assert.deepEqual([few.rows.length, few.more, few.action], [4, 0, null]);
});

// A document gap on the dashboard card: each ISO date stays on one line, and the note is one short line.
test('a document gap row keeps its dates whole and its note short', () => {
	assert.deepEqual(dateParts('Records from 2016-05-10 to 2021-11-09'), ['Records from ', '2016-05-10', ' to ', '2021-11-09', '']);
	assert.deepEqual(dateParts('Mammography'), ['Mammography']);
	assert.equal(gapShortKey('gap:visit:2025-11-10:ffe275da'), 'gap_short_visit');
	assert.equal(gapShortKey('gap:hole:2016-05-10:2021-11-09'), 'gap_short_hole');
	assert.equal(gapShortKey('gap:claim:2025-11-10'), 'gap_short_visit');
});

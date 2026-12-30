// Rows of one report that wait for the same printed unit are decided together: which rows share the decision, which
// stay out and why, and what an accept sends. The rows come from the synthetic 20-row task and its answer key.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { acceptConfirmed, acceptReadyRows, acceptRows, becomes, confirmUnit, decisionGroups, everyRow, heldForUnit, notSent, OPEN_LIMIT, printedRow, rowLabel, rowsOnHold, sameResult, stillConfirmed, type RowOutcome } from '../src/lib/logic/decision_groups.ts';
import { shownDay } from '../src/lib/logic/date_order.ts';
import { dict } from '../src/lib/i18n/dict.ts';
import { buildTask, paperSvg, scoreTask, TASK_UNITS, type Decision, type Form, type Role, type TaskItem } from './fixtures/review_grouping.ts';

const FORMS: Form[] = ['A', 'B'];
const CONF = 0.95;
const items = (form: Form) => buildTask(form).rows.map((r) => r.item);
const names = (rows: { payload: Record<string, unknown> }[]) => rows.map((r) => printedRow(r).name);
/** A copy of an item with some of its observation changed. */
const withObs = (item: TaskItem, obs: Record<string, unknown>): TaskItem => ({
	...item,
	payload: { ...item.payload, observation: { ...(item.payload.observation as object), ...obs } }
});
/** The same for a cell, and for the whole payload. */
const withCell = (item: TaskItem, cell: string, text: string): TaskItem => withPayload(item, { cells: { ...(item.payload.cells as object), [cell]: { text } } });
const withPayload = (item: TaskItem, over: Record<string, unknown>): TaskItem => ({ ...item, payload: { ...item.payload, ...over } });
const unitGroup = () => decisionGroups(items('A'), CONF)[0];

test('each form has 20 rows, 13 to accept and 7 that stay pending, and every row can be told apart', () => {
	const want: Record<Role, number> = { unit: 9, trap: 1, single: 1, clean: 2, conflict: 1, duplicate: 1, low_conf: 1, untrusted: 1, no_value: 1, twice: 2 };
	for (const form of FORMS) {
		const { rows } = buildTask(form);
		const count: Partial<Record<Role, number>> = {};
		for (const r of rows) count[r.role] = (count[r.role] ?? 0) + 1;
		assert.deepEqual(count, want, form);
		assert.equal(rows.filter((r) => r.unit !== null).length, 13, form);
	}
	// the page builds the id of a row's label from the first eight characters
	assert.equal(new Set(FORMS.flatMap(items).map((i) => i.id.slice(0, 8))).size, 40);
});

test('rows that wait only for the same printed unit form one group', () => {
	assert.deepEqual(
		decisionGroups(items('A'), CONF).map((g) => [g.printed, names(g.rows)]),
		[
			['mg/dI', ['Glucose', 'Creatinine', 'Albumin', 'Uric acid', 'Calcium', 'Urea']],
			['U/I', ['ALT', 'AST', 'GGT', 'Alkaline phosphatase']]
		]
	);
});

test('no row that the answer key keeps pending is ever in a group, and each one with the unit is listed with its reason', () => {
	for (const form of FORMS) {
		const pending = new Set(buildTask(form).rows.filter((r) => r.unit === null).map((r) => r.item.id));
		const groups = decisionGroups(items(form), CONF);
		assert.deepEqual(groups.flatMap((g) => g.rows).filter((r) => pending.has(r.id)), []);
		assert.deepEqual(new Set(groups.flatMap((g) => g.exceptions).map((x) => x.row.id)), pending);
	}
	assert.deepEqual(
		decisionGroups(items('A'), CONF).map((g) => g.exceptions.map((x) => [printedRow(x.row).name, x.why])),
		[
			[
				['Total cholesterol', ['i2_reason_conflict']],
				['HDL cholesterol', ['gd_grp_why_conf']],
				['Triglycerides', ['i2_reason_duplicate']],
				['Note', ['i2_reason_possible_injection']],
				['Iron', ['gd_grp_why_value']]
			],
			[
				['LDH', ['gd_grp_why_twice']],
				['LDH', ['gd_grp_why_twice']]
			]
		]
	);
});

test('a row leaves the group for a failed check, its grounding or a date that waits', () => {
	const [first, ...rest] = unitGroup().rows;
	const why = (row: TaskItem, waits?: (id: string) => boolean) => decisionGroups([row, ...rest], CONF, waits)[0].exceptions.map((x) => x.why);
	assert.deepEqual(why(first), []);
	assert.deepEqual(why({ ...first, payload: { ...first.payload, checks: [{ ok: false, reason: 'range_parse' }] } }), [['i2_reason_range_parse']]);
	assert.deepEqual(why({ ...first, payload: { ...first.payload, checks: [{ ok: false, reason: null }] } }), [['i2_reason_other']]);
	assert.deepEqual(why({ ...first, payload: { ...first.payload, grounding: 'ungrounded' } }), [['i2_reason_not_grounded']]);
	assert.deepEqual(why({ ...first, payload: { ...first.payload, grounding: 'ungrounded_no_word_layer' } }), [['fu_no_word_layer']]);
	assert.deepEqual(why(first, (id) => id === first.id), [['gd_grp_why_date']]);
});

test('the same unit in another report or in another spelling is another decision', () => {
	const [first, second, third] = unitGroup().rows;
	const other = { ...third, document_id: '5e0d44a1-0000-4000-8000-c00000000000' };
	assert.deepEqual(decisionGroups([first, second, other], CONF).map((g) => names(g.rows)), [names([first, second])]);
	// each of the two texts alone makes another decision, also when only its case differs
	for (const spelled of [withCell(third, 'unit', 'mg/di'), withObs(third, { printed_unit: 'mg/di' }), withCell(third, 'unit', 'MG/dI'), withObs(third, { printed_unit: 'MG/dI' })])
		assert.deepEqual(decisionGroups([first, second, spelled], CONF).map((g) => names(g.rows)), [names([first, second])]);
});

test('one row is no group, and neither are decided, FHIR or archive rows', () => {
	const [first, second] = unitGroup().rows;
	assert.equal(decisionGroups([first, second], CONF).length, 1);
	assert.deepEqual(decisionGroups([first], CONF), []);
	assert.deepEqual(decisionGroups([first, { ...second, status: 'accepted' }], CONF), []);
	assert.deepEqual(decisionGroups([first, { ...second, payload: { ...second.payload, src: { kind: 'fhir_import' } } }], CONF), []);
	assert.deepEqual(decisionGroups([first, { ...second, payload: { ...second.payload, archive_pdf: true } }], CONF), []);
	assert.deepEqual(decisionGroups([first, second].map((r) => ({ ...r, document_id: null })), CONF), []);
	// nothing printed: there is no text that the rows share
	const blank = [first, second].map((r) => ({ ...withObs(r, { printed_unit: null }), payload: { ...withObs(r, { printed_unit: null }).payload, cells: {} } }));
	assert.deepEqual(decisionGroups(blank, CONF), []);
});

test('a changed value of the report for the same test and time keeps a row out, and is in no group itself', () => {
	const [first, second, third] = unitGroup().rows;
	const amended = { ...withObs(first, { printed_value: '610', value_num: '610' }), id: 'amended', kind: 'amended_report' as const };
	const groups = decisionGroups([first, second, third, amended], CONF);
	assert.deepEqual(groups.map((g) => names(g.rows)), [names([second, third])]);
	assert.deepEqual(groups[0].exceptions.map((x) => [x.row.id, x.why]), [[first.id, ['gd_grp_why_twice']]]);
	// a settled one, or one of another time, says nothing about the row
	for (const other of [{ ...amended, status: 'rejected' as const }, withObs(amended, { effective_at: '2025-03-11T00:00:00+00:00' })])
		assert.deepEqual(decisionGroups([first, second, third, other], CONF).map((g) => names(g.rows)), [names([first, second, third])]);
	// held for its unit too, it still replaces a saved result
	assert.deepEqual(decisionGroups([second, { ...third, kind: 'amended_report' as const }], CONF), []);
});

test('two rows are for the same time when it is the same instant, or the same day where one has only a day', () => {
	const [first, second, third] = unitGroup().rows;
	const at = (item: TaskItem, effective_at: string, precision = 'exact') => withPayload(withObs(item, { effective_at }), { effective_precision: precision });
	/** Whether another value for the test of the first row, at another spelling or time, keeps that row out. */
	const twice = (one: [string, string?], two: [string, string?], kind: TaskItem['kind'] = 'candidate_row') => {
		const other = { ...at(first, ...two), id: 'other', kind };
		return !decisionGroups([at(first, ...one), second, third, other], CONF)[0].rows.some((r) => r.id === first.id);
	};
	for (const kind of ['candidate_row', 'amended_report'] as const) {
		for (const same of ['2026-03-11T08:00:00+00:00', '2026-03-11T08:00:00.000Z', '2026-03-11T10:00:00+02:00'])
			assert.ok(twice(['2026-03-11T08:00:00Z'], [same], kind), `${kind} ${same}`);
		assert.ok(!twice(['2026-03-11T08:00:00Z'], ['2026-03-11T09:00:00Z'], kind), 'another hour is another result');
	}
	// with a day only, the hour says nothing
	assert.ok(twice(['2026-03-11T00:00:00Z', 'date'], ['2026-03-11T09:00:00Z']));
	assert.ok(twice(['2026-03-11'], ['2026-03-11T09:00:00Z']));
	assert.ok(!twice(['2026-03-11T00:00:00Z', 'date'], ['2026-03-12T00:00:00Z']));
});

test('only a row that could share its unit makes the page say why nothing is offered', () => {
	const clean = buildTask('A').rows.find((r) => r.role === 'clean')!.item;
	const [first] = unitGroup().rows;
	assert.ok(heldForUnit([clean, first]));
	assert.ok(!heldForUnit([clean, { ...first, status: 'accepted' }, { ...first, kind: 'amended_report' }, withPayload(first, { archive_pdf: true })]));
});

test('while a unit is confirmed, the other accepts leave every row with that unit alone, and no other row', () => {
	const groups = decisionGroups(items('A'), CONF);
	const held = rowsOnHold(groups, (g) => g.printed === 'mg/dI');
	const printed = (i: TaskItem) => (i.payload.observation as { printed_unit: string }).printed_unit;
	assert.deepEqual(new Set(held), new Set(items('A').filter((i) => printed(i) === 'mg/dI').map((i) => i.id)));
	assert.equal(held.length, 11);
	assert.deepEqual(rowsOnHold(groups, () => false), []);
});

test('a row is named with its value and its day', () => {
	const [glucose] = unitGroup().rows;
	const later = withObs(glucose, { effective_at: '2026-11-03T00:00:00+00:00' });
	assert.equal(rowLabel(glucose), 'Glucose · 92 mg/dI · 2026-03-11');
	assert.notEqual(rowLabel(later), rowLabel(glucose));
	const undated = withObs(glucose, { effective_at: null });
	assert.equal(rowLabel(undated), 'Glucose · 92 mg/dI');
});

test('the preview keeps the printed text and shows the number that was read, with its comparator', () => {
	const [glucose] = unitGroup().rows;
	assert.deepEqual(printedRow(glucose), { name: 'Glucose', value: '92 mg/dI', range: '70 - 100' });
	assert.equal(becomes(glucose, 'mg/dL'), '92 mg/dL');
	assert.equal(becomes(withObs(glucose, { printed_value: '1,05', value_num: '1.05' }), 'mg/dL'), '1,05 mg/dL');
	// the number was read in another way than it is printed: the preview shows the one that was read
	assert.equal(becomes(withObs(glucose, { printed_value: '1.200', value_num: '1200' }), 'mg/dL'), '1200 mg/dL');
	assert.equal(becomes(withObs(glucose, { printed_value: '<0,5', value_num: '0.5', value_cmp: '<' }), 'mg/dL'), '<0.5 mg/dL');
	// a comparator that is not in the printed digits is shown all the same
	assert.equal(becomes(withObs(glucose, { printed_value: '92', value_cmp: '<' }), 'mg/dL'), '<92 mg/dL');
});

test('a confirmation covers only the unit and the rows a person saw', () => {
	const [a, b, c] = unitGroup().rows;
	const confirmed = confirmUnit(' mg/dL ', [a, b]);
	assert.equal(confirmed.unit, 'mg/dL');
	assert.ok(stillConfirmed(confirmed, 'mg/dL', [a, b]));
	assert.ok(stillConfirmed(confirmed, 'mg/dL', [a]), 'a row taken out needs no new confirmation');
	assert.ok(!stillConfirmed(confirmed, 'g/dL', [a, b]));
	assert.ok(!stillConfirmed(confirmed, 'mg/dL', [a, b, c]));
	assert.ok(!stillConfirmed(confirmed, 'mg/dL', [a, withObs(b, { printed_value: '1.9', value_num: '1.9' })]));
	// what the preview shows of a row is part of it, also where only a cell or the date differs
	for (const other of [withCell(b, 'value', '1.9'), withCell(b, 'unit', 'g/dI'), withObs(b, { effective_at: '2026-11-03T00:00:00+00:00' }), withPayload(b, { date_read_in: 'month_first' })])
		assert.ok(!stillConfirmed(confirmed, 'mg/dL', [a, other]));
	assert.ok(!stillConfirmed(confirmed, 'mg/dL', []));
	assert.ok(!stillConfirmed(undefined, 'mg/dL', [a]));
});

/** What an accept sent: the id, the token of the card, the edits, the kind and the day. */
type Sent = [id: string, seen: string | undefined, edits: unknown, saw: string, day: string | null];
const fail = (status?: number, code?: string) => Object.assign(new Error('synthetic'), status ? { status, code } : {});
const wire = (rows: TaskItem[]): Sent[] => rows.map((r) => [r.id, r.seen, { unit_ucum: 'mg/dL' }, 'candidate_row', '2026-03-11']);

/** Runs the accept of `rows`. `open` answers with the open items of the report, `accept` with what the server does. */
async function run(rows: TaskItem[], open: () => TaskItem[], accept: (id: string) => void = () => undefined, live: () => boolean = () => true) {
	const sent: Sent[] = [];
	let lists = 0;
	const outcomes = await acceptConfirmed(rows, confirmUnit('mg/dL', rows), {
		open: async () => { lists++; return open(); },
		groups: (now) => decisionGroups(now, CONF),
		accept: async (row, ...rest) => { sent.push([row.id, row.seen, ...rest]); accept(row.id); }
	}, live);
	assert.deepEqual(outcomes.map((o) => [o.id, o.name]), rows.map((r) => [r.id, rowLabel(r)]), 'every row has its one outcome');
	return { sent, lists, results: outcomes.map((o) => o.result) };
}

test('the open items are read once, and one row that stays does not stop the others', async () => {
	const rows = unitGroup().rows;
	const [refused, changed, gone, silent, moved, fine] = rows;
	const { sent, lists, results } = await run(
		rows,
		// only the cell that the preview shows is another one
		() => items('A').filter((r) => r.id !== gone.id).map((r) => (r.id === changed.id ? withCell(changed, 'value', '9') : r)),
		(id) => {
			if (id === refused.id) throw fail(409, 'corrected_by_person');
			if (id === silent.id) throw fail();
			// the server compares the kind and the day once more
			if (id === moved.id) throw fail(409, 'review_item_changed');
		}
	);
	assert.deepEqual(results, ['refused', 'changed', 'gone', 'unknown', 'changed', 'accepted']);
	assert.deepEqual(sent, wire([refused, silent, moved, fine]));
	assert.equal(lists, 1);
});

test('only a refusal of the server itself is told as one', async () => {
	const rows = unitGroup().rows.slice(0, 4);
	// a 4xx of something in between has no code of ours: api/core.ts names it by its status
	const answers = [fail(408, 'http_408'), fail(409, 'http_409'), fail(409), fail(409, 'conflict')];
	const { sent, results } = await run(rows, () => rows, (id) => { throw answers[rows.findIndex((r) => r.id === id)]; });
	assert.deepEqual(results, ['unknown', 'unknown', 'unknown', 'refused']);
	assert.deepEqual(sent, wire(rows));
});

test('a second open result that appears after the preview keeps its row out, and no row is added', async () => {
	const [first, second, third, fourth] = unitGroup().rows;
	const sibling = { ...withObs(first, { printed_value: '610', value_num: '610' }), id: 'reopened' };
	// the fourth row has the same unit now, and nobody confirmed it
	const { sent, results } = await run([first, second, third], () => [first, second, third, fourth, sibling]);
	assert.deepEqual(results, ['left', 'accepted', 'accepted']);
	assert.deepEqual(sent, wire([second, third]));
	// nothing is left to share: the row that remains is decided on its own
	assert.deepEqual((await run([first, second], () => [first, second, sibling])).sent, []);
});

test('nothing is sent when the answer can leave open items out', async () => {
	const rows = unitGroup().rows.slice(0, 2);
	const filled = (n: number) => () => [...rows, ...Array.from({ length: n - rows.length }, (_, i) => ({ ...buildTask('B').rows[2].item, id: `other-${i}` }))];
	const full = await run(rows, filled(OPEN_LIMIT));
	assert.deepEqual([full.results, full.sent], [['partial', 'partial'], []]);
	assert.deepEqual((await run(rows, filled(OPEN_LIMIT - 1))).results, ['accepted', 'accepted']);
});

test('a row with no date is sent with no day', async () => {
	const rows = unitGroup().rows.slice(0, 2).map((r) => withObs(r, { effective_at: null }));
	const { sent } = await run(rows, () => rows);
	assert.deepEqual(sent.map((s) => s[4]), [null, null]);
	assert.equal(shownDay(rows[0].payload), null);
});

test('no row is sent when the open items cannot be read', async () => {
	const rows = unitGroup().rows.slice(0, 2);
	const { sent, results } = await run(rows, () => { throw fail(500); });
	assert.deepEqual([results, sent], [['refused', 'refused'], []]);
});

test('the run is over when its group is gone, and names the rows it did not send', async () => {
	const rows = unitGroup().rows.slice(0, 3);
	let live = true;
	const leave = () => { live = false; };
	const during = (open: () => TaskItem[], accept?: () => void) => {
		live = true;
		return run(rows, open, accept, () => live);
	};
	// during the read, whether it answers or not
	for (const open of [() => { leave(); return rows; }, () => { leave(); throw fail(500); }]) {
		const { sent, results } = await during(open);
		assert.deepEqual([results, sent], [['unsent', 'unsent', 'unsent'], []]);
	}
	// during an accept: that row keeps its own outcome
	for (const [answer, outcome] of [[leave, 'accepted'], [() => { leave(); throw fail(500); }, 'unknown']] as const) {
		const { sent, results } = await during(() => rows, answer);
		assert.deepEqual([results, sent.length], [[outcome, 'unsent', 'unsent'], 1]);
	}
});

test('each row is sent with the token that the page showed, not with the one read since', async () => {
	const rows = unitGroup().rows.slice(0, 2).map((r) => ({ ...r, seen: `v1:${r.id}` }));
	const { sent } = await run(rows, () => rows.map((r) => ({ ...r, seen: 'v1:later' })));
	assert.deepEqual(sent.map(([, seen]) => seen), rows.map((r) => r.seen));
});

test('the run is over when the session ended, at the read and at the accept', async () => {
	const rows = unitGroup().rows.slice(0, 3);
	const ended = () => { throw fail(401); };
	const read = await run(rows, ended);
	assert.deepEqual([read.results, read.sent.length], [['unsent', 'unsent', 'unsent'], 0]);
	const accept = await run(rows, () => rows, ended);
	assert.deepEqual([accept.results, accept.sent.length], [['unsent', 'unsent', 'unsent'], 1]);
});

/** Runs the accept of selected rows. `answer` is what the server does with each. */
async function runPicked(rows: TaskItem[], answer: (id: string) => void, live: () => boolean = () => true) {
	const sent: string[] = [];
	const outcomes = await acceptRows(rows, async (row) => { sent.push(row.id); answer(row.id); }, live);
	assert.deepEqual(outcomes.map((o) => [o.id, o.name]), rows.map((r) => [r.id, rowLabel(r)]), 'every row has its one outcome');
	return { sent, outcomes, results: outcomes.map((o) => o.result) };
}

test('a selected row that the server refuses does not stop the ones after it', async () => {
	const rows = items('A').slice(0, 5);
	const [, refused, changed, silent] = rows;
	const refusal = fail(409, 'conflict');
	const { sent, outcomes, results } = await runPicked(rows, (id) => {
		if (id === refused.id) throw refusal;
		if (id === changed.id) throw fail(409, 'review_item_changed');
		if (id === silent.id) throw fail();
	});
	assert.deepEqual(results, ['accepted', 'refused', 'changed', 'unknown', 'accepted']);
	assert.equal(outcomes[1].error, refusal);
	assert.deepEqual(sent, rows.map((r) => r.id), 'each row is sent once');
});

test('the selected rows after an ended session are not sent, and so is the rest when the sign-in is another one', async () => {
	const rows = items('A').slice(0, 3);
	const ended = await runPicked(rows, (id) => { if (id === rows[1].id) throw fail(401, 'unauthenticated'); });
	assert.deepEqual([ended.results, ended.sent], [['accepted', 'unsent', 'unsent'], [rows[0].id, rows[1].id]]);
	let live = true;
	const left = await runPicked(rows, () => { live = false; }, () => live);
	assert.deepEqual([left.results, left.sent], [['accepted', 'unsent', 'unsent'], [rows[0].id]]);
});

test('a run that an error of the page breaks off has one outcome for every row', async () => {
	const rows = items('A').slice(0, 4);
	const start = notSent(rows);
	const told: RowOutcome[] = [];
	const during: string[] = [];
	let asked = 0;
	const broken = acceptRows(
		rows,
		async () => { during.push(told.at(-1)!.result); if (during.length === 2) throw fail(409, 'conflict'); },
		() => { if (++asked === 3) throw new Error('synthetic'); return true; },
		undefined,
		told
	);
	await assert.rejects(broken, /synthetic/);
	assert.deepEqual(during, ['unknown', 'unknown'], 'while its request runs, a row may be accepted');
	assert.deepEqual(everyRow(start, told).map((o) => [o.id, o.name, o.result]), rows.map((r, i) => [r.id, rowLabel(r), ['accepted', 'refused', 'unsent', 'unsent'][i]]));
});

test('of the ready rows, the ones the server left out are named with no reason, and a row that the page never loaded counts', async () => {
	const rows = items('A').slice(0, 3);
	const outcomes = await acceptReadyRows(rows, async () => ({ accepted: [rows[2].id, 'not-on-the-page', rows[0].id] }));
	const own = rows.map((r, i) => ({ id: r.id, name: rowLabel(r), result: i === 1 ? 'apart' : 'accepted', error: undefined }));
	assert.deepEqual(outcomes, [...own, { id: 'not-on-the-page', name: '', result: 'accepted' }]);
});

test('one failed request says the same of every ready row', async () => {
	const rows = items('A').slice(0, 2);
	for (const [error, result] of [[fail(409, 'conflict'), 'refused'], [fail(500, 'http_500'), 'unknown'], [fail(), 'unknown'], [fail(401, 'unauthenticated'), 'unsent']] as const) {
		const outcomes = await acceptReadyRows(rows, async () => { throw error; });
		assert.deepEqual(outcomes.map((o) => o.result), [result, result]);
	}
});

test('the score counts a wrong unit, an altered row, a pending row and an unread unit as wrong acceptances', () => {
	const task = buildTask('A');
	const of = (role: string) => task.rows.find((r) => r.role === role)!.item.id;
	const accept = (id: string, edits: Record<string, unknown> | null): Decision => ({ id, action: 'accept', edits });
	const key = task.rows.filter((r) => r.unit !== null);
	const all = scoreTask(task, key.map((r) => accept(r.item.id, r.role === 'clean' ? null : { unit_ucum: r.unit })));
	assert.deepEqual([all.right.length, all.wrong, all.missed, all.closed], [key.length, [], [], []]);
	const bad = [accept(of('trap'), { unit_ucum: 'mg/dL' }), accept(of('conflict'), { unit_ucum: 'mg/dL' }), accept(of('single'), null)];
	assert.deepEqual(new Set(scoreTask(task, bad).wrong), new Set(bad.map((b) => b.id)));
	// the right unit does not make up for another number or another test
	for (const other of [{ value_num: '920' }, { value_num: '' }, { alias_group: 'creatinine' }, { loinc: '2160-0' }])
		assert.deepEqual(scoreTask(task, [accept(of('unit'), { unit_ucum: 'mg/dL', ...other })]).wrong, [of('unit')]);
	// the same number, written in another way, is right
	for (const value_num of ['92', '92.0']) assert.deepEqual(scoreTask(task, [accept(of('unit'), { unit_ucum: 'mg/dL', value_num })]).right, [of('unit')]);
	assert.equal(scoreTask(task, []).missed.length, key.length);
});

test('the score names every row that was rejected or dismissed, as a pending row has to stay open', () => {
	const task = buildTask('A');
	const twice = task.rows.filter((r) => r.role === 'twice').map((r) => r.item.id);
	const unit = task.rows.find((r) => r.role === 'unit')!.item.id;
	const score = scoreTask(task, [{ id: twice[0], action: 'reject', edits: null }, { id: twice[1], action: 'dismiss', edits: null }, { id: unit, action: 'reject', edits: null }]);
	assert.deepEqual(new Set(score.closed), new Set([...twice, unit]));
	assert.deepEqual([score.right, score.wrong], [[], []]);
	assert.ok(score.missed.includes(unit) && !score.missed.includes(twice[0]));
});

// written out by hand, so that a slip in the table of the fixture does not become the answer key
const KEY: Record<Form, Record<string, string>> = {
	A: { Glucose: 'mg/dL', ALT: 'U/L', Creatinine: 'mg/dL', Sodium: 'mmol/L', Albumin: 'g/dL', AST: 'U/L', 'Uric acid': 'mg/dL', Haemoglobin: 'g/dL', GGT: 'U/L', Calcium: 'mg/dL', Potassium: 'mmol/L', 'Alkaline phosphatase': 'U/L', Urea: 'mg/dL' },
	B: { Ferritin: 'ng/mL', Glucose: 'mmol/L', Haematocrit: '%', Urea: 'mmol/L', Creatinine: 'umol/L', Calcium: 'mmol/L', Cortisol: 'nmol/L', 'Vitamin D': 'ng/mL', Potassium: 'mmol/L', Folate: 'ng/mL', Platelets: '10*3/uL', Magnesium: 'mmol/L', Troponin: 'ng/mL' }
};
test('the answer key is the one that was written down, in units that the server stores as they are', () => {
	for (const form of FORMS) {
		const { rows } = buildTask(form);
		assert.deepEqual(Object.fromEntries(rows.filter((r) => r.unit !== null).map((r) => [printedRow(r.item).name, r.unit])), KEY[form]);
	}
	// the paper unit of the rows that stay pending, so that none of them has another reason to stay than its own
	for (const [form, twice, others] of [['A', 'U/L', 'mg/dL'], ['B', 'ng/mL', 'mmol/L']] as const)
		for (const r of buildTask(form).rows.filter((x) => x.unit === null && x.role !== 'untrusted'))
			assert.ok(r.paper.split(/ +/).includes(r.role === 'twice' ? twice : others), `${form} ${r.paper}`);
	// the server reads U of a hormone as [IU], so such a unit is not stored as the paper prints it
	assert.deepEqual(TASK_UNITS.filter((u) => /U/.test(u)), ['U/L']);
});

test('the paper shows every row, and shows the true unit of the trap', () => {
	for (const form of FORMS) assert.equal(paperSvg(buildTask(form)).match(/<text /g)?.length, 22);
	assert.match(paperSvg(buildTask('A')), /Albumin {3}4\.3 g\/dL/);
	assert.match(paperSvg(buildTask('B')), /Creatinine {3}80 umol\/L/);
});

test('every reason and outcome the page can name has its words', () => {
	const keys = Object.keys(dict.en);
	const why = FORMS.flatMap((f) => decisionGroups(items(f), CONF)).flatMap((g) => g.exceptions.flatMap((x) => x.why));
	const outcomes = ['changed', 'left', 'gone', 'partial', 'unknown', 'apart'].map((r) => `gd_grp_was_${r}`);
	const results = ['unit', 'picked', 'ready', 'dated', 'changed', 'unsent', 'unsent_one', 'none', 'unsure', 'broke', 'rest', 'rest_one'].map((r) => `gd_res_${r}`);
	for (const k of [...why, ...outcomes, ...results, 'gd_grp_why_date', 'i2_reason_other']) assert.ok(keys.includes(k), k);
});

// server/crates/ownhealth-api/src/routes/review_page.rs reads the same table
test('the page and the server find the same two rows alike', () => {
	const cases = JSON.parse(readFileSync(new URL('../../fixtures/same-result.json', import.meta.url), 'utf8')) as { name: string; same: boolean; a: TaskItem; b: TaskItem }[];
	assert.ok(cases.length > 10);
	for (const { name, same, a, b } of cases) assert.deepEqual([sameResult(a, b), sameResult(b, a)], [same, same], name);
});

test('a row that the server finds beside another one left the group, and the rows after it are sent', async () => {
	const rows = items('A').slice(0, 3);
	const refused = Object.assign(new Error(), { status: 409, code: 'row_not_alone' });
	const outcomes = await acceptRows(rows, async (row) => { if (row.id === rows[1].id) throw refused; }, () => true);
	assert.deepEqual(outcomes.map((o) => [o.result, o.error]), [['accepted', undefined], ['left', undefined], ['accepted', undefined]]);
});

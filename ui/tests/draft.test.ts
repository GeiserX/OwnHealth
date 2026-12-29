// A decision on a review row whose request broke off: what the page says about it, when it is dropped, and
// that nothing is sent without a click. Synthetic data only.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import type { Me, ReviewItem } from '../src/lib/api/types.ts';
import { changes, draftKeeper, interrupted, judge, keptFor, mayReview, runs, seenOf, type Draft, type Slot, type Who } from '../src/lib/logic/draft.ts';

class HttpError extends Error {
	status: number;
	code: string;
	constructor(status: number, code = 'http_' + status) {
		super(code);
		this.status = status;
		this.code = code;
	}
}
const ALEX: Who = { user: 'u-alex', profile: 'p-alex' };
const me = (user = 'u-alex', role = 'owner', profile = 'p-alex') => ({ user: { id: user }, profiles: [{ id: profile, role }] }) as unknown as Me;
const row = (over: Partial<ReviewItem> = {}, seen: Record<string, unknown> = {}) =>
	({
		id: 'i1', kind: 'candidate_row', profile_id: 'p-alex', status: 'open', reasons: [], document_id: 'd1', decided_by: null,
		payload: { page_no: 1, checks: [], observation: { printed_name: 'Synthetic glucose', printed_value: '92', printed_unit: 'mg/dL', value_num: '92', unit_ucum: 'mg/dL', effective_at: '2025-11-03T00:00:00+00:00', ...seen } },
		...over
	}) as unknown as ReviewItem;
const DAY = '2025-11-03';
/** The same row as a value that replaces a stored result of its day. */
const amended = (over: Record<string, unknown> = {}) => {
	const r = row({ kind: 'amended_report' });
	Object.assign(r.payload, { old_observation_id: 'o1', old_printed_value: '88', old_printed_unit: 'mg/dL', old_effective_date: DAY, ...over });
	return r;
};
const saved = { status: 'accepted', decided_by: 'u-alex' } as const;

/** A keeper on fakes. `accept` runs what the test puts in `answers`, in order. */
function setup() {
	const s: Slot = { held: [] };
	const t = {
		s, who: ALEX as Who | null, rights: me() as Me | null, answers: [] as (() => Promise<unknown>)[], sent: [] as unknown[],
		me: async () => me(), item: async () => row(), others: 0
	};
	const k = draftKeeper(s, {
		who: () => t.who,
		rights: () => t.rights,
		accept: (item, edits, saw, day) => {
			t.sent.push([item.id, item.seen, edits, saw, day]);
			return t.answers.shift()!();
		},
		me: () => t.me(),
		item: () => t.item(),
		otherUser: () => void t.others++
	});
	return Object.assign(t, { k, draft: () => s.held[0] as Draft, look: () => k.look(s.held[0].n) });
}
const lost = () => Promise.reject(new TypeError('Failed to fetch'));
const ok = async () => ({});
const state = (s: Slot) => s.held[0]?.state;
const CHANGED = () => Promise.reject(new HttpError(409, 'review_item_changed'));
/** A decision that broke off. */
async function broken(edits: Record<string, unknown> | undefined = { value_num: '94' }, error: () => Promise<unknown> = lost) {
	const t = setup();
	t.answers.push(error);
	assert.equal(await t.k.send(row(), edits), false);
	return t;
}

test('no answer, a 5xx, an ended session and a 4xx without a code leave the result open; a coded 4xx does not', () => {
	for (const e of [new TypeError('Failed to fetch'), new SyntaxError('cut'), new HttpError(500), new HttpError(503, 'keys_unavailable'), new HttpError(504), new HttpError(401, 'unauthenticated'), new HttpError(408)])
		assert.equal(interrupted(e), true, String(e));
	for (const e of [new HttpError(409, 'conflict'), new HttpError(422, 'invalid'), new HttpError(403, 'forbidden'), new HttpError(404, 'not_found')])
		assert.equal(interrupted(e), false, String(e));
});

test('a clear refusal keeps no draft and is thrown to the row, as before', async () => {
	const refusal = new HttpError(422, 'invalid');
	const t = setup();
	t.answers.push(() => Promise.reject(refusal));
	await assert.rejects(t.k.send(row(), { value_num: 'x' }), (e) => e === refusal);
	assert.deepEqual(t.s.held, []);
});

test('a decision that went through leaves no draft', async () => {
	const t = setup();
	t.answers.push(ok);
	assert.equal(await t.k.send(row()), true);
	assert.deepEqual(t.s.held, []);
});

test('a request that broke off is looked up, and is never sent again by itself', async () => {
	const t = await broken();
	assert.equal(state(t.s), 'check');
	assert.equal(await t.look(), true);
	assert.equal(state(t.s), 'open');
	assert.equal(t.sent.length, 1);
	assert.deepEqual(t.draft().edits, { value_num: '94' });
});

test('a row found accepted by the same account keeps the correction to compare', async () => {
	const t = await broken();
	t.item = async () => row(saved);
	await t.look();
	assert.equal(state(t.s), 'accepted');
	assert.deepEqual(t.draft().edits, { value_num: '94' });
	t.k.close(t.draft().n);
	assert.deepEqual(t.s.held, []);
});

test('a row somebody else decided, or that was rejected, is not called accepted', async () => {
	for (const over of [{ status: 'accepted', decided_by: 'u-sam' }, { status: 'rejected', decided_by: 'u-alex' }] as Partial<ReviewItem>[]) {
		const t = await broken();
		t.item = async () => row(over);
		await t.look();
		assert.equal(state(t.s), 'decided');
	}
});

test('each accept names the kind and the day on screen, also for a changed value', async () => {
	const t = setup();
	t.answers.push(ok, ok);
	await t.k.send(row({}, { effective_at: '2025-03-11T00:00:00+00:00' }), { value_num: '94' });
	await t.k.send(amended());
	assert.deepEqual(t.sent, [['i1', undefined, { value_num: '94' }, 'candidate_row', '2025-03-11'], ['i1', undefined, undefined, 'amended_report', DAY]]);
	// a row without a day says so
	t.answers.push(ok);
	await t.k.send(row({}, { effective_at: null }));
	assert.deepEqual(t.sent[2], ['i1', undefined, undefined, 'candidate_row', null]);
});

test('each accept sends the token of the card that the person decided on', async () => {
	const t = setup();
	t.answers.push(ok);
	await t.k.send(row({ seen: 'v1:a' }));
	assert.deepEqual(t.sent, [['i1', 'v1:a', undefined, 'candidate_row', DAY]]);
	// a form opened on another card than the one the list has now: nothing is sent, and the panel looks first
	t.item = async () => row({ seen: 'v1:b' });
	assert.equal(await t.k.send(row({ seen: 'v1:b' }), { value_num: '94' }, seenOf(row({ seen: 'v1:a' }))), false);
	assert.equal(t.sent.length, 1);
	await t.look();
	assert.equal(state(t.s), 'changed');
});

test('a token that changed alone is said in general, and beside a changed field it adds nothing', () => {
	const before = seenOf(row({ seen: 'v1:a' }));
	assert.deepEqual(changes(before, seenOf(row({ seen: 'v1:b' }))), { lines: [], other: true });
	const value = { printed_value: '95', value_num: '95' };
	assert.deepEqual(changes(before, seenOf(row({ seen: 'v1:b' }, value))), { lines: [{ key: 'i2_value', before: '92', after: '95' }], other: false });
	assert.equal(changes(before, seenOf(row({ seen: 'v1:a' }))).other, false);
});

test('a first send refused because the row is another one keeps the correction and says what the row is now', async () => {
	const t = await broken({ value_num: '94' }, CHANGED);
	t.item = async () => amended();
	await t.look();
	const d = t.draft();
	assert.equal(d.state, 'changed');
	assert.equal(d.now?.kind, 'amended_report');
	assert.deepEqual(d.edits, { value_num: '94' });
	assert.equal((d.refused as HttpError).code, 'review_item_changed');
	assert.equal(t.sent.length, 1);
});

test('the decision on the row ends its draft and no other one', async () => {
	for (const end of ['send', 'settle'] as const) {
		const t = await broken();
		await t.look();
		t.answers.push(lost, ok);
		await t.k.send(row({ id: 'i2' }), { value_num: '95' });
		if (end === 'send') assert.equal(await t.k.send(row(), { value_num: '94' }), true);
		else t.k.settle('i1');
		assert.deepEqual(t.s.held.map((h) => (h as Draft).id), ['i2'], end);
	}
});

test('a second interruption on the row leaves one draft, with the later correction', async () => {
	const t = await broken();
	await t.look();
	t.answers.push(lost);
	await t.k.send(row(), { value_num: '95' });
	assert.equal(t.s.held.length, 1);
	assert.deepEqual(t.draft().edits, { value_num: '95' });
});

test('a refusal because the first request arrived late has the row looked up again', async () => {
	const t = await broken();
	await t.look();
	t.answers.push(() => Promise.reject(new HttpError(409, 'conflict')));
	await assert.rejects(t.k.send(row(), { value_num: '94' }));
	assert.equal(state(t.s), 'check');
	t.item = async () => row(saved);
	await t.look();
	assert.equal(state(t.s), 'accepted');
});

test('other rows wait only while a request or a look runs', async () => {
	const t = await broken();
	assert.equal(runs(t.draft()), true);
	const looking = t.look();
	assert.equal(runs(t.draft()), true);
	await looking;
	assert.equal(runs(t.draft()), false);
	t.me = lost;
	t.k.recheck();
	await t.look();
	assert.equal(state(t.s), 'unknown');
	assert.equal(runs(t.draft()), false);
});

test('an item the person may no longer see: only that, with no name and no edit', async () => {
	const cases: ((t: Awaited<ReturnType<typeof broken>>) => void)[] = [
		(t) => (t.item = () => Promise.reject(new HttpError(404, 'not_found'))),
		(t) => (t.item = () => Promise.reject(new HttpError(403, 'forbidden'))),
		(t) => (t.item = async () => row({ profile_id: 'p-sam' })),
		(t) => (t.me = async () => me('u-alex', 'viewer')),
		(t) => (t.me = async () => me('u-alex', 'owner', 'p-sam'))
	];
	for (const [n, change] of cases.entries()) {
		const t = await broken();
		change(t);
		await t.look();
		assert.equal(state(t.s), 'gone', `case ${n}`);
		assert.doesNotMatch(JSON.stringify(t.s.held), /glucose|94/, `case ${n}`);
	}
});

test('a session that ended during the look waits for the sign-in', async () => {
	const t = await broken();
	t.item = () => Promise.reject(new HttpError(401, 'unauthenticated'));
	await t.look();
	assert.equal(state(t.s), 'check');
});

test('the same person after a sign-in keeps the draft; anybody else drops it', async () => {
	const t = await broken(undefined, () => Promise.reject(new HttpError(401, 'unauthenticated')));
	assert.equal(t.k.signedIn(me()), true);
	assert.equal(state(t.s), 'check');
	assert.equal(t.k.signedIn(me('u-sam')), false);
	assert.deepEqual(t.s.held, []);
});

test('a late answer changes nothing after a sign-in', async () => {
	for (const late of [ok, lost, CHANGED, () => Promise.reject(new HttpError(409, 'conflict'))]) {
		const t = setup();
		let answer!: () => void;
		t.answers.push(() => new Promise<void>((resolve) => (answer = resolve)).then(late));
		const sending = t.k.send(row(), { value_num: '94' });
		assert.equal(t.k.signedIn(me('u-alex', 'viewer')), true);
		const held = t.s.held;
		assert.equal(state(t.s), 'gone');
		assert.doesNotMatch(JSON.stringify(held), /glucose|94/);
		answer();
		assert.equal(await sending, false);
		assert.deepEqual(t.s.held, held);
	}
});

test('what a look found ends with a sign-in and with leaving the page, and a message was read then', async () => {
	for (const pass of ['signedIn', 'leave'] as const) {
		const t = await broken();
		await t.look();
		if (pass === 'signedIn') assert.equal(t.k.signedIn(me()), true);
		else t.k.leave();
		assert.equal(state(t.s), 'check', pass);
		t.item = async () => row({ status: 'rejected', decided_by: 'u-sam' });
		await t.look();
		assert.equal(state(t.s), 'decided');
		// a change of the rows leaves a message on screen
		t.k.recheck();
		assert.equal(state(t.s), 'decided');
		t.k.leave();
		assert.deepEqual(t.s.held, []);
	}
});

test('a look from before a return to the page changes nothing', async () => {
	const t = await broken();
	let answer!: (m: Me) => void;
	t.me = () => new Promise((resolve) => (answer = resolve));
	const first = t.look();
	t.k.leave();
	t.me = async () => me();
	assert.equal(await t.look(), true);
	answer(me('u-sam'));
	assert.equal(await first, false);
	assert.equal(state(t.s), 'open');
	assert.equal(t.others, 0);
});

test('a look that finds somebody else signed in drops the draft and starts a new page', async () => {
	const t = await broken();
	t.me = async () => me('u-sam');
	t.item = () => assert.fail('the item is not read for somebody else');
	await t.look();
	assert.deepEqual(t.s.held, []);
	assert.equal(t.others, 1);
});

test('the draft goes away with another user, another profile, no user, and on sign-out', async () => {
	const t = await broken();
	const held = t.s.held;
	assert.deepEqual(keptFor(held, ALEX, me()), held);
	for (const who of [{ ...ALEX, user: 'u-sam' }, { ...ALEX, profile: 'p-lucia' }, null]) assert.deepEqual(keptFor(held, who, me()), []);
	t.k.drop();
	assert.deepEqual(t.s.held, []);
});

test('a role that no longer decides on the rows leaves of a draft only the message without a name', async () => {
	for (const now of [me('u-alex', 'viewer'), me('u-alex', 'emergency'), me('u-alex', 'owner', 'p-lucia')]) {
		const t = await broken();
		await t.look();
		t.rights = me('u-alex', 'caregiver');
		t.k.keep();
		assert.equal(state(t.s), 'open', 'another role that decides keeps it');
		t.rights = now;
		assert.deepEqual(keptFor(t.s.held, ALEX, now).map((h) => [h.state, h.name]), [['gone', '']], 'also before it is dropped');
		t.k.keep();
		const kept = t.s.held;
		t.k.keep();
		assert.equal(t.s.held, kept, 'a second time changes nothing');
		assert.doesNotMatch(JSON.stringify(kept), /94|glucose|p-alex/);
		t.rights = me();
		assert.equal(state(t.s), 'gone', 'it does not come back with the role');
		t.k.close(kept[0].n);
		assert.deepEqual(t.s.held, []);
	}
});

test('a role that goes while a request runs leaves it alone until its answer, and then no name', async () => {
	for (const late of [lost, ok]) {
		const t = setup();
		let answer!: () => void;
		t.answers.push(() => new Promise<void>((resolve) => (answer = resolve)).then(late));
		const sending = t.k.send(row(), { value_num: '94' });
		t.k.leave();
		t.rights = me('u-alex', 'viewer');
		t.k.keep();
		assert.equal(state(t.s), 'sending');
		answer();
		await sending;
		t.k.keep();
		assert.deepEqual(t.s.held.map((h) => [h.state, h.name]), [['gone', '']]);
	}
});

test('a late failure never brings a draft back, also after a return to the first profile', async () => {
	for (const other of [{ ...ALEX, profile: 'p-lucia' }, { ...ALEX, user: 'u-sam' }]) {
		const t = setup();
		let fail!: (e: unknown) => void;
		t.answers.push(() => new Promise((_, reject) => (fail = reject)));
		const sending = t.k.send(row(), { value_num: '94' });
		t.who = other;
		t.k.keep();
		t.who = ALEX;
		fail(new TypeError('Failed to fetch'));
		assert.equal(await sending, false);
		assert.deepEqual(t.s.held, []);
	}
});

test('a late look never brings a draft back, and a late success is not told to another profile', async () => {
	const t = await broken();
	let answer!: (i: ReviewItem) => void;
	t.item = () => new Promise((resolve) => (answer = resolve));
	const looking = t.look();
	await new Promise((r) => setImmediate(r));
	t.who = { ...ALEX, profile: 'p-lucia' };
	t.k.keep();
	t.who = ALEX;
	answer(row());
	await looking;
	assert.deepEqual(t.s.held, []);

	const u = setup();
	u.answers.push(async () => {
		u.who = { ...ALEX, profile: 'p-lucia' };
	});
	assert.equal(await u.k.send(row()), false);
});

test('two clicks on a row are one decision', async () => {
	const t = setup();
	t.answers.push(ok, ok);
	assert.deepEqual(await Promise.all([t.k.send(row(), { value_num: '94' }), t.k.send(row(), { value_num: '94' })]), [true, false]);
	assert.equal(t.sent.length, 1);
});

test('a form over a row that is another one by now sends nothing and shows the change', async () => {
	const t = setup();
	const moved = row({}, { effective_at: '2025-03-11T00:00:00+00:00' });
	assert.equal(await t.k.send(moved, { value_num: '94' }, seenOf(row())), false);
	assert.deepEqual(t.sent, []);
	assert.equal(state(t.s), 'check');
	t.item = async () => moved;
	await t.look();
	assert.equal(state(t.s), 'changed');
	assert.deepEqual(changes(t.draft().seen, t.draft().now!).lines, [{ key: 'i2_date', before: DAY, after: '2025-03-11' }]);
	assert.deepEqual(t.draft().edits, { value_num: '94' });
	// the same row as when the form opened is sent
	t.answers.push(ok);
	assert.equal(await t.k.send(moved, { value_num: '94' }, seenOf(moved)), true);
	assert.equal(t.sent.length, 1);
});

test('the way to the row stands only for a draft that is held, over the row the panel described', async () => {
	const t = await broken();
	await t.look();
	const offered = t.draft();
	assert.equal(await t.k.stands(offered, row()), true);
	const moved = row({}, { effective_at: '2025-03-11T00:00:00+00:00' });
	assert.equal(await t.k.stands(t.draft(), moved), false);
	assert.equal(state(t.s), 'changed');
	// said now, so the next click leads there
	assert.equal(await t.k.stands(t.draft(), moved), true);
	assert.equal(await t.k.stands(offered, moved), false);
	const last = t.draft();
	t.k.close(last.n);
	assert.equal(await t.k.stands(last, moved), false);
	assert.deepEqual(t.s.held, []);
});

test('a row the list does not hold is looked up before the panel leads to it', async () => {
	const t = await broken();
	await t.look();
	assert.equal(await t.k.stands(t.draft(), null), true);
	t.item = async () => row({ status: 'rejected', decided_by: 'u-sam' });
	assert.equal(await t.k.stands(t.draft(), null), false);
	assert.equal(state(t.s), 'decided');
});

test('an answer after the page that sent the decision was left is said by the panel', async () => {
	const conflict = new HttpError(422, 'invalid');
	for (const [late, then] of [[ok, 'saved'], [() => Promise.reject(conflict), 'check'], [lost, 'check']] as const) {
		const t = setup();
		let answer!: () => void;
		t.answers.push(() => new Promise<void>((resolve) => (answer = resolve)).then(late));
		const sending = t.k.send(row(), { value_num: '94' });
		t.k.leave();
		assert.equal(state(t.s), 'sending');
		answer();
		assert.equal(await sending, then === 'saved');
		assert.equal(state(t.s), then);
		if (then === 'saved') {
			// it is a message only, and read once
			assert.doesNotMatch(JSON.stringify(t.s.held), /94/);
			t.k.leave();
			assert.deepEqual(t.s.held, []);
		} else assert.equal(t.draft().refused, late === lost ? null : conflict);
	}
});

test('only a role that decides on rows may send', () => {
	for (const [role, may] of [['owner', true], ['guardian', true], ['caregiver', true], ['viewer', false]] as const)
		assert.equal(mayReview(me('u-alex', role), 'p-alex'), may, role);
	assert.equal(mayReview(me(), 'p-sam'), false);
});

test('what changed is said by field; the order of the keys is no change', () => {
	const before = seenOf(row());
	const same = row();
	same.payload.observation = Object.fromEntries(Object.entries(same.payload.observation as object).reverse());
	assert.equal(judge(draftOf(before), same).state, 'open');
	assert.deepEqual(changes(before, seenOf(row({}, { printed_value: '95', value_num: '95' }))), { lines: [{ key: 'i2_value', before: '92', after: '95' }], other: false });
	// the stored value alone, with the same print
	assert.deepEqual(changes(before, seenOf(row({}, { value_num: '9.2' }))), { lines: [{ key: 'i2_value', before: '92', after: '9.2' }], other: false });
	assert.deepEqual(changes(before, seenOf(row({ reasons: ['conflict'] }))), { lines: [], other: true });
});
function draftOf(seen: Draft['seen']): Draft {
	return { n: 1, who: ALEX, id: 'i1', name: '', edits: undefined, seen, now: null, refused: null, state: 'check' };
}

const src = (file: string) => readFileSync(join(import.meta.dirname, '..', 'src', file), 'utf8');

test('the draft is written nowhere but in memory', () => {
	for (const file of ['lib/logic/draft.ts', 'lib/state/draft.svelte.ts', 'lib/components/pages2/DraftRecovery.svelte', 'lib/logic/accept_results.ts', 'lib/state/accept_results.svelte.ts'])
		assert.doesNotMatch(src(file), /localStorage|sessionStorage|indexedDB|lib\/storage|history\.|console\.|goto\(|pushState|replaceState|document\.cookie/, file);
});

test('a sign-out ends the session of the page and drops the draft and the results before its request', () => {
	assert.match(src('routes/settings/+page.svelte'), /async function signOut\(\) \{\s*(?:\/\/.*\s*)?newSession\(\);\s*acceptResults\.drop\(\);\s*drafts\.drop\(\);\s*await logout\(\)/);
});

test('a stored result that was corrected meanwhile makes a changed value another one', () => {
	const card = { old_value: { printed_value: '88' }, old_corrected: false };
	const before = seenOf(amended(card));
	assert.equal(changes(before, seenOf(amended(card))).other, false);
	assert.equal(changes(before, seenOf(amended({ ...card, old_value: { printed_value: '89' } }))).other, true);
	assert.equal(changes(before, seenOf(amended({ ...card, old_corrected: true }))).other, true);
	assert.equal(changes(before, seenOf(amended({ ...card, old_fields: { method: 'Synthetic method' } }))).other, true);
});

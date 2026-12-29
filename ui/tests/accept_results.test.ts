// What the accepts of several review rows did: for whom it is kept, when it shows, and what a sign-in does with it.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import type { Me } from '../src/lib/api/types.ts';
import { resultKeeper, type Slot } from '../src/lib/logic/accept_results.ts';
import type { RowOutcome } from '../src/lib/logic/decision_groups.ts';
import type { Who } from '../src/lib/logic/draft.ts';

const ALEX: Who = { user: 'u-alex', profile: 'p-alex' };
const SAM: Who = { user: 'u-sam', profile: 'p-alex' };
const as = (role: string, user: string, ...profiles: string[]) => ({ user: { id: user }, profiles: profiles.map((id) => ({ id, role })) }) as unknown as Me;
const me = (user: string, ...profiles: string[]) => as('owner', user, ...profiles);
const outcomes = (name = 'Synthetic glucose'): RowOutcome[] => [{ id: 'i1', name, result: 'accepted' }];

function setup() {
	const slot: Slot = { runs: [], late: [] };
	// `rights`: what the server told last of this person, else the owner of both profiles
	const t = { slot, who: ALEX as Who | null, rights: null as Me | null };
	return Object.assign(t, { k: resultKeeper(slot, () => t.who, () => t.rights ?? (t.who && me(t.who.user, 'p-alex', 'p-lucia'))) });
}
/** With one result that is not closed. */
function done() {
	const t = setup();
	const id = t.k.begin('picked', 'Synthetic report', ['i1'])!;
	t.k.end(id, outcomes(), false);
	return Object.assign(t, { id });
}

test('a run shows when it ended, the newest first, until it is closed', () => {
	const t = done();
	const second = t.k.begin('ready', 'Synthetic report', ['i1'])!;
	assert.deepEqual(t.k.shown.map((r) => r.id), [t.id], 'a run that goes on shows nothing yet');
	t.k.end(second, outcomes(), false);
	assert.deepEqual(t.k.shown.map((r) => [r.id, r.kind, r.report]), [[second, 'ready', 'Synthetic report'], [t.id, 'picked', 'Synthetic report']]);
	t.k.close(second);
	t.k.close(t.id);
	assert.deepEqual([t.k.shown, t.k.waiting], [[], false]);
});

test('another profile hides a result, and the way back shows it', () => {
	const t = done();
	t.who = { ...ALEX, profile: 'p-lucia' };
	t.k.keep();
	assert.deepEqual(t.k.shown, []);
	assert.ok(t.k.waiting, 'a sign-in does not lose it');
	t.who = ALEX;
	assert.equal(t.k.shown.length, 1);
});

test('another person sees nothing of it, also before it is dropped, and it does not come back', () => {
	const t = done();
	t.who = SAM;
	assert.deepEqual([t.k.shown, t.k.waiting], [[], false]);
	t.k.keep();
	t.who = ALEX;
	assert.deepEqual(t.k.shown, []);
});

test('a sign-in of the same person keeps a result and a run that goes on', () => {
	const t = done();
	const running = t.k.begin('unit', 'Synthetic report', ['i2', 'i3'])!;
	assert.equal(t.k.signedIn(me('u-alex', 'p-alex')), true);
	t.k.end(running, outcomes('Synthetic sodium'), true);
	assert.deepEqual(t.k.shown.map((r) => r.outcomes[0].name), ['Synthetic sodium', 'Synthetic glucose']);
	assert.deepEqual(t.k.late, [['i2', 'i3']], 'a page that came back reads its lists again, and holds these rows until then');
});

test('a sign-in of somebody else, or without the profile, drops it, and a late end leaves nothing', () => {
	for (const who of [me('u-sam', 'p-alex'), me('u-alex', 'p-lucia')]) {
		const t = done();
		const running = t.k.begin('picked', 'Synthetic report', ['i1'])!;
		assert.equal(t.k.signedIn(who), false);
		t.k.end(running, outcomes(), true);
		assert.deepEqual([t.slot.runs, t.slot.late], [[], []]);
	}
});

test('a sign-out drops it, and nothing begins without a person and a profile', () => {
	const t = done();
	t.k.drop();
	assert.deepEqual(t.slot.runs, []);
	for (const who of [null, { user: 'u-alex', profile: null }]) {
		t.who = who;
		assert.equal(t.k.begin('picked', '', []), null);
	}
	assert.deepEqual(t.slot.runs, []);
});

test('the rows of a run that goes on are held for its person and profile, until it ends', () => {
	const t = done();
	assert.deepEqual(t.k.sending, [], 'an ended run holds none');
	const running = t.k.begin('unit', 'Synthetic report', ['i2', 'i3'])!;
	assert.deepEqual(t.k.sending, ['i2', 'i3']);
	for (const who of [{ ...ALEX, profile: 'p-lucia' }, SAM, null]) {
		t.who = who;
		assert.deepEqual(t.k.sending, []);
	}
	t.who = ALEX;
	assert.deepEqual(t.k.sending, ['i2', 'i3']);
	t.k.end(running, outcomes(), false);
	assert.deepEqual([t.k.sending, t.k.late], [[], []]);
});

test('a run that an error of the page cut off shows with that error, and can be closed', () => {
	const t = setup();
	const broke = new Error('synthetic');
	const id = t.k.begin('unit', 'Synthetic report', ['i1'])!;
	t.k.end(id, [{ id: 'i1', name: 'Synthetic glucose', result: 'unsent' }], false, broke);
	assert.deepEqual(t.k.shown.map((r) => [r.broke, r.outcomes[0].result]), [[broke, 'unsent']]);
	t.k.close(id);
	assert.equal(t.k.waiting, false);
});

test('a person who may no longer decide on the rows of the profile gets no result back', () => {
	for (const [role, kept] of [['owner', true], ['guardian', true], ['caregiver', true], ['viewer', false], ['emergency', false]] as const) {
		const t = done();
		assert.equal(t.k.signedIn(as(role, 'u-alex', 'p-alex')), kept, role);
		assert.equal(t.slot.runs.length, kept ? 1 : 0, role);
	}
});

test('a person who may no longer decide on the rows loses the result without a new sign-in, and a run that goes on leaves nothing', () => {
	for (const now of [as('viewer', 'u-alex', 'p-alex'), as('emergency', 'u-alex', 'p-alex'), me('u-alex', 'p-lucia')]) {
		const t = done();
		const running = t.k.begin('unit', 'Synthetic report', ['i2'])!;
		t.rights = as('caregiver', 'u-alex', 'p-alex');
		t.k.keep();
		assert.deepEqual([t.k.shown.length, t.k.sending], [1, ['i2']], 'another role that decides keeps both');
		t.rights = now;
		assert.deepEqual([t.k.shown, t.k.sending, t.k.waiting], [[], [], false]);
		t.k.keep();
		t.rights = me('u-alex', 'p-alex');
		assert.deepEqual(t.k.shown, [], 'it does not come back with the role');
		t.k.end(running, outcomes(), true);
		assert.deepEqual([t.slot.runs, t.slot.late], [[], []]);
	}
});

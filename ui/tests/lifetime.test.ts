import { test } from 'node:test';
import assert from 'node:assert/strict';
import { initialProfile, profileKey, selectionKey } from '../src/lib/logic/lifetime.ts';
import { latestRunner } from '../src/lib/logic/loader.ts';
import { draftScope } from '../src/lib/logic/draft_scope.ts';
import type { Me } from '../src/lib/api/types';

const me = { user: { id: 'user' }, household: { id: 'home' }, profiles: [
	{ id: 'relative', slug: 'shared', scopes: ['read:genome_raw'] },
	{ id: 'mine', slug: 'self', is_self: true, scopes: [] }
] } as unknown as Me;

test('39, 41 a coincident slug is never a preference for a different user or household', () => {
	assert.notEqual(selectionKey(me), selectionKey({ ...me, user: { ...me.user, id: 'other' } }));
	assert.notEqual(selectionKey(me), selectionKey({ ...me, household: { ...me.household, id: 'other' } }));
	assert.equal(initialProfile(me, 'shared')?.id, 'mine');
	assert.equal(initialProfile(me, 'relative')?.id, 'relative');
});

test('03, 16, 21, 23 profile, access revision and individual requests partition results', () => {
	const p = me.profiles[0];
	const key = profileKey(me, p, 'first');
	for (const next of [me.profiles[1], { ...p, scopes: [] }, { ...p, genome_sensitive_ui: true }, { ...p, break_glass: true }])
		assert.notEqual(profileKey(me, next, 'first'), key);
	assert.notEqual(profileKey(me, p, 'second'), key);
});

test('03, 39 invalidation retires successful and failed work without a replacement request', async () => {
	for (const fails of [false, true]) {
		const state = { data: 'old', loading: false, error: null };
		const run = latestRunner<string>(state);
		const pending = run(async () => { if (fails) throw Error('old'); return 'private'; }, 'old');
		run.reset();
		await pending;
		assert.deepEqual(state, { data: null, error: null, loading: false });
	}
});

test('33 stale viewer cannot survive switching studies and returning', () => {
	const viewer = draftScope();
	const old = viewer.open('relative', 'scan');
	viewer.open('relative', 'second');
	viewer.open('relative', 'scan');
	assert.equal(viewer.current(old), false);
});

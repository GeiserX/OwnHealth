import assert from 'node:assert/strict';
import { test } from 'node:test';
import { Window } from 'happy-dom';
import { action, changeRole, reapply } from '../src/lib/logic/people_actions.ts';

test('01, 12 a real select event retires before retry without widening or renewing a grant', async () => {
	const window = new Window();
	const select = window.document.createElement('select');
	select.innerHTML = '<option value="viewer">Viewer</option><option value="guardian">Guardian</option>';
	const expiry = '2099-06-01T00:00:00Z';
	const grant = { user_id: 'member', profile: 'person', role: 'caregiver' as const,
		categories: ['read:summary' as const, 'read:labs' as const], expires_at: expiry };
	const sent: unknown[] = [];
	let retry!: () => Promise<void>;
	select.onchange = (event) => {
		const value = (event.currentTarget as typeof select).value as 'viewer';
		retry = action(grant.profile, grant.user_id, changeRole(grant, value), async body => { sent.push(body); });
		void retry();
	};
	select.dispatchEvent(new window.Event('change'));
	select.value = 'guardian';
	grant.categories.length = 0;
	await retry();
	const expected = { ...grant, categories: ['read:summary'], role: 'viewer' };
	assert.deepEqual(sent, [expected, expected]);
	await window.happyDOM.close();
});

test('02, 06, 07, 13, 15, 23 an action owns its destination, version and arrays across async confirmation', async () => {
	const input = { claim_profile: 'person', ids: ['seen'], expected_locks: ['labs'], request_id: 'first', identity_mode: 'minimal' };
	const original = structuredClone(input);
	const commit = action('person', 'first', input, async (fields, profile, target) => ({ fields, profile, target }));
	input.claim_profile = 'other';
	input.ids.push('later');
	input.expected_locks.length = 0;
	input.identity_mode = 'full';
	input.request_id = 'second';
	assert.deepEqual(await commit(), { fields: original, profile: 'person', target: 'first' });
	assert.ok(Object.isFrozen((await commit()).fields.ids));
});

test('42 disjoint changes are kept and competing corrections stay in the review form', () => {
	const original = { name: 'Demo', birth: '1970', deceased: false };
	const proposed = { ...original, name: 'New' };
	const current = { name: 'Earlier correction', birth: '1971', deceased: true };
	assert.deepEqual(reapply(original, proposed, current), { ...current, name: 'New' });
});

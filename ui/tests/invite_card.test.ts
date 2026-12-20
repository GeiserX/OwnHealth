// The Family page's open invite card follows a rename or a removal of its own invitee, and only theirs.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { inviteCardAfter } from '../src/lib/logic/people.ts';

const card = { user_id: 'u-ana', name: 'Ana', url: 'https://oh.example/enroll?code=abc', code: 'abc', days: 7 };

test('removing the invitee of the open card closes it, so the revoked link is not offered', () => {
	assert.equal(inviteCardAfter(card, { user_id: 'u-ana', name: null }), null);
});

test('renaming the invitee of the open card shows the new name and keeps the link', () => {
	assert.deepEqual(inviteCardAfter(card, { user_id: 'u-ana', name: 'Ana María' }), { ...card, name: 'Ana María' });
});

test('a rename or a removal of another member leaves the card as it was', () => {
	assert.equal(inviteCardAfter(card, { user_id: 'u-luis', name: null }), card);
	assert.equal(inviteCardAfter(card, { user_id: 'u-luis', name: 'Luis' }), card);
});

test('with no card open, a member change opens none', () => {
	assert.equal(inviteCardAfter(null, { user_id: 'u-ana', name: 'Ana' }), null);
	assert.equal(inviteCardAfter(null, { user_id: 'u-ana', name: null }), null);
});

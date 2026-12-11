// A household link (/join?code=…) opens before its person has a login, as an invite link does: signed
// out, it shows the page itself, never the login screen, and no app around it.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { isBare, showsLogin } from '../src/lib/logic/bare.ts';

test('a household link and an invite link show their page to a signed-out visitor', () => {
	for (const path of ['/join', '/enroll']) {
		assert.equal(showsLogin(path, true), false, path);
		assert.equal(isBare(path, false), true, path);
	}
});

test('any other page asks a signed-out visitor to log in', () => {
	for (const path of ['/', '/family', '/settings', '/join/x']) assert.equal(showsLogin(path, true), true, path);
	assert.equal(isBare('/family', false), false);
	assert.equal(showsLogin('/family', false), false);
});

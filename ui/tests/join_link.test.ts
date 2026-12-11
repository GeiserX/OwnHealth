// A household link (/join#code=…) opens before its person has a login, as an invite link does: signed
// out, it shows the page itself, never the login screen, and no app around it.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { isBare, showsLogin } from '../src/lib/logic/bare.ts';
import { codeFromHash, joinLang } from '../src/lib/logic/join.ts';
import { integrityLine } from '../src/lib/logic/people.ts';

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

test('the code comes from the fragment only, never the query', () => {
	assert.equal(codeFromHash('#code=abc_DEF-123'), 'abc_DEF-123');
	assert.equal(codeFromHash('code=x%2By'), 'x+y');
	assert.equal(codeFromHash('#other=1&code=z'), 'z');
	assert.equal(codeFromHash(''), '');
	assert.equal(codeFromHash('#code='), '');
});

test("the link's language shows until the visitor picks another", () => {
	assert.equal(joinLang('de', 'en', 'en'), 'de');
	assert.equal(joinLang('de', 'en', 'fr'), 'fr');
	assert.equal(joinLang(undefined, 'en', 'en'), 'en');
});

test("a household member sees only their household's entries", () => {
	assert.deepEqual(integrityLine({ ok: true, entries: 12 }), { key: 'au_house_ok', vars: { n: '12' }, tone: 'p-ok' });
	assert.equal(integrityLine({ ok: false, entries: 12 }).key, 'au_house_broken');
	assert.equal(integrityLine({ ok: true, entries: 0 }).key, 'au_chain_empty');
});

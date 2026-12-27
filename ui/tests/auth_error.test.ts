// A failed OIDC sign-in, link or step-up (#481): the server sends the browser back with ?auth_error=<code>,
// and the app says why in the reader's language, once.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { dict } from '../src/lib/i18n/dict.ts';
import { LANGS } from '../src/lib/i18n/tables.ts';
import { authErrorKey, stepUpConfirmed, stepUpUrl, withoutAuthError } from '../src/lib/logic/auth_error.ts';

const has = (k: string) => k in dict.en;
const read = (p: string) => readFileSync(new URL(p, import.meta.url), 'utf8');

/** The literal codes the server sends back: `back(<path>, Some("oidc_…"))` in auth.rs, refusals in oidc.rs. */
function serverCodes(): string[] {
	const auth = read('../../server/crates/ownhealth-api/src/routes/auth.rs');
	const oidc = read('../../server/crates/ownhealth-auth/src/oidc.rs');
	const codes = new Set<string>();
	for (const m of auth.matchAll(/back\((?:"[^"]*"|[a-z_]+), Some\("([a-z_]+)"\)\)/g)) codes.add(m[1]);
	for (const m of oidc.matchAll(/"(oidc_[a-z_]+)"/g)) codes.add(m[1]);
	return [...codes].sort();
}

test('every code the server sends back has its own sentence in every language', () => {
	const codes = serverCodes();
	assert.ok(codes.includes('oidc_not_linked') && codes.includes('oidc_not_fresh'), codes.join(' '));
	for (const code of codes) {
		assert.equal(authErrorKey(code, has), `err_${code}`, code);
		for (const l of LANGS) assert.ok((l.table as Record<string, string>)[`err_${code}`]?.trim(), `${l.code}: err_${code}`);
	}
});

test('a provider error with no sentence of its own reads as the general failure, naming the code', () => {
	assert.equal(authErrorKey('oidc_access_denied', has), 'err_oidc_failed');
	for (const l of LANGS) assert.match((l.table as Record<string, string>).err_oidc_failed, /\{code\}/, l.code);
});

test('the code leaves the address, and nothing else does', () => {
	assert.equal(withoutAuthError(new URL('https://h/login?auth_error=oidc_not_linked')), '/login');
	assert.equal(withoutAuthError(new URL('https://h/settings?tab=keys&auth_error=oidc_already_linked#x')), '/settings?tab=keys#x');
});

test('both shells of the layout say it: the login screen and the signed-in pages', () => {
	const layout = read('../src/routes/+layout.svelte');
	assert.match(layout, /<main class="bare"[^>]*>\n\t+<AuthErrorNote \/>/);
	assert.match(layout, /<main class="view"[^>]*>\n\t+<AuthErrorNote \/>/);
	const note = read('../src/lib/components/AuthErrorNote.svelte');
	assert.match(note, /<script lang="ts" module>[\s\S]*let code = \$state<string \| null>\(null\);[\s\S]*<\/script>/);
	assert.match(note, /page\.url\.searchParams\.get\('auth_error'\)/);
	assert.match(note, /replaceState\(withoutAuthError\(page\.url\), page\.state\)/);
	assert.match(note, /role="alert"/);
});

test('an OIDC step-up names the page to come back to, and that page says it is done (#482)', () => {
	assert.equal(stepUpUrl('/api/auth/oidc/login?mode=step_up', new URL('https://h/settings?tab=tokens#keys')), '/api/auth/oidc/login?mode=step_up&return=%2Fsettings%3Ftab%3Dtokens');
	assert.equal(stepUpUrl('/api/auth/oidc/login?mode=step_up', new URL('https://h/sharing?auth_error=oidc_not_fresh')), '/api/auth/oidc/login?mode=step_up&return=%2Fsharing');
	assert.equal(withoutAuthError(new URL('https://h/settings?tab=tokens&step_up=done')), '/settings?tab=tokens');
	assert.match(read('../src/lib/components/pages2/stepup.svelte.ts'), /if \(how\.method === 'oidc' && how\.url\) location\.href = stepUpUrl\(how\.url, location\);/);
	const note = read('../src/lib/components/AuthErrorNote.svelte');
	assert.match(note, /page\.url\.searchParams\.get\('step_up'\) === 'done'/);
	assert.match(note, /\{:else if done\}\s*<div class="note" role="status"[^>]*>\s*<span>\{t\('stepup_done'\)\}<\/span>/);
	// the address only hints at it: the session must confirm a fresh step-up before the page says so
	assert.match(note, /if \(stepped && !c\) getAuthState\(\)\.then\(\(s\) => \(done = stepUpConfirmed\(true, s\)\), \(\) => \{\}\);/);
	assert.doesNotMatch(note, /done = stepped/);
	for (const l of LANGS) assert.ok((l.table as Record<string, string>).stepup_done, l.code);
});

test('?step_up=done says "done" only when the session confirms a fresh step-up', () => {
	assert.equal(stepUpConfirmed(true, { step_up_fresh: true }), true);
	// a link that carries the hint, from a session with no fresh step-up
	assert.equal(stepUpConfirmed(true, { step_up_fresh: false }), false);
	assert.equal(stepUpConfirmed(true, null), false);
	assert.equal(stepUpConfirmed(false, { step_up_fresh: true }), false);
});

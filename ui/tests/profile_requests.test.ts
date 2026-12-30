// The home page asked twice for the dashboard of the profile on screen: once for the page and once for
// that profile's household row. Both now share one request while it runs, and nothing longer.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { accessKey, sharedCalls } from '../src/lib/logic/share.ts';
import { latestRunner, type LoadState } from '../src/lib/logic/loader.ts';

/** A server that counts its calls and answers when told to. */
function server() {
	const calls: { key: string; answer: (v: string) => void; fail: (e: Error) => void }[] = [];
	const get = (key: string) => () => new Promise<string>((answer, fail) => calls.push({ key, answer, fail }));
	return { calls, get };
}
const me = { user: 'alex' };

test('two identical requests at the same time are one call, and both get its answer', async () => {
	const s = server();
	const share = sharedCalls<string>();
	const a = share([me, 'alex', 0], 'alex|en', s.get('alex|en'));
	const b = share([me, 'alex', 0], 'alex|en', s.get('alex|en'));
	assert.equal(s.calls.length, 1);
	s.calls[0].answer('now');
	assert.deepEqual(await Promise.all([a, b]), ['now', 'now']);
});

test('another profile or another language is another request', () => {
	const s = server();
	const share = sharedCalls<string>();
	for (const key of ['alex|en', 'lucia|en', 'alex|es']) share([me, 'alex', 0], key, s.get(key));
	assert.deepEqual(s.calls.map((c) => c.key), ['alex|en', 'lucia|en', 'alex|es']);
});

test('nothing is kept: after the answer, or after a failure, the next question asks the server', async () => {
	const s = server();
	const share = sharedCalls<string>();
	const first = share([me, 'alex', 0], 'k', s.get('k'));
	s.calls[0].answer('before the accept');
	await first;
	const second = share([me, 'alex', 0], 'k', s.get('k'));
	assert.equal(s.calls.length, 2);
	s.calls[1].fail(new Error('HTTP 500'));
	await assert.rejects(second);
	share([me, 'alex', 0], 'k', s.get('k'));
	assert.equal(s.calls.length, 3);
});

for (const [what, next] of [
	['a profile switch', [me, 'lucia', 0]],
	['a permission change (a new answer of GET /me)', [{ user: 'alex' }, 'alex', 0]],
	['a sign-out', [null, undefined, 0]],
	['another user', [{ user: 'sam' }, 'alex', 0]],
	['a reload the person asked for', [me, 'alex', 1]]
] as const)
	test(`${what} never joins a request that already runs`, async () => {
		const s = server();
		const share = sharedCalls<string>();
		const old = share([me, 'alex', 0], 'k', s.get('k'));
		const fresh = share(next, 'k', s.get('k'));
		assert.equal(s.calls.length, 2);
		// the old request ends while the new one runs: it must not free the place of the new one
		s.calls[0].answer('old');
		assert.equal(await old, 'old');
		assert.equal(share(next, 'k', s.get('k')), fresh);
		assert.equal(s.calls.length, 2);
		s.calls[1].answer('new');
		assert.equal(await fresh, 'new');
	});

const alex = { slug: 'alex', role: 'owner', scopes: ['read:labs', 'read:summary'] };
for (const [what, user, profile] of [
	['a profile switch', 'u1', { ...alex, slug: 'lucia' }],
	['a narrower grant', 'u1', { ...alex, scopes: ['read:summary'] }],
	['another role', 'u1', { ...alex, role: 'viewer' }],
	['emergency access', 'u1', { ...alex, break_glass: true }],
	['a change of what genome data may show', 'u1', { ...alex, genome_sensitive_ui: true }],
	['another user', 'u2', alex]
] as const)
	test(`${what} clears what is on screen at once, and the late answer is not drawn`, async () => {
		const s = server();
		const state: LoadState<string> = { data: null, error: null, loading: false };
		const run = latestRunner(state);
		const shown = run(s.get('a'), accessKey('u1', alex));
		s.calls[0].answer('shown');
		await shown;
		const late = run(s.get('b'), accessKey('u1', alex));
		const next = run(s.get('c'), accessKey(user, profile));
		assert.equal(state.data, null);
		s.calls[1].answer('late');
		await late;
		assert.equal(state.data, null);
		s.calls[2].answer('next');
		await next;
		assert.equal(state.data, 'next');
	});

test('the order of the scopes does not change the access', () => {
	assert.equal(accessKey('u1', alex), accessKey('u1', { ...alex, scopes: ['read:summary', 'read:labs'] }));
});

test('the home page has one place that requests a dashboard, and its retry asks again', () => {
	const home = readFileSync(new URL('../src/routes/+page.svelte', import.meta.url), 'utf8');
	assert.equal(home.match(/\bgetDashboard\(/g)?.length, 1);
	assert.equal(home.match(/\bdashboardOf\(slug, lang\)/g)?.length, 2);
	assert.match(home, /onretry=\{reload\}/);
});

test('an answer that arrives after the data was cleared is not drawn', async () => {
	const s = server();
	const state: LoadState<string> = { data: null, error: null, loading: false };
	const run = latestRunner(state);
	const late = run(s.get('a'), accessKey('u1', alex));
	run.clear();
	s.calls[0].answer('late');
	await late;
	assert.deepEqual(state, { data: null, error: null, loading: false });
});

test('without a profile the page clears its answers, and without a household its rows', () => {
	const home = readFileSync(new URL('../src/routes/+page.svelte', import.meta.url), 'utf8');
	assert.match(home, /if \(!slug\) \{\s*dash\.clear\(\);\s*queue\.clear\(\);\s*return;/);
	assert.match(home, /if \(!showHousehold\(list\)\) \{\s*hhRun\+\+;[^\n]*\s*hhRows = \{\};\s*return;/);
});

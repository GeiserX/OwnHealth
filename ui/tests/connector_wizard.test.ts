// The add-connection wizard (slice 19): which saved client a server uses, what the save and the launch
// send, the token facts it shows per vendor, and words in es and en for every code the save answers.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { dict } from '../src/lib/i18n/dict.ts';
import {
	bare,
	clientFor,
	defaultLabel,
	feedState,
	hitsOf,
	needsSecret,
	saveIssuer,
	scopeLine,
	serverPick,
	sharedOnce,
	tokenFacts,
	typedServer,
	type SavedClient,
	type VendorProfile
} from '../src/routes/connections/add/wizard.ts';

const vendor = (over: Partial<VendorProfile> = {}): VendorProfile => ({
	key: 'healow',
	name: 'eClinicalWorks / healow',
	kind: 'smart',
	client_type: 'confidential',
	servers: [],
	directory: true,
	registration: 'https://connect4.healow.com/',
	scopes: ['openid', 'fhirUser', 'launch/patient', 'offline_access', 'patient/Patient.rs'],
	refresh: { rotation: 'rotating', unused_expiry_days: null },
	access_token_seconds: null,
	verified_live: false,
	sources: [],
	...over
});

const saved = (over: Partial<SavedClient> = {}): SavedClient => ({
	id: 'c1',
	vendor: 'healow',
	issuer: 'https://fhir4.healow.com/fhir/r4/LABNORTE',
	client_id: 'rivera-app',
	confidential: true,
	redirect_uri: 'https://ownhealth.rivera.example/api/connectors/callback',
	created_at: '2026-11-25T10:00:00Z',
	...over
});

test('a confidential client serves only the server it was saved for', () => {
	const v = vendor();
	const c = saved();
	assert.equal(clientFor([c], v, 'https://fhir4.healow.com/fhir/r4/LABNORTE/'), c);
	assert.equal(clientFor([c], v, 'https://fhir4.healow.com/fhir/r4/OTHER'), null);
	// another vendor's client for the same address is never used
	assert.equal(clientFor([saved({ vendor: 'epic' })], v, c.issuer!), null);
	// so the save names the server, and a confidential vendor asks for the secret
	assert.equal(saveIssuer(v, ' https://fhir4.healow.com/fhir/r4/LABNORTE/ '), 'https://fhir4.healow.com/fhir/r4/LABNORTE');
	assert.equal(needsSecret(v), true);
});

test('a public client saved without a server serves every server of its vendor', () => {
	const v = vendor({ key: 'oracle', client_type: 'public' });
	const any = saved({ vendor: 'oracle', issuer: null, confidential: false });
	assert.equal(clientFor([any], v, 'https://fhir-myrecord.cerner.com/r4/tenant-a'), any);
	// one saved for a named server wins over the one for every server
	const named = saved({ id: 'c2', vendor: 'oracle', issuer: 'https://fhir-myrecord.cerner.com/r4/tenant-a', confidential: false });
	assert.equal(clientFor([any, named], v, 'https://fhir-myrecord.cerner.com/r4/tenant-a'), named);
	assert.equal(saveIssuer(v, 'https://fhir-myrecord.cerner.com/r4/tenant-a'), undefined);
	assert.equal(needsSecret(v), false);
	// a confidential vendor never falls back to a client with no server
	assert.equal(clientFor([saved({ issuer: null })], vendor(), 'https://fhir4.healow.com/fhir/r4/X'), null);
});

test('replacement recovery also explains how to add a client after deletion', () => {
	assert.match(dict.en.con_err_replace_target_changed, /deleted/i);
	assert.match(dict.en.con_err_replace_target_changed, /new client/i);
	assert.match(dict.es.con_err_replace_target_changed, /eliminado/i);
	assert.match(dict.es.con_err_replace_target_changed, /nuevo cliente/i);
});

test('replacing a public client saves the issuer of the selected client', () => {
	const v = vendor({ key: 'oracle', client_type: 'public' });
	const server = 'https://fhir-myrecord.cerner.com/r4/tenant-a';
	const global = saved({ vendor: v.key, issuer: null, confidential: false });
	const named = saved({ vendor: v.key, issuer: server, confidential: false });

	assert.equal(saveIssuer(v, server, clientFor([global, named], v, server)), server);
	assert.equal(saveIssuer(v, server, clientFor([global], v, server)), null);
	assert.equal(saveIssuer(v, server, null), undefined);
});

test('the server is searched in the directory or picked from the vendor list', () => {
	assert.equal(serverPick(vendor()), 'directory');
	assert.equal(serverPick(vendor({ directory: false, servers: ['https://api.va.gov/services/fhir/v0/r4'] })), 'list');
	const hits = [
		{ name: 'LabNorte Clinic', endpoint: 'https://a.example/r4', state: 'TX', vendor: 'healow' },
		{ name: 'LabNorte Hospital', endpoint: 'https://b.example/r4', state: 'TX', vendor: 'epic' }
	];
	assert.deepEqual(hitsOf(hits, vendor()).map((h) => h.vendor), ['healow']);
});

test('a typed server address counts once it is a web address', () => {
	assert.equal(typedServer(' https://fhir.labnorte.example/r4/ '), 'https://fhir.labnorte.example/r4');
	assert.equal(typedServer('http://127.0.0.1:9190/v3/fhir'), 'http://127.0.0.1:9190/v3/fhir');
	assert.equal(typedServer('fhir.labnorte.example'), null);
	assert.equal(typedServer('ftp://fhir.labnorte.example'), null);
	assert.equal(typedServer(''), null);
	assert.equal(bare('https://x.example///'), 'https://x.example');
});

test('a new connection is named after the facility, else the server host', () => {
	assert.equal(defaultLabel('https://fhir.labnorte.example/r4', ' LabNorte Clinic '), 'LabNorte Clinic');
	assert.equal(defaultLabel('https://fhir.labnorte.example/r4', null), 'fhir.labnorte.example');
	assert.equal(defaultLabel('not a url', ''), '');
});

test('the scopes paste as one line, and the token facts follow the profile', () => {
	assert.equal(scopeLine(vendor()), 'openid fhirUser launch/patient offline_access patient/Patient.rs');
	const va = vendor({ refresh: { rotation: 'unknown', unused_expiry_days: 42 } });
	assert.deepEqual(tokenFacts(va), [
		{ key: 'cw_rot_unknown', vars: {} },
		{ key: 'cw_unused_days', vars: { n: 42 } }
	]);
	const oracle = vendor({ refresh: { rotation: 'none', unused_expiry_days: 90 }, access_token_seconds: 570 });
	assert.deepEqual(tokenFacts(oracle).map((f) => f.key), ['cw_rot_none', 'cw_unused_days', 'cw_access_sec']);
	const minutes = vendor({ refresh: { rotation: 'single_use', unused_expiry_days: null }, access_token_seconds: 3600 });
	assert.deepEqual(tokenFacts(minutes), [
		{ key: 'cw_rot_single_use', vars: {} },
		{ key: 'cw_unused_unknown', vars: {} },
		{ key: 'cw_access_min', vars: { n: 60 } }
	]);
	// every fact the wizard can show has words in es and en
	const en = dict.en as Record<string, string>;
	const es = dict.es as Record<string, string>;
	const keys = ['none', 'rotating', 'single_use', 'unknown'].map((r) => 'cw_rot_' + r).concat(['cw_unused_days', 'cw_unused_unknown', 'cw_access_min', 'cw_access_sec']);
	assert.deepEqual(keys.filter((k) => !en[k] || !es[k] || en[k] === es[k]), []);
});

// Every code the client save answers with is read from the Rust source, so a new code without words
// here fails this test.
const routes = readFileSync(new URL('../../server/crates/ownhealth-api/src/routes/connectors.rs', import.meta.url), 'utf8');

test('every code of the client save and the wizard launch reads in es and en', () => {
	const codes = new Set([...routes.matchAll(/unfit\(\s*"([a-z_]+)"/g)].map((m) => m[1]));
	// the scan can fail: the codes the save route has today are all found
	for (const c of ['unknown_vendor', 'bad_client_id', 'bad_client_secret', 'client_secret_missing', 'client_secret_unexpected', 'issuer_required', 'bad_issuer']) {
		assert.ok(codes.has(c), `the scan missed ${c}`);
	}
	// the wizard also reads the refused replace of a client others use, and a launch at a wrong address
	for (const c of ['client_in_use', 'not_a_smart_server']) {
		assert.ok(routes.includes(`"${c}"`), `the routes no longer answer ${c}`);
		codes.add(c);
	}
	const en = dict.en as Record<string, string>;
	const es = dict.es as Record<string, string>;
	assert.deepEqual([...codes].filter((c) => !en['con_err_' + c] || !es['con_err_' + c] || en['con_err_' + c] === es['con_err_' + c]), []);
});

test('the directory search sends the vendor, and a failed first open is tried again (devices-29)', () => {
	const page = readFileSync(new URL('../src/routes/connections/add/+page.svelte', import.meta.url), 'utf8');
	const api = readFileSync(new URL('../src/lib/api/connections.ts', import.meta.url), 'utf8');
	assert.match(api, /get<BrandsFound>\("\/brands", \{ q, vendor, limit \}\)/);
	assert.match(page, /searchBrands\(q\.trim\(\), 50, asked\.key\)/);
	// opened only after the server answered (sharedOnce counts a true answer), and a search opens a
	// directory that is not open yet
	assert.match(page, /const openDirectory = sharedOnce\(async \(\) => \{\s*try \{\s*directory = \(await openBrands\(\)\)\.directory;\s*return true;/);
	assert.match(page, /if \(!\(await openDirectory\(\)\)\) return;/);
	// "no match" only from the picked vendor's own copy, once it is read
	assert.match(page, /hits && !hits\.length && feed === 'ready'/);
	assert.match(page, /const feed = \$derived\(vendor \? feedState\(directory, vendor\.key\) : 'loading'\);/);
});

// A directory as GET/POST /brands returns it: one feed per vendor file, saved one vendor at a time.
const feed = (vendor: string, entries: number, fetched_at: string | null = null, stale = false) => ({ vendor, entries, fetched_at, stale });

test("a vendor's directory search reads its own copy: another vendor's copy never makes it ready", () => {
	const firstPull = { feeds: [feed('epic', 900, '2026-01-02T03:04:05Z'), feed('healow', 0), feed('meditech', 0), feed('oracle', 0)] };
	assert.equal(feedState(firstPull, 'epic'), 'ready');
	// epic is in, healow still loading: a search for healow must not read as "no match"
	assert.equal(feedState(firstPull, 'healow'), 'loading');
	// a run ended without healow's file: it has no copy, and saying "loading" would wait for nothing
	assert.equal(feedState({ feeds: [feed('epic', 900, '2026-01-02T03:04:05Z'), feed('healow', 0, null, true)] }, 'healow'), 'none');
	// fetched but empty is no copy either
	assert.equal(feedState({ feeds: [feed('healow', 0, '2026-01-02T03:04:05Z')] }, 'healow'), 'none');
	// an old copy with entries still answers searches (the stale note says it is old)
	assert.equal(feedState({ feeds: [feed('healow', 12, '2025-01-02T03:04:05Z', true)] }, 'healow'), 'ready');
	// no directory yet: still opening; a vendor the directory does not list has nothing to wait for
	assert.equal(feedState(null, 'healow'), 'loading');
	assert.equal(feedState({ feeds: [feed('epic', 900, '2026-01-02T03:04:05Z')] }, 'healow'), 'none');
});

test('overlapping directory opens share one call, and only a failed one is tried again', async () => {
	let calls = 0;
	const answers: Array<(ok: boolean) => void> = [];
	const open = sharedOnce(() => {
		calls += 1;
		return new Promise<boolean>((resolve) => answers.push(resolve));
	});
	// two vendor picks before the first open answers: one call, one answer for both
	const first = open();
	const second = open();
	assert.equal(calls, 1);
	assert.equal(first, second);
	answers[0](false);
	assert.deepEqual(await Promise.all([first, second]), [false, false]);
	// a failed open is retried by the next caller
	const retry = open();
	assert.equal(calls, 2);
	answers[1](true);
	assert.equal(await retry, true);
	// once open, no further call
	assert.equal(await open(), true);
	assert.equal(calls, 2);
	// a call that throws is retried too
	const failing = sharedOnce(async () => {
		calls += 1;
		if (calls === 3) throw new Error('down');
		return true;
	});
	await assert.rejects(failing());
	assert.equal(await failing(), true);
	assert.equal(calls, 4);
});

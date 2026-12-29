// The Connections screen (slice 55): every connection with its status, last sync, token ends and a
// Reconnect button, and the words for every code the connector callback sends back.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { dict } from '../src/lib/i18n/dict.ts';
import { LANGS } from '../src/lib/i18n/tables.ts';
import { latestRunner, type LoadState } from '../src/lib/logic/loader.ts';
import {
	GRANT_SOON_DAYS,
	mayManageConnections,
	callbackOutcome,
	canReconnect,
	cardTitle,
	connectionState,
	connectorErrorKey,
	daysLeft,
	endedVendors,
	FIRST_PULL_EVERY,
	FIRST_PULL_TRIES,
	latestReviewTotal,
	refreshUntilFirstPull,
	renewsItself,
	rowsAfterSave,
	runWords,
	shownConnections,
	statusWord,
	wantsReconnect,
	type ConnectionRow
} from '../src/lib/logic/connections.ts';

const NOW = new Date('2026-11-22T10:00:00Z');
const inDays = (d: number) => new Date(NOW.getTime() + d * 86_400_000).toISOString();

const conn = (over: Partial<ConnectionRow> = {}): ConnectionRow => ({
	id: 'c1',
	kind: 'smart',
	label: 'Hospital LabNorte',
	profile_id: 'p-alex',
	enabled: true,
	last_run_at: inDays(-0.1),
	last_success_at: inDays(-0.1),
	last_error_at: null,
	last_error: null,
	consecutive_failures: 0,
	stale: false,
	last_run_status: 'ok',
	last_run_problems: 0,
	last_run_problem: null,
	reconsent_needed_at: null,
	grant_expires_at: inDays(90),
	access_expires_at: inDays(0.04),
	open_gaps: 0,
	server: 'https://fhir.labnorte.example/r4',
	can_manage: true,
	created_at: inDays(-30),
	poll_seconds: 86_400,
	...over
});

test('a connection the vendor no longer accepts shows the Reconnect button, and a reconnect clears it', () => {
	const flagged = conn({ reconsent_needed_at: inDays(-1) });
	assert.equal(connectionState(flagged, NOW), 'reconsent');
	assert.equal(statusWord('reconsent'), 'out');
	assert.equal(wantsReconnect('reconsent'), true);
	assert.equal(canReconnect(flagged), true);
	// the reverse path: the callback cleared reconsent_needed_at, so the row reads OK again
	const back = conn({ reconsent_needed_at: null });
	assert.equal(connectionState(back, NOW), 'ok');
	assert.equal(wantsReconnect(connectionState(back, NOW)), false);
});

test('a grant that ends soon shows before it ends, and one that ended asks for a reconnect', () => {
	assert.equal(GRANT_SOON_DAYS, 7);
	const soon = conn({ grant_expires_at: inDays(3) });
	assert.equal(connectionState(soon, NOW), 'grant_soon');
	assert.equal(statusWord('grant_soon'), 'watch');
	assert.equal(wantsReconnect('grant_soon'), true);
	assert.equal(daysLeft(soon.grant_expires_at, NOW), 3);
	// the edges: exactly seven days left is already soon, and part of a day counts as a whole day
	assert.equal(connectionState(conn({ grant_expires_at: inDays(GRANT_SOON_DAYS) }), NOW), 'grant_soon');
	assert.equal(daysLeft(inDays(2.1), NOW), 3);
	assert.equal(daysLeft(inDays(3), NOW), 3);
	assert.equal(connectionState(conn({ grant_expires_at: inDays(GRANT_SOON_DAYS + 1) }), NOW), 'ok');
	assert.equal(connectionState(conn({ grant_expires_at: inDays(-0.5) }), NOW), 'expired');
	assert.equal(statusWord('expired'), 'out');
	// no grant end known: nothing to warn about
	assert.equal(connectionState(conn({ grant_expires_at: null }), NOW), 'ok');
	// reconsent wins over a short grant
	assert.equal(connectionState(conn({ grant_expires_at: inDays(2), reconsent_needed_at: inDays(-0.1) }), NOW), 'reconsent');
});

test('a run that failed shows as Out while the grant only ends soon, and the grant still says so', async () => {
	const failed = { consecutive_failures: 1, last_run_status: 'error' as const, last_success_at: inDays(-1), last_error_at: inDays(-0.1), last_error: 'vendor_unreachable' };
	const both = conn({ ...failed, grant_expires_at: inDays(6) });
	assert.equal(connectionState(both, NOW), 'out');
	assert.equal(statusWord(connectionState(both, NOW)), 'out');
	const { grantSoon, runState } = await import('../src/lib/logic/connections.ts');
	assert.equal(grantSoon(both, NOW), true);
	// a partial run under a grant ending soon: the card names both
	const partial = conn({ last_run_status: 'partial', last_run_problems: 2, grant_expires_at: inDays(6) });
	assert.equal(connectionState(partial, NOW), 'grant_soon');
	assert.equal(runState(partial, NOW), 'partial');
	// once the runs recover, only the grant is left
	assert.equal(connectionState(conn({ grant_expires_at: inDays(6) }), NOW), 'grant_soon');
	assert.equal(grantSoon(conn({ grant_expires_at: inDays(-1) }), NOW), false);
});

test('a failed run does not take a grant that ends soon out of the sign-in count', async () => {
	const { needsReconnect } = await import('../src/lib/logic/connections.ts');
	const failed = { consecutive_failures: 1, last_run_status: 'error' as const, last_success_at: inDays(-1), last_error_at: inDays(-0.1), last_error: 'vendor_unreachable' };
	// the same grant, before and after its runs fail: it needs a new sign-in either way
	assert.equal(needsReconnect(conn({ grant_expires_at: inDays(6) }), NOW), true);
	assert.equal(needsReconnect(conn({ ...failed, grant_expires_at: inDays(6) }), NOW), true);
	assert.equal(needsReconnect(conn({ ...failed, reconsent_needed_at: inDays(-0.1) }), NOW), true);
	assert.equal(needsReconnect(conn({ ...failed, grant_expires_at: inDays(-1) }), NOW), true);
	// a failed run alone, or a grant far from its end, needs none
	assert.equal(needsReconnect(conn(failed), NOW), false);
	assert.equal(needsReconnect(conn({ ...failed, grant_expires_at: inDays(30) }), NOW), false);
	// the screen counts the rows that need a sign-in, not their shown states
	const page = readFileSync(new URL('../src/routes/connections/+page.svelte', import.meta.url), 'utf8');
	assert.match(page, /attention = \$derived\(\(rows\.data \?\? \[\]\)\.filter\(\(r\) => needsReconnect\(r, now\)\)/);
});

test('the ended-vendor text says when the other Open Wearables vendors failed too', () => {
	for (const { code, table } of LANGS) {
		assert.ok(table.con_st_ow_ended_others_failed, code);
		assert.match(table.con_st_ow_ended_others_failed, /\{vendors\}/, code);
		assert.ok(table.con_st_ow_ended_any_others_failed, code);
	}
});

test('the run states read as the five status words', () => {
	assert.equal(connectionState(conn({ enabled: false }), NOW), 'off');
	// switched off reads Off, as on the Inbox screen, never No data beside a real last sync
	assert.equal(statusWord('off'), 'off');
	assert.equal(connectionState(conn({ consecutive_failures: 2, last_run_status: 'error', last_success_at: inDays(-2), last_error_at: inDays(-0.1), last_error: 'vendor_unreachable' }), NOW), 'out');
	assert.equal(connectionState(conn({ last_run_status: 'partial', last_run_problems: 1 }), NOW), 'partial');
	assert.equal(statusWord('partial'), 'watch');
	assert.equal(connectionState(conn({ stale: true }), NOW), 'stale');
	assert.equal(connectionState(conn({ last_run_at: null, last_success_at: null, last_run_status: null }), NOW), 'nodata');
});

test('a connection made a moment ago has no data yet; one that never synced for a whole interval is stale', () => {
	// what the server sends right after the callback: no run yet, and its stale flag already set
	const fresh = { last_run_at: null, last_success_at: null, last_run_status: null, stale: true } as const;
	assert.equal(connectionState(conn({ ...fresh, created_at: inDays(-1 / 1440) }), NOW), 'nodata');
	assert.equal(statusWord(connectionState(conn({ ...fresh, created_at: inDays(-1 / 1440) }), NOW)), 'nodata');
	assert.equal(connectionState(conn({ ...fresh, created_at: inDays(-2) }), NOW), 'stale');
});

test('the access token is said to renew by itself only while the vendor still accepts the connection', () => {
	assert.equal(renewsItself('ok'), true);
	assert.equal(renewsItself('grant_soon'), true);
	for (const s of ['reconsent', 'expired', 'off'] as const) assert.equal(renewsItself(s), false, s);
});

test('the screen lists only connections of profiles the person manages, and Reconnect only where the vendor signs in', () => {
	const rows = [
		conn({ id: 'mine' }),
		conn({ id: 'viewed', can_manage: false }),
		conn({ id: 'inbox', kind: 'email' }),
		conn({ id: 'ow', kind: 'openwearables', grant_expires_at: null }),
		conn({ id: 'token', can_manage: undefined })
	];
	assert.deepEqual(
		shownConnections(rows).map((r) => r.id),
		['mine', 'ow']
	);
	assert.equal(canReconnect(conn({ kind: 'dexcom' })), true);
	assert.equal(canReconnect(conn({ kind: 'bluebutton' })), true);
	assert.equal(canReconnect(conn({ kind: 'openwearables' })), false);
	assert.equal(canReconnect(conn({ can_manage: false })), false);
});

test('the callback query becomes one outcome: connected, or a fixed error code', () => {
	assert.deepEqual(callbackOutcome(new URLSearchParams('connected=c1')), { connected: 'c1' });
	assert.deepEqual(callbackOutcome(new URLSearchParams('connector_error=denied')), { error: 'denied' });
	assert.equal(callbackOutcome(new URLSearchParams('')), null);
	// a code is one of our short words; anything else is not echoed onto the screen
	assert.deepEqual(callbackOutcome(new URLSearchParams('connector_error=<b>hi</b>')), { error: 'unknown' });
	const has = (k: string) => k in dict.en;
	assert.equal(connectorErrorKey('denied', has), 'con_err_denied');
	assert.equal(connectorErrorKey('no_such_code', has), 'con_err_unknown');
});

// Every code the server can send back to /connections, or answer a reconnect or disconnect with, is
// read from the Rust source, so a new code without words here fails this test.
const read = (p: string) => readFileSync(new URL(p, import.meta.url), 'utf8');
const routes = read('../../server/crates/ownhealth-api/src/routes/connectors.rs');
const core = read('../../server/crates/ownhealth-core/src/connector_oauth.rs');
const codes = new Set<string>();
for (const m of routes.matchAll(/back\(&?state, "([a-z_]+)"\)/g)) codes.add(m[1]);
for (const m of /fn exchange_refusal[\s\S]*?\n\}/.exec(routes)?.[0].matchAll(/"([a-z_]+)"/g) ?? []) codes.add(m[1]);
for (const m of routes.matchAll(/ApiError::new\(\s*StatusCode::\w+,\s*"([a-z_]+)"/g)) codes.add(m[1]);
for (const m of core.matchAll(/refused\(\s*"([a-z_]+)"/g)) codes.add(m[1]);

test('a sync-gap alert has a title in es and en, so Open in review lands on words', () => {
	const en = dict.en as Record<string, string>;
	const es = dict.es as Record<string, string>;
	assert.ok(en.i2_kind_source_gap && es.i2_kind_source_gap && en.i2_kind_source_gap !== es.i2_kind_source_gap);
});

test('every connector code reads in es and en', () => {
	// the gate can fail: the callback codes PR 69 fixed are all found
	for (const c of ['state_invalid', 'wrong_browser', 'denied', 'wrong_user', 'forbidden', 'client_gone', 'exchange_failed', 'grant_not_saved', 'wrong_household', 'source_changed', 'another_patient', 'reconsent_needed', 'vendor_unreachable']) {
		assert.ok(codes.has(c), `the scan missed ${c}`);
	}
	const en = dict.en as Record<string, string>;
	const es = dict.es as Record<string, string>;
	const missing = [...codes, 'unknown'].filter((c) => !en['con_err_' + c] || !es['con_err_' + c] || en['con_err_' + c] === es['con_err_' + c]);
	assert.deepEqual(missing, []);
});

test('the provider directory the app makes is titled in the reader\'s language; a named connection keeps its label', () => {
	const tr = (table: Record<string, string>) => (k: string) => table[k] ?? k;
	const en = dict.en as Record<string, string>;
	const es = dict.es as Record<string, string>;
	const dir = conn({ kind: 'brands', label: 'US provider directory', profile_id: null });
	assert.equal(cardTitle(dir, tr(es)), es.con_t_brands);
	assert.equal(cardTitle(dir, tr(en)), en.con_t_brands);
	assert.notEqual(es.con_t_brands, en.con_t_brands);
	assert.equal(cardTitle(conn(), tr(es)), 'Hospital LabNorte');
});

// The SMART poller's stops and problems (smart.rs) reach the card in the reader's language.
const sayIn = (lang: 'en' | 'es') => (key: string, vars: Record<string, string | number>) =>
	(dict[lang] as Record<string, string>)[key].replace(/\{(\w+)\}/g, (_, v) => (v in vars ? String(vars[v]) : `{${v}}`));
const hasKey = (k: string) => k in dict.en;

test('an oversized page has its own words in English and Spanish', () => {
	const page = 'page_too_large: Observation: the answer exceeded the 33554432-byte limit for one page';
	assert.equal(runWords(page, hasKey, sayIn('en')), 'Observation: the server sent a page larger than the 33554432-byte limit.');
	assert.equal(runWords(page, hasKey, sayIn('es')), 'Observation: el servidor envió una página que superó el límite de 33554432 bytes.');
	assert.equal(
		runWords('too_large: Observation: the answers of this run passed 268435456 bytes, so the rest was not read', hasKey, sayIn('en')),
		'Observation: the answers of this run passed the size limit, so the rest was not read.'
	);
});

test('Health Auto Export points dated ahead point at the phone clock in the Inbox and on Connections', () => {
	const problem = 'points_ahead: 3 points dated more than a day ahead';
	assert.equal(
		runWords(problem, hasKey, sayIn('en')),
		"Readings dated more than a day ahead were left out (3). Check the phone's clock."
	);
	assert.equal(
		runWords(problem, hasKey, sayIn('es')),
		'Se dejaron fuera lecturas con fecha de más de un día en el futuro (3). Revisa la hora del teléfono.'
	);
	// the Inbox card says the same words on its partial line and in its Runs panel
	const card = readFileSync(new URL('../src/lib/components/inbox/SourceCard.svelte', import.meta.url), 'utf8');
	assert.equal(card.match(/runText\(/g)?.length, 2, 'the partial line and the Runs panel');
});

test('a poller stop or problem reads in es and en, with its FHIR type, status and count', () => {
	const es = sayIn('es');
	assert.equal(
		runWords('JobError: reconsent_needed: the vendor no longer accepts this connection, so it waits for a new sign-in', hasKey, es),
		'El proveedor ya no acepta esta conexión. Reconectar vuelve a iniciar sesión.'
	);
	assert.equal(runWords('JobError: no_answer: no US Core search answered', hasKey, es), 'Ninguna búsqueda US Core respondió.');
	assert.equal(
		runWords('undeclared_host: MedicationRequest: a next page on a host this connection did not declare was not read', hasKey, es),
		'MedicationRequest: no se leyó una página siguiente en un servidor que esta conexión no declaró.'
	);
	assert.equal(runWords('search_failed: Observation: the server answered 503 (3 times)', hasKey, es), 'Observation: el servidor respondió 503. (3 veces)');
	assert.equal(runWords('search_failed: Observation: the server answered 503 (3 times)', hasKey, sayIn('en')), 'Observation: the server answered 503. (3 times)');
	assert.equal(runWords('JobError: patient_unread: the server answered 404 for the patient', hasKey, es), 'El servidor respondió 404 al pedir el paciente.');
	const unverified = 'patient_reference: Observation: a resource did not identify the verified patient and was skipped';
	assert.equal(runWords(unverified, hasKey, sayIn('en')), 'Observation: a result did not identify this patient, so OwnHealth skipped it.');
	assert.equal(runWords(unverified, hasKey, es), 'Observation: se omitió un resultado porque no identificaba a este paciente.');
	// a code without words, or no code at all: the text as sent
	assert.equal(runWords('JobError: no_such_code: something', hasKey, es), null);
	assert.equal(runWords('JobError: unknown: something', hasKey, es), null);
	assert.equal(runWords('connection refused', hasKey, es), null);
});

test('a wrong portal account tells the person to disconnect and start a new connection', () => {
	const error = 'JobError: another_patient: the account at the portal is for another person than this profile, so nothing was imported';
	assert.equal(
		runWords(error, hasKey, sayIn('en')),
		'The portal account belongs to someone else. No records were imported. Disconnect, then start a new connection with the account for this profile.'
	);
	assert.equal(
		runWords(error, hasKey, sayIn('es')),
		'La cuenta del portal pertenece a otra persona. No se importó ningún dato. Desconecta e inicia una conexión nueva con la cuenta de este perfil.'
	);
});

const smart = read('../../server/crates/ownhealth-ingest-structured/src/smart.rs');
const runCodes = new Set<string>();
for (const m of smart.matchAll(/g\.problem\(\s*"([a-z_]+)"/g)) runCodes.add(m[1]);
for (const m of smart.matchAll(/Miss::Search\(\s*"([a-z_]+)"/g)) runCodes.add(m[1]);
for (const m of smart.matchAll(/"([a-z][a-z_]+): /g)) runCodes.add(m[1]);

test('every stop and problem code of the SMART poller reads in es and en', () => {
	// the gate can fail: codes from each of the three places are found
	for (const c of ['no_answer', 'another_patient', 'patient_unverified', 'switched_off', 'reconsent_needed', 'patient_unread', 'token_refused', 'search_failed', 'repeated_page', 'too_many_medications', 'not_granted', 'undeclared_host', 'unreachable']) {
		assert.ok(runCodes.has(c), `the scan missed ${c}`);
	}
	const missing = [...runCodes].filter((c) => {
		const text = `${c}: Observation: the server answered 503`;
		const en = runWords(text, hasKey, sayIn('en'));
		const es = runWords(text, hasKey, sayIn('es'));
		return !en || !es || en === es || /\{\w+\}/.test(en + es);
	});
	assert.deepEqual(missing, []);
});

const bluebutton = read('../../server/crates/ownhealth-ingest-structured/src/bluebutton.rs');
const blueCodes = new Set<string>();
for (const m of bluebutton.matchAll(/=> \(\s*"([a-z_]+)"/g)) blueCodes.add(m[1]);
for (const m of bluebutton.matchAll(/"([a-z][a-z_]+): /g)) blueCodes.add(m[1]);

test('every stop and problem code of the Blue Button poller reads in es and en', () => {
	// the gate can fail: problem codes and stop codes are both found
	for (const c of ['bluebutton_not_granted', 'patient_reference', 'repeated_page', 'bluebutton_no_answer', 'token_unreachable', 'profile_changed']) {
		assert.ok(blueCodes.has(c), `the scan missed ${c}`);
	}
	const missing = [...blueCodes].filter((c) => {
		const text = `${c}: ExplanationOfBenefit: the server answered 503`;
		const en = runWords(text, hasKey, sayIn('en'));
		const es = runWords(text, hasKey, sayIn('es'));
		return !en || !es || en === es || /\{\w+\}/.test(en + es);
	});
	assert.deepEqual(missing, []);
});

test('after a connect the rows are read again until the first pull of the new grant finishes', async () => {
	// the run is still going on the first two reads, and has finished on the third
	const answers = [conn({ last_run_status: null }), conn({ last_run_status: null }), conn({ last_run_status: 'partial' })];
	const waits: number[] = [];
	let loads = 0;
	await refreshUntilFirstPull(
		async () => [answers[Math.min(loads++, answers.length - 1)]],
		'c1',
		async (ms) => void waits.push(ms),
		() => true
	);
	assert.equal(loads, 3);
	assert.deepEqual(waits, [FIRST_PULL_EVERY, FIRST_PULL_EVERY, FIRST_PULL_EVERY]);

	// a pull that never finishes: the reads stop after the bound
	loads = 0;
	await refreshUntilFirstPull(async () => (loads++, [conn({ last_run_status: null })]), 'c1', async () => {}, () => true);
	assert.equal(loads, FIRST_PULL_TRIES);

	// the screen was left: no read after that
	loads = 0;
	let alive = true;
	await refreshUntilFirstPull(
		async () => {
			loads++;
			alive = false;
			return [conn({ last_run_status: null })];
		},
		'c1',
		async () => {},
		() => alive
	);
	assert.equal(loads, 1);

	// a row that is gone, switched off or waiting for consent is not waited for
	for (const row of [conn({ id: 'other', last_run_status: null }), conn({ enabled: false, last_run_status: null }), conn({ reconsent_needed_at: inDays(-1), last_run_status: null })]) {
		loads = 0;
		await refreshUntilFirstPull(async () => (loads++, [row]), 'c1', async () => {}, () => true);
		assert.equal(loads, 1);
	}
});

test('the Connections screen keeps reading the rows while the first pull runs', () => {
	const page = read('../src/routes/connections/+page.svelte');
	assert.match(page, /refreshUntilFirstPull\(/);
	assert.doesNotMatch(page, /setTimeout\(load, 8000\)/);
});

// Slice 35: Open Wearables brings several vendors through one connection. One vendor's connection can
// end there while the others keep syncing, and only the operator reconnects it in the sidecar.
test('an Open Wearables card names the vendors whose connection ended and offers no Reconnect', () => {
	const ow = conn({ kind: 'openwearables', label: 'Open Wearables', reconsent_needed_at: inDays(-0.1), last_run_problem: 'ow_connection_ended: oura, polar' });
	assert.equal(connectionState(ow, NOW), 'reconsent');
	assert.deepEqual(endedVendors(ow), ['oura', 'polar']);
	assert.equal(canReconnect({ ...ow, can_manage: true }), false);
	assert.deepEqual(endedVendors({ ...ow, last_run_problem: 'ow_http: Open Wearables HTTP 503' }), []);
	assert.deepEqual(endedVendors({ ...ow, last_run_problem: null }), []);
	assert.deepEqual(endedVendors({ ...ow, kind: 'smart' }), []);
	assert.deepEqual(endedVendors({ ...ow, last_run_problem: 'ow_connection_ended: <b>oura</b>' }), []);
	for (const lang of ['en', 'es'] as const) {
		const d = dict[lang] as Record<string, string>;
		for (const k of ['con_st_ow_ended', 'con_st_ow_ended_any', 'fu_k_oura', 'fu_k_polar', 'fu_k_whoop', 'fu_k_withings']) assert.ok(d[k], `${lang} ${k}`);
		assert.match(d.con_st_ow_ended, /\{vendors\}/);
		for (const k of ['con_st_ow_ended', 'con_st_ow_ended_any']) assert.doesNotMatch(d[k], /Reconnect|Reconectar|Nothing syncs|No se sincroniza nada/);
	}
	const page = read('../src/routes/connections/+page.svelte');
	assert.match(page, /r\.kind === 'openwearables'/);
	assert.match(page, /con_st_ow_ended/);
});

test('the Open Wearables stops read in English and Spanish', () => {
	assert.equal(runWords('ow_http: Open Wearables HTTP 503', hasKey, sayIn('en')), 'Open Wearables answered 503.');
	assert.equal(runWords('ow_http: Open Wearables HTTP 503', hasKey, sayIn('es')), 'Open Wearables respondió 503.');
	const bad = 'ow_response: Invalid Open Wearables response. / Respuesta no válida de Open Wearables.';
	assert.equal(runWords(bad, hasKey, sayIn('es')), 'Open Wearables envió una respuesta que OwnHealth no puede leer.');
	assert.equal(runWords('PermanentJobError: too_many_pages: Open Wearables time series stopped after 300 pages', hasKey, sayIn('es')), 'La lectura se detuvo tras 300 páginas.');
	assert.equal(
		runWords('PermanentJobError: repeated_page: Open Wearables sent a time-series cursor it had sent before', hasKey, sayIn('en')),
		'The server sent a next page it had sent before, so the rest was not read.'
	);
	assert.equal(runWords('PermanentJobError: too_large: Open Wearables answers for one day passed the size limit', hasKey, sayIn('es')), 'Las respuestas de esta ejecución pasaron el límite de tamaño, así que el resto no se leyó.');
});

test('an open sync-gap alert turns a card that would read OK into Watch, never hides a worse state', () => {
	assert.equal(connectionState(conn({ open_gaps: 1 }), NOW), 'gap');
	assert.equal(statusWord('gap'), 'watch');
	assert.equal(connectionState(conn({ open_gaps: 0 }), NOW), 'ok');
	assert.equal(connectionState(conn({ open_gaps: 1, enabled: false }), NOW), 'off');
	assert.equal(connectionState(conn({ open_gaps: 1, reconsent_needed_at: inDays(-0.1) }), NOW), 'reconsent');
	assert.equal(connectionState(conn({ open_gaps: 1, consecutive_failures: 2, last_error_at: inDays(0), last_error: 'x' }), NOW), 'out');
});

test('wearables setup requires at least one profile the caller can manage', () => {
	const claimed = { role: 'guardian', can_manage: false };
	const unclaimed = { role: 'guardian', can_manage: true };
	const viewer = { role: 'viewer', can_manage: false };
	const owner = { role: 'owner', can_manage: true };
	assert.equal(mayManageConnections([claimed, viewer]), false);
	assert.equal(mayManageConnections([]), false);
	assert.equal(mayManageConnections(undefined), false);
	assert.equal(mayManageConnections([viewer, owner]), true);
	assert.equal(mayManageConnections([claimed, unclaimed]), true);
});

test('an off connection whose client was deleted can no longer reconnect and can be hidden', () => {
	const off = conn({ enabled: false, has_client: true });
	const orphan = conn({ enabled: false, has_client: false });
	assert.equal(canReconnect(off), true);
	assert.equal(canReconnect(orphan), false);
	assert.deepEqual(shownConnections([orphan]), [orphan]);
	assert.deepEqual(shownConnections([{ ...orphan, hidden_from_connections: true }]), []);
});

test('only the latest review total lands when reads overlap, also from a screen already left', async () => {
	const got: number[] = [];
	let answerOld!: (me: { review_open: number }) => void;
	// a disconnect on a screen that is then left: its read is still pending
	const old = latestReviewTotal(() => new Promise((answer) => (answerOld = answer)), (n) => got.push(n));
	// the screen is opened again and another disconnect reads the newer total
	await latestReviewTotal(async () => ({ review_open: 8 }), (n) => got.push(n));
	answerOld({ review_open: 9 });
	await old;
	assert.deepEqual(got, [8], 'the older read overwrote the newer total');
	await latestReviewTotal(
		() => Promise.reject(new Error('offline')),
		(n) => got.push(n)
	);
	assert.deepEqual(got, [8], 'a failed read changed the total');
});

test('the claim prompts are a labelled checkbox on an enabled Blue Button card, in every language', () => {
	const page = read('../src/routes/connections/+page.svelte');
	assert.match(page, /\{#if r\.enabled && r\.claim_prompts != null\}/);
	assert.match(page, /<label><input type="checkbox" checked=\{r\.claim_prompts\}[^>]* aria-describedby="con-cp-\{r\.id\}"/);
	assert.match(page, /id="con-cp-\{r\.id\}">\{t\('con_claim_prompts_d'\)\}/);
	// a refused change puts the box back to what the server holds
	assert.match(page, /box\.checked = !!r\.claim_prompts;/);
	// a poll can replace the row while the change is saved, so the rows are read again before the box can be used
	const save = page.slice(page.indexOf('async function claimPrompts('), page.indexOf('async function hide('));
	assert.match(save, /await rows\.run\(\(\) =>\s*rowsAfterSave\(read, \(\) => rows\.data, r\.id, \{ claim_prompts \}[\s\S]*finally \{\s*busy = null;\s*\}[\s\S]*box\.focus\(\);/);
	assert.equal(save.match(/busy = null;/g)?.length, 1);
	for (const { code, table } of LANGS) for (const k of ['con_claim_prompts', 'con_claim_prompts_d', 'con_saved_not_read'] as const) assert.ok(table[k]?.trim(), `${code} ${k}`);
});

test('a saved change stays on the rows when they cannot be read again, and a read that works gives its own', async () => {
	const shown = [conn({ id: 'a', claim_prompts: false }), conn({ id: 'b', claim_prompts: false })];
	const after = (read: () => Promise<ConnectionRow[]>) => rowsAfterSave(read, () => shown, 'b', { claim_prompts: true });
	const kept = await after(() => Promise.reject(new Error('offline')));
	assert.deepEqual(kept.map((r) => [r.id, r.claim_prompts]), [['a', false], ['b', true]]);
	const fresh = [conn({ id: 'b', claim_prompts: true })];
	assert.equal(await after(async () => fresh), fresh);
});

test('a saved change with no rows on the screen and a failed read is an error to retry, not an empty list', async () => {
	const s: LoadState<ConnectionRow[]> = { data: [conn({ id: 'b', claim_prompts: false })], error: null, loading: false };
	const run = latestRunner(s);
	// a poll of the first pull fails while the change is saved
	await run(() => Promise.reject(new Error('poll')));
	assert.equal(s.data, null);
	const offline = new Error('offline');
	await run(() => rowsAfterSave(() => Promise.reject(offline), () => s.data, 'b', { claim_prompts: true }));
	assert.equal(s.data, null, 'the screen would say that there are no connections');
	assert.equal(s.error, offline);
});

test('the word that the rows could not be read again goes with the next read, and never comes after a newer one', async () => {
	const s: LoadState<ConnectionRow[]> = { data: [conn({ id: 'a' }), conn({ id: 'b', claim_prompts: false })], error: null, loading: false };
	const run = latestRunner(s);
	const offline = new Error('offline');
	const told = () => s.data?.map((r) => r.not_read);
	const fresh = () => [conn({ id: 'a' }), conn({ id: 'b', claim_prompts: true })];
	const save = (read: () => Promise<ConnectionRow[]>) => run(() => rowsAfterSave(read, () => s.data, 'b', { claim_prompts: true }));

	// an older read that ends later is dropped, so the word stays
	let older = (_: ConnectionRow[]) => {};
	const slow = run(() => new Promise((done) => (older = done)));
	await save(() => Promise.reject(offline));
	assert.deepEqual(told(), [undefined, offline], 'the changed row does not say that it was not read again');
	older(fresh());
	await slow;
	assert.deepEqual(told(), [undefined, offline]);
	await run(async () => fresh());
	assert.deepEqual(told(), [undefined, undefined], 'the word outlived a read that worked');

	// the read after the save fails when a newer one has already worked
	let fail = (_: unknown) => {};
	const saving = save(() => new Promise((_, no) => (fail = no)));
	const newer = fresh();
	await run(async () => newer);
	fail(offline);
	await saving;
	assert.equal(s.data, newer);
	assert.deepEqual(told(), [undefined, undefined]);

	// the screen takes the word from the row and keeps it nowhere else
	const page = read('../src/routes/connections/+page.svelte');
	assert.match(page, /\{:else if r\.not_read && busy !== r\.id\}<div class="p2err" role="alert"[^>]*>\{t\('con_saved_not_read'\)\}/);
	assert.equal(page.match(/con_saved_not_read/g)?.length, 1);
});

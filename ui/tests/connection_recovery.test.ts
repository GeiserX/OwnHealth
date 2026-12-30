// What a connection's card says about the period it has read (logic/connection_recovery.ts): the account, the
// catch-up, the period and the earlier data are four separate lines, and a period nothing shows as read
// is "not known", never complete.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { LANGS } from '../src/lib/i18n/tables.ts';
import { recoveryAt, recoveryLines, type RecoveryFeed } from '../src/lib/logic/connection_recovery.ts';

const FROM = '2026-11-01T00:00:00Z';
const TO = '2026-11-20T00:00:00Z';
const feed = (over: Partial<RecoveryFeed> = {}): RecoveryFeed => ({
	provider: 'polar',
	connected: true,
	catching_up: false,
	covered_from: FROM,
	covered_to: TO,
	earlier: 'not_requested',
	scope_limited: false,
	preview: null,
	...over
});
const keys = (f: RecoveryFeed, running = false) => recoveryLines(f, running, (iso) => iso).map((l) => `${l.label}=${l.text}`);

test('the account, the period and the earlier data are said apart', () => {
	assert.deepEqual(keys(feed()), [
		'con_rec_account=con_rec_connected',
		'con_rec_covered=con_rec_range',
		'con_rec_earlier=con_rec_not_requested'
	]);
	const [, period] = recoveryLines(feed(), false, (iso) => iso);
	assert.deepEqual(period.vars, { from: FROM, to: TO });
});

test('an account connected again with no known period reads not known, never complete', () => {
	const back = feed({ covered_from: null, covered_to: null, earlier: 'unknown' });
	assert.deepEqual(keys(back), ['con_rec_account=con_rec_connected', 'con_rec_covered=con_rec_unknown', 'con_rec_earlier=con_rec_unknown']);
	// also while a sync runs: running is no proof of anything read
	assert.ok(keys(back, true).includes('con_rec_covered=con_rec_unknown'));
});

test('a catch-up names the days the next sync asks for and its limit; a plain sync only says it runs', () => {
	const preview = { from: FROM, to: TO, days_per_sync: 62 };
	const behind = recoveryLines(feed({ catching_up: true, preview }), true, (iso) => iso);
	assert.deepEqual(
		behind.map((l) => `${l.label}=${l.text}`),
		[
			'con_rec_account=con_rec_connected',
			'con_rec_catchup=con_rec_pending',
			'con_rec_covered=con_rec_range',
			'con_rec_earlier=con_rec_not_requested',
			'con_rec_next=con_rec_preview'
		]
	);
	assert.deepEqual(behind.at(-1)?.vars, { from: FROM, to: TO, n: 62 });
	assert.ok(keys(feed(), true).includes('con_rec_catchup=con_rec_running'));
	assert.ok(!keys(feed()).some((k) => k.startsWith('con_rec_catchup') || k.startsWith('con_rec_next')));
});

test('an ended account keeps its period and previews the sync after it is back', () => {
	const ended = keys(feed({ connected: false, preview: { from: FROM, to: TO, days_per_sync: 62 } }), true);
	assert.deepEqual(ended, [
		'con_rec_account=con_rec_disconnected',
		'con_rec_covered=con_rec_range',
		'con_rec_earlier=con_rec_not_requested',
		'con_rec_next=con_rec_preview_back'
	]);
	assert.equal(keys(feed({ connected: null }))[0], 'con_rec_account=con_rec_unknown');
});

test('a sign-in that ends while the page is open ends the account and keeps its period', () => {
	const ends = '2026-11-21T10:00:00Z';
	const record = { running: true, feeds: [feed({ provider: null, covered_from: null, earlier: 'whole_record' })] };
	const said = (when: string, end: string | null = ends) => {
		const r = recoveryAt(record, end, new Date(when));
		return keys(r.feeds[0], r.running);
	};
	const rest = ['con_rec_covered=con_rec_record', 'con_rec_earlier=con_rec_whole_record'];
	const open = ['con_rec_account=con_rec_connected', 'con_rec_catchup=con_rec_running', ...rest];
	assert.deepEqual(said('2026-11-21T09:59:00Z'), open);
	assert.deepEqual(said(ends), ['con_rec_account=con_rec_disconnected', ...rest]);
	assert.deepEqual(said(ends, null), open);
	assert.equal(recoveryAt({ running: false, feeds: [feed()] }, ends, new Date(ends)).feeds[0].connected, true);
});

test('a record server has no start and no preview, and says when the sign-in left records out', () => {
	const record = feed({ provider: null, covered_from: null, earlier: 'whole_record' });
	assert.deepEqual(keys(record), ['con_rec_account=con_rec_connected', 'con_rec_covered=con_rec_record', 'con_rec_earlier=con_rec_whole_record']);
	assert.ok(keys({ ...record, scope_limited: true }).includes('con_rec_covered=con_rec_record_limited'));
});

test('every line has its words in every language', () => {
	const shown = [
		feed({ catching_up: true, preview: { from: FROM, to: TO, days_per_sync: 62 } }),
		feed({ connected: false, preview: { from: FROM, to: TO, days_per_sync: 62 } }),
		feed({ connected: null, covered_from: null, covered_to: null, earlier: 'unknown' }),
		feed({ provider: null, covered_from: null, earlier: 'whole_record' }),
		feed({ provider: null, covered_from: null, earlier: 'whole_record', scope_limited: true })
	].flatMap((f) => [...recoveryLines(f, false, (iso) => iso), ...recoveryLines(f, true, (iso) => iso)]);
	for (const { code, table } of LANGS) {
		const words = table as Record<string, string>;
		for (const key of ['con_rec_title', 'con_rec_none']) assert.ok(words[key], `${code} ${key}`);
		for (const l of shown) {
			assert.ok(words[l.label] && words[l.text], `${code} ${l.label} ${l.text}`);
			for (const [, name] of words[l.text].matchAll(/\{(\w+)\}/g)) assert.ok(name in l.vars, `${code} ${l.text} {${name}}`);
		}
	}
});

test('the card shows the lines of every connection that sends them', () => {
	const page = readFileSync(new URL('../src/routes/connections/+page.svelte', import.meta.url), 'utf8');
	assert.match(page, /\{#if r\.recovery\}<RecoveryState recovery=\{recoveryAt\(r\.recovery, r\.grant_expires_at, now\)\} \{vendorName\} \/>\{\/if\}/);
});

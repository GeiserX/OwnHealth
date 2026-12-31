// The CGM CSV import result (slice 28): every count the server sends becomes a line, a reason the
// screen does not know still shows, an unknown column is named, and every line has its text in each
// registry language.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { CGM_REASONS, cgmCounted, cgmDoc, cgmLines, cgmMarked, cgmOlderEnd, cgmSays, tileIds, wearShown } from '../src/lib/logic/cgm_import.ts';
import { errKey } from '../src/lib/logic/errors.ts';
import { LANGS } from '../src/lib/i18n/tables.ts';

const CGM_ERRORS = [
	'err_cgm_unreadable',
	'err_cgm_too_many',
	'err_cgm_too_large',
	'err_cgm_too_many_sensors',
	'err_cgm_other_type',
	'err_cgm_zone_unknown'
];

const clarity = {
	document_id: 'd1',
	accepted: 8,
	queued: 0,
	skipped: 2,
	reasons: { below_sensor_range: 1, above_sensor_range: 1 },
	cgm_csv: { vendor: 'dexcom_clarity', unit: 'mg/dL', readings: 8, duplicates: 0, devices: ['Dexcom G7'], unknown_columns: [], other_rows: 2, timezone: null, again: false }
};

test('a Clarity result lists what came in, Low and High, the rows left out and the time rule', () => {
	assert.deepEqual(cgmLines(clarity), [
		{ key: 'i2_cgm_imported', n: 8 },
		{ key: 'i2_cgm_r_below_sensor_range', n: 1 },
		{ key: 'i2_cgm_r_above_sensor_range', n: 1 },
		{ key: 'i2_cgm_other_rows', n: 2 },
		{ key: 'i2_cgm_tz_utc' }
	]);
});

test('the same file again, an unknown column, an unknown reason and a time zone', () => {
	const again = {
		...clarity,
		accepted: 0,
		reasons: { duplicate: 8, ambiguous_time: 24, some_new_reason: 3, zero: 0 },
		cgm_csv: { ...clarity.cgm_csv, other_rows: 0, unknown_columns: ['Glucosa del sensor adicional mg/dL', 'X'], timezone: 'Europe/Madrid' }
	};
	assert.deepEqual(cgmLines(again), [
		{ key: 'i2_cgm_imported', n: 0 },
		{ key: 'i2_cgm_r_duplicate', n: 8 },
		{ key: 'i2_cgm_r_ambiguous_time', n: 24 },
		{ key: 'i2_cgm_r_other', n: 3, vars: { code: 'some_new_reason' } },
		{ key: 'i2_cgm_unknown_cols', n: 2, vars: { cols: 'Glucosa del sensor adicional mg/dL, X' } },
		{ key: 'i2_cgm_tz', vars: { tz: 'Europe/Madrid' } }
	]);
});

test('another job result is not a CGM result', () => {
	for (const r of [null, undefined, 3, 'x', { accepted: 3, reasons: {} }, { cgm_csv: null }]) assert.equal(cgmLines(r), null);
});

test('every CGM line has its text, singular and plural, in every registry language', () => {
	const keys = [
		'i2_cgm_imported',
		...CGM_REASONS.map((r) => 'i2_cgm_r_' + r),
		'i2_cgm_r_other',
		'i2_cgm_other_rows',
		'i2_cgm_unknown_cols'
	].flatMap((k) => [k, k + '_one']);
	keys.push('i2_cgm_tz', 'i2_cgm_tz_utc', 'i2_ik_libreview_csv', 'i2_ik_dexcom_clarity_csv', 'fu_k_libreview', 'fu_k_dexcom_clarity');
	keys.push('i2_cgm_replaced', 'i2_cgm_replaced_one', 'i2_cgm_held', 'i2_cgm_held_one', 'i2_cgm_devices', 'i2_cgm_devices_one');
	keys.push('i2_doc_cgm', 'i2_doc_cgm_rows', 'i2_dt_cgm', ...CGM_ERRORS);
	keys.push('i2_cgm_date_day_first', 'i2_cgm_date_month_first', 'h1_cgm_wear', 'h1_cgm_bad_insufficient_wear');
	const counted = ['h1_cgm_n', 'h1_cgm_out_low', 'h1_cgm_out_high', 'h1_cgm_out_unknown', 'i2_cgm_markers_untimed'];
	keys.push('h1_cgm_out_none', ...counted.flatMap((k) => [k, k + '_one']));
	for (const l of LANGS) {
		const table = l.table as Record<string, string>;
		for (const k of keys) assert.ok(table[k]?.trim(), `${l.code}: ${k}`);
		// the placeholders each line fills
		assert.match(table.i2_cgm_imported, /\{n\}/, l.code);
		assert.match(table.i2_cgm_r_other, /\{code\}/, l.code);
		for (const k of counted) assert.match(table[k], /\{n\}/, `${l.code}: ${k}`);
		assert.match(table.i2_cgm_unknown_cols, /\{cols\}/, l.code);
		assert.match(table.i2_cgm_tz, /\{tz\}/, l.code);
		assert.match(table.i2_cgm_replaced, /\{n\}.*\{tz\}|\{tz\}.*\{n\}/, l.code);
		assert.match(table.i2_doc_cgm, /\{vendor\}/, l.code);
		// the unsupported-file text names the CGM exports this importer reads
		assert.match(table.err_unsupported_file, /LibreView/, l.code);
		assert.match(table.err_unsupported_file, /Dexcom Clarity/, l.code);
	}
});

test('a file cut short, and the same file read again in another zone', () => {
	const cut = { ...clarity, accepted: 7, reasons: { cut_row: 1 } };
	assert.deepEqual(cgmLines(cut)?.slice(0, 2), [
		{ key: 'i2_cgm_imported', n: 7 },
		{ key: 'i2_cgm_r_cut_row', n: 1 }
	]);
	const moved = { ...clarity, cgm_csv: { ...clarity.cgm_csv, timezone: 'Europe/Madrid', replaced: 8, replaced_timezone: null } };
	assert.deepEqual(cgmLines(moved)?.slice(-2), [
		{ key: 'i2_cgm_tz', vars: { tz: 'Europe/Madrid' } },
		{ key: 'i2_cgm_replaced', n: 8, vars: { tz: 'UTC' } }
	]);
	// nothing replaced: no line
	assert.ok(!cgmLines({ ...clarity, cgm_csv: { ...clarity.cgm_csv, replaced: 0 } })?.some((l) => l.key === 'i2_cgm_replaced'));
});

test('a CGM document says what it is; its counts only when the server sent them', () => {
	const flags = { import: { accepted: 8 }, cgm_csv: { ...clarity.cgm_csv, held: 8, timezone: 'Europe/Madrid' } };
	assert.deepEqual(cgmDoc(flags), {
		vendor: 'dexcom_clarity',
		lines: [
			{ key: 'i2_cgm_held', n: 8 },
			{ key: 'i2_cgm_devices', n: 1, vars: { names: 'Dexcom G7' } },
			{ key: 'i2_cgm_tz', vars: { tz: 'Europe/Madrid' } }
		]
	});
	// a viewer without read:wearables gets the vendor only
	assert.deepEqual(cgmDoc({ cgm_csv: { vendor: 'libreview' } }), { vendor: 'libreview', lines: null });
	for (const f of [null, {}, { cgm_csv: null }, { apple_health: {} }]) assert.equal(cgmDoc(f), null);
});

test('two sensor tiles of one name and vendor show the end of their serial, a lone tile does not', () => {
	const g7 = (id: number, device_id: string | null) => ({ source_id: id, provider: 'dexcom_clarity', device: 'Dexcom G7', device_id });
	assert.deepEqual(tileIds([g7(1, 'iOS G7'), g7(2, 'Android G7'), { source_id: 3, provider: 'libreview', device: 'FreeStyle Libre 3', device_id: '…1A9C3B' }]), {
		1: 'iOS G7',
		2: 'Android G7'
	});
	assert.deepEqual(tileIds([g7(1, 'iOS G7'), { ...g7(2, null), provider: 'libreview' }]), {});
});

test('a refused CGM export reads in the person\'s language, not in the server\'s English', () => {
	const has = () => true;
	const cases: [string, string][] = [
		['not a readable LibreView or Dexcom Clarity export: no glucose column in mg/dL or mmol/L', 'err_cgm_unreadable'],
		['the export holds more than 5000000 readings: export a shorter period', 'err_cgm_too_many'],
		['the export is larger than 256 MB: export a shorter period', 'err_cgm_too_large'],
		["the export names more than 32 sensors: export one person's sensors, or a shorter period", 'err_cgm_too_many_sensors'],
		[
			'this file is already stored on this profile as another kind of document, so it is not read as a CGM export',
			'err_cgm_other_type'
		],
		['this file was read in the time zone Asia/Calcutta, which this database does not know', 'err_cgm_zone_unknown']
	];
	for (const [m, k] of cases) assert.equal(errKey(null, m, has), k, m);
});

test('dates that read two ways say the order they were read in', () => {
	const base = { accepted: 2, reasons: {}, cgm_csv: { timezone: 'Europe/Madrid' } };
	const keys = (d: Record<string, unknown>) =>
		(cgmLines({ ...base, cgm_csv: { ...base.cgm_csv, ...d } }) ?? []).map((l) => l.key);
	assert.ok(keys({ date_order_assumed: 'day_first' }).includes('i2_cgm_date_day_first'));
	assert.ok(keys({ date_order_assumed: 'month_first' }).includes('i2_cgm_date_month_first'));
	assert.ok(!keys({}).some((k) => k.startsWith('i2_cgm_date_')));
});

test('time with readings under 70 % never rounds up to 70 %', () => {
	// 2,822 of 4,032 expected readings: 69.99 %, not valid
	assert.deepEqual(wearShown({ wear_fraction: 0.69990, valid: false, invalid_reason: 'insufficient_wear' }), { pct: 70, below: true });
	// 2,823: 70.01 %, valid
	assert.deepEqual(wearShown({ wear_fraction: 0.70015, valid: true, invalid_reason: null }), { pct: 70, below: false });
	assert.deepEqual(wearShown({ wear_fraction: 0.64, valid: false, invalid_reason: 'insufficient_wear' }), { pct: 64, below: false });
	assert.deepEqual(wearShown({ wear_fraction: 0.995, valid: false, invalid_reason: 'short_window' }), { pct: 100, below: false });
});

test('the CGM card says how many readings it counts and how many Low and High marks it leaves out', () => {
	const out = (below: number | null, above: number | null, exports_not_counted = 0) =>
		cgmCounted({ readings: 1244, outside_range: { below, above, exports_not_counted } });
	const n = { key: 'h1_cgm_n', n: 1244 };
	assert.deepEqual(out(96, 4), [n, { key: 'h1_cgm_out_low', n: 96 }, { key: 'h1_cgm_out_high', n: 4 }]);
	assert.deepEqual(out(96, 0), [n, { key: 'h1_cgm_out_low', n: 96 }, { key: 'h1_cgm_out_high', n: 0 }]);
	assert.deepEqual(out(0, 0), [n, { key: 'h1_cgm_out_none' }]);
	// not known is never shown as none or as 0
	assert.deepEqual(out(null, null, 2), [n, { key: 'h1_cgm_out_unknown', n: 2 }]);
	assert.deepEqual(out(96, null, 1), [n, { key: 'h1_cgm_out_low', n: 96 }, { key: 'h1_cgm_out_unknown', n: 1 }]);
	assert.deepEqual(cgmCounted({ readings: 1244, outside_range: null }), [n]);
	// days with marks and no number still show the marks
	assert.equal(cgmMarked({ readings: 0, outside_range: { below: 3, above: 0, exports_not_counted: 0 } }), true);
	assert.equal(cgmMarked({ readings: 0, outside_range: { below: null, above: null, exports_not_counted: 1 } }), false);
});

const window14 = (readings: number, below: number | null, exports_not_counted = 0) => ({ readings, outside_range: { below, above: below, exports_not_counted } });

test('marks of these days are not hidden behind an older report', () => {
	const end = '2026-10-02';
	assert.equal(cgmOlderEnd(window14(0, 3), end), null);
	assert.equal(cgmOlderEnd(window14(0, 0), end), end);
	assert.equal(cgmOlderEnd(window14(0, null, 1), end), end);
	assert.equal(cgmOlderEnd(window14(5, 0), end), null);
	assert.equal(cgmOlderEnd(null, end), null);
	const page = readFileSync(new URL('../src/routes/wearables/+page.svelte', import.meta.url), 'utf8');
	assert.match(page, /const cgmOldEnd = \$derived\(cgmOlderEnd\(cgm\.data, cgmLast\)\);/);
});

test('a file nobody counted is named also when no mark is known', () => {
	assert.equal(cgmSays(window14(0, null, 1)), true);
	assert.equal(cgmSays(window14(0, 3)), true);
	assert.equal(cgmSays(window14(0, 0)), false);
	assert.deepEqual(cgmCounted(window14(0, null, 1)).at(-1), { key: 'h1_cgm_out_unknown', n: 1 });
});

test('the CGM card shows those lines with its figures, and without a reading when there is something to say', () => {
	const page = readFileSync(new URL('../src/routes/wearables/+page.svelte', import.meta.url), 'utf8');
	assert.match(page, /\{#each cgmCounted\(g\) as l \(l\.key\)\}/);
	assert.match(page, /\{@render counted\(g\)\}/);
	assert.match(page, /\{:else if cgmShown && cgmSays\(cgmShown\)\}[\s\S]*?\{@render counted\(cgmShown\)\}/);
});

test('an import says how many Low and High marks have no usable time', () => {
	const line = (untimed: number) =>
		(cgmLines({ ...clarity, cgm_csv: { ...clarity.cgm_csv, markers: { below: 1, above: 0, untimed } } }) ?? []).filter(
			(l) => l.key === 'i2_cgm_markers_untimed'
		);
	assert.deepEqual(line(1), [{ key: 'i2_cgm_markers_untimed', n: 1 }]);
	assert.deepEqual(line(0), []);
});

// issue 682: who may not open every file of the household gets the total alone
const { readings: _new, duplicates: _known, again: _again, ...aboutTheFile } = clarity.cgm_csv;

test('a CGM result with its total alone never says that no reading came in', () => {
	const told = { document_id: 'd1', total: 10, reasons: clarity.reasons, cgm_csv: aboutTheFile };
	assert.deepEqual(cgmLines(told), cgmLines(clarity)?.slice(1));
	assert.equal(cgmLines({ ...clarity, accepted: 0 })?.[0].key, 'i2_cgm_imported');
});

test('a CGM document without a count of its readings still names its sensors and its time zone', () => {
	assert.deepEqual(cgmDoc({ import: { total: 10, reasons: {} }, cgm_csv: { ...aboutTheFile, timezone: 'Europe/Madrid' } }), {
		vendor: 'dexcom_clarity',
		lines: [
			{ key: 'i2_cgm_devices', n: 1, vars: { names: 'Dexcom G7' } },
			{ key: 'i2_cgm_tz', vars: { tz: 'Europe/Madrid' } }
		]
	});
});

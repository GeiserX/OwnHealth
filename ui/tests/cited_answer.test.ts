// The comparison of a cited answer with what is printed on file: exact, field by field, with nothing
// converted and nothing judged. Made-up values only. That the typed text never leaves the page is
// proved in a real browser by e2e/cited_answer.spec.ts; the last test here keeps the ways out closed.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { compareAll, compareAnswer, compareDate, compareUnit, compareValue, isSourceId, readDate, type PrintedValue } from '../src/lib/logic/cited.ts';
import { dict } from '../src/lib/i18n/dict.ts';

const file: PrintedValue = { name: 'Colesterol LDL', value: '97', unit: 'mg/dL', date: '2026-09-14', date_precision: 'date', at: null };
const said = (r: { verdict: string; why: string | null }) => [r.verdict, r.why];

test('an answer that agrees matches, and one wrong field is named alone', () => {
	const right = { value: '97', unit: 'mg/dL', date: readDate('2026-09-14') };
	assert.equal(compareAnswer(right, file).verdict, 'same');
	const wrong = [
		['value', { ...right, value: '79' }],
		['unit', { ...right, unit: 'mmol/L' }],
		['date', { ...right, date: readDate('2026-09-15') }]
	] as const;
	for (const [field, answer] of wrong) {
		const r = compareAnswer(answer, file);
		assert.equal(r.verdict, 'differs', field);
		for (const f of ['value', 'unit', 'date'] as const) assert.equal(r[f].verdict, f === field ? 'differs' : 'same', `${field}: ${f}`);
	}
	// a field the answer leaves out is never a match, and never a mismatch
	assert.equal(compareAnswer({ ...right, unit: '' }, file).verdict, 'unsure');
	assert.equal(compareAnswer({ ...right, date: null }, file).verdict, 'unsure');
	assert.equal(compareAnswer({ value: '79', unit: '', date: null }, file).verdict, 'differs');
});

test('a value: decimal marks, zeros, signs, thousands and words', () => {
	const cases: [string, string, string, string | null][] = [
		['97', '97', 'same', null],
		[' < 0,5 ', '< 0,5', 'same', null],
		['0.5', '0,5', 'same', 'format'],
		['5.40', '5,4', 'same', 'format'],
		['0.500', '0,5', 'same', 'format'],
		['.5', '0.5', 'same', 'format'],
		['<0.5', '< 0,5', 'same', 'format'],
		['<=5', '≤ 5', 'same', 'format'],
		['−2', '-2', 'same', 'format'],
		['6 500', '6500', 'same', 'format'],
		['1.234,5', '1,234.5', 'same', 'format'],
		['0,5', '< 0,5', 'differs', 'sign'],
		['< 5', '<= 5', 'differs', 'sign'],
		['2', '-2', 'differs', 'number'],
		['5.41', '5,4', 'differs', 'number'],
		['12345678901234567.1', '12345678901234567.2', 'differs', 'number'],
		// the mark can separate decimals or thousands
		['6500', '6.500', 'unsure', 'mark'],
		['1,234', '1.234', 'unsure', 'mark'],
		['6501', '6.500', 'differs', 'number'],
		['Negativo', 'Negativo', 'same', null],
		['negativo', 'Negativo', 'differs', 'case'],
		['Positivo', 'Negativo', 'differs', 'text'],
		['97 mg/dL', '97', 'differs', 'text']
	];
	for (const [given, printed, verdict, why] of cases) assert.deepEqual(said(compareValue(given, printed)), [verdict, why], `${given} | ${printed}`);
});

test('a unit: another spelling is the same unit, another unit is never converted', () => {
	const cases: [string, string | null, string, string | null][] = [
		['mg/dL', 'mg/dL', 'same', null],
		['', null, 'same', null],
		['', '', 'same', null],
		['×10⁹/L', 'x10^9/L', 'same', 'unit_spelling'],
		['\u03bcg/L', '\u00b5g/L', 'same', 'unit_spelling'],
		['mmHg', 'mm Hg', 'same', 'unit_spelling'],
		['mg/dl', 'mg/dL', 'differs', 'case'],
		['MU/L', 'mU/L', 'differs', 'case'],
		['mmol/L', 'mg/dL', 'differs', 'unit'],
		['g/L', 'mg/dL', 'differs', 'unit'],
		['mg/dL', null, 'differs', 'unit_extra'],
		['', 'mg/dL', 'unsure', 'unit_missing']
	];
	for (const [given, printed, verdict, why] of cases) assert.deepEqual(said(compareUnit(given, printed)), [verdict, why], `${given} | ${printed}`);
});

test('a power of ten, a square, a cube and micro are one unit in each spelling', () => {
	const groups = [
		['10^9/L', '10⁹/L', 'x10⁹/L', '×10⁹/L', 'X10^9/L', '10*9/L', 'x 10^9 / L', '* 10^9/L'],
		['10^3/uL', '×10³/µL', 'x10*3/\u03bcL'],
		['10^-9 mol/L', '10⁻⁹ mol/L', '10*-9 mol/L'],
		['mL/min/1.73m2', 'mL/min/1.73 m²', 'mL/min/1.73 m^2'],
		['/mm3', '/mm³', '/mm^3'],
		['ug/dL', '\u00b5g/dL', '\u03bcg/dL', 'ug / dL'],
		['uIU/mL', '\u00b5IU/mL', '\u03bcIU/mL', 'uUI/mL', '\u00b5UI/mL', '\u03bcUI/mL'],
		['mIU/L', 'mUI/L'],
		['kIU/L', 'kUI/L'],
		['nIU/L', 'nUI/L'],
		['IU/L', 'UI/L', 'UI / L'],
		['umol/L', '\u00b5mol/L', '\u03bcmol/L'],
		['ukat/L', '\u00b5kat/L'],
		['um', '\u00b5m'],
		['um3', '\u00b5m³', '\u03bcm^3'],
		['mg/ug creat', 'mg/\u00b5g creat'],
		// controls with one spelling: milli, and the unit of activity
		['mg/dL'],
		['mIU/mL'],
		['mmol/L'],
		['U/L']
	];
	for (const group of groups)
		for (const g of group) {
			for (const f of group) if (g !== f) assert.deepEqual(said(compareUnit(g, f)), ['same', 'unit_spelling'], `${g} | ${f}`);
			// control: no spelling of one unit is a spelling of another
			for (const f of groups.flatMap((other) => (other === group ? [] : other))) assert.deepEqual(said(compareUnit(g, f)), ['differs', 'unit'], `${g} | ${f}`);
		}
	// two numbers are never joined, a raised digit is no plain one, and another power is another unit
	const apart = ['10⁹/L', '10 9/L', '109/L', '10⁶/L', '10⁻⁹/L', '9/L'];
	for (const g of apart) for (const f of apart) if (g !== f) assert.deepEqual(said(compareUnit(g, f)), ['differs', 'unit'], `${g} | ${f}`);
	assert.deepEqual(said(compareUnit('10⁹/l', 'x10^9/L')), ['differs', 'case']);
	// a 'u' alone, in a word or in an annotation is no micro, and such a 'UI' is no 'IU'
	assert.deepEqual(said(compareUnit('u/L', 'U/L')), ['differs', 'case']);
	for (const [g, f] of [['u/L', '\u00b5/L'], ['sug/L', 's\u00b5g/L'], ['{ug}/L', '{\u00b5g}/L'], ['ugr/L', '\u00b5gr/L'], ['{UI}/L', 'IU/L'], ['{UI}/L', '{IU}/L'], ['UIx/L', 'IUx/L'], ['aUI/L', 'aIU/L'], ['ui/L', 'IU/L']]) assert.deepEqual(said(compareUnit(g, f)), ['differs', 'unit'], `${g} | ${f}`);
});

test('a date is compared by what the file holds: a day, or a time with its zone', () => {
	type Printed = Parameters<typeof compareDate>[1];
	const day: Printed = { date: '2026-09-14', date_precision: 'date', at: null };
	const exact: Printed = { date: '2026-09-14', date_precision: 'exact', at: '2026-09-14T00:30:00+02:00' };
	// a file that names only September 2026 stands as the first day of the month
	const month: Printed = { date: '2026-09-01', date_precision: 'unspecified', at: null };
	const parts: Printed = { date: '2026-09-14', date_precision: 'exact', at: '2026-09-14T08:30:00.900Z' };
	const cases: [string, Printed, string, string | null][] = [
		['2026-09-14', day, 'same', null],
		['2026-09-13', day, 'differs', 'date'],
		['2026-09-14T08:00', day, 'unsure', 'day_only'],
		['2026-09-14T08:00Z', day, 'unsure', 'day_only'],
		['2026-09-14', exact, 'same', 'day'],
		['2026-09-13', exact, 'differs', 'date'],
		['2026-09-14T00:30+02:00', exact, 'same', null],
		['2026-09-14 00:30:00 +0200', exact, 'same', null],
		['2026-09-13T22:30Z', exact, 'same', 'instant'],
		['2026-09-14T00:30Z', exact, 'differs', 'date'],
		['2026-09-14T00:30:01+02:00', exact, 'differs', 'date'],
		['2026-09-14T00:30', exact, 'unsure', 'zone'],
		['2026-09-13T22:30', exact, 'unsure', 'zone'],
		['2026-09-14T01:30', exact, 'differs', 'date'],
		['2026-09-01', month, 'unsure', 'day_unsure'],
		['2026-09-14', month, 'unsure', 'day_unsure'],
		['2026-09-01T08:00Z', month, 'unsure', 'day_unsure'],
		['2026-09-14T08:30:00.900Z', parts, 'same', null],
		['2026-09-14T08:30:00.9Z', parts, 'same', null],
		['2026-09-14T10:30:00.900+02:00', parts, 'same', 'instant'],
		['2026-09-14T08:30:00.100Z', parts, 'differs', 'date'],
		['2026-09-14T08:30:00.900001Z', parts, 'differs', 'date'],
		['2026-09-14T08:30:00Z', parts, 'same', null],
		['2026-09-14T08:30Z', parts, 'same', null],
		['2026-09-14T00:30:00.5+02:00', exact, 'differs', 'date']
	];
	for (const [given, printed, verdict, why] of cases) {
		const read = readDate(given);
		assert.ok(read, given);
		assert.deepEqual(said(compareDate(read, printed)), [verdict, why], `${given} | ${printed.at ?? printed.date}`);
	}
	assert.deepEqual(said(compareDate(null, day)), ['unsure', 'date_missing']);
});

test('a date that can be read in two ways, or that does not exist, is not read', () => {
	for (const text of ['', '03/04/2026', '14-09-2026', '2026-02-30', '2026-13-01', '2026-9-14', '2026-09-14T24:00', '2026-09-14T08:60', '2026-09-14T08:00+15:00', '2026-09-14Z'])
		assert.equal(readDate(text), null, text);
	assert.ok(readDate('2024-02-29'));
});

test('a time zone is read up to 14 hours, as the server keeps it', () => {
	for (const [zone, minutes] of [['+14:00', 840], ['-14:00', -840], ['+13:59', 839], ['+05:45', 345]] as const) assert.equal(readDate('2026-09-14T08:00' + zone)?.offset, minutes, zone);
	for (const zone of ['+14:01', '+14:59', '-14:01', '+15:00', '+13:60']) assert.equal(readDate('2026-09-14T08:00' + zone), null, zone);
});

test('of several results behind one source, the one that agrees stands alone', () => {
	const other = { ...file, name: 'Colesterol HDL', value: '55' };
	const date = readDate('2026-09-14');
	const names = (value: string) => compareAll({ value, unit: 'mg/dL', date }, [other, file]).map((r) => r.file.name);
	assert.deepEqual(names('97'), ['Colesterol LDL']);
	assert.deepEqual(names('1'), ['Colesterol HDL', 'Colesterol LDL']);
	assert.deepEqual(compareAll({ value: '1', unit: '', date }, []), []);
});

test('only text with the shape of a source id is one', () => {
	assert.ok(isSourceId('src_01abc_d'));
	for (const s of ['', '97', 'src_', 'src_A', '..', 'src_a/b', 'src_a b', 'xsrc_a']) assert.ok(!isSourceId(s), s);
});

test('every verdict, state and reason has its words', () => {
	const logic = readFileSync(new URL('../src/lib/logic/cited.ts', import.meta.url), 'utf8');
	const reasons = new Set([...logic.matchAll(/(?:same|differs|unsure)\((?:[^()]*\([^()]*\))*[^()]*\)/g)].flatMap((m) => [...m[0].matchAll(/'([a-z_]+)'/g)].map((x) => x[1])));
	assert.equal(reasons.size, 17, [...reasons].join());
	const keys = [...[...reasons].map((r) => 'cc_w_' + r), ...['same', 'differs', 'unsure'].flatMap((v) => ['cc_v_' + v, 'cc_r_' + v]), ...['unchanged', 'corrected', 'withdrawn'].map((s) => 'cc_s_' + s)];
	for (const k of keys) assert.ok(k in dict.en, k);
	const words = Object.keys(dict.en).filter((k) => k.startsWith('cc_w_'));
	assert.equal(words.length, reasons.size, 'a reason no comparison gives');
});

test('the card and its logic have no way out for the typed text but the source id', () => {
	const read = (p: string) => readFileSync(new URL('../src/' + p, import.meta.url), 'utf8');
	const card = read('routes/mcp-access/CitedAnswer.svelte');
	const OUT = /\bfetch\(|sendBeacon|XMLHttpRequest|WebSocket|localStorage|sessionStorage|indexedDB|#lib\/storage|document\.cookie|console\.|\bhistory\.|\blocation\b|pushState|replaceState|goto\(|\bpost\(|\bput\(/;
	for (const text of [card, read('lib/logic/cited.ts')]) assert.doesNotMatch(text, OUT);
	for (const bad of ["localStorage.setItem('a', value)", 'console.log(value)', "goto('?v=' + value)", 'fetch(url)']) assert.match(bad, OUT);
	assert.deepEqual(card.match(/getSourcePrinted\([^)]*\)/g), ['getSourcePrinted(id)']);
	const inputs = card.match(/<input\b[^\n]*/g) ?? [];
	assert.equal(inputs.length, 4);
	for (const input of inputs) {
		assert.doesNotMatch(input, /\sname=/, 'a named input goes into a submitted address');
		assert.match(input, /autocomplete="off"/);
		assert.match(input, /spellcheck="false"/);
	}
});

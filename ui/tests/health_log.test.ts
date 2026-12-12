import assert from 'node:assert/strict';
import test from 'node:test';
import type { LogRecord } from '../src/lib/api/health-log.ts';
import { ca } from '../src/lib/i18n/ca.ts';
import { de } from '../src/lib/i18n/de.ts';
import { dict } from '../src/lib/i18n/dict.ts';
import { fr } from '../src/lib/i18n/fr.ts';
import { it } from '../src/lib/i18n/it.ts';
import { pt } from '../src/lib/i18n/pt.ts';
import { KINDS, InvalidLocalTime, amount, body, courseLabel, instant, errorField, fieldKey, isDay, kindUi, localTime, missing, optionKey, readableBy, reviewFields, when } from '../src/routes/health-log/kinds.ts';

const dose = kindUi('dose_event')!;

const stored: LogRecord = {
	id: 'dose-1',
	kind: 'dose_event',
	effective_at: '2030-01-04T08:20:00Z',
	recorded_at: '2030-01-04T08:21:00Z',
	accepted_by: 'person',
	status: 'current',
	status_reason: null,
	supersedes: null,
	superseded_at: null,
	sensitivity: [],
	src: 'src-1',
	course_id: 'course-1',
	medicine: 'Synthetic ibuprofen',
	dose_state: 'taken',
	scheduled_at: '2030-01-04T08:00:00Z',
	occurred_at: '2030-01-04T08:20:00Z',
	dose: 0.5,
	unit: 'tablet',
	route: null,
	reason: null,
	note: null
};

function draftOf(row: LogRecord): Record<string, string> {
	return Object.fromEntries(
		dose.fields.map((f) => [f.name, f.type === 'datetime' ? localTime(row[f.name]) : row[f.name] == null ? '' : String(row[f.name])])
	);
}

test('a new dose sends only the filled fields', () => {
	const draft = { ...draftOf(stored), course_id: '', medicine: 'Synthetic ibuprofen', scheduled_at: '', dose: '0,5' };
	const out = body(dose, draft, null, true);
	assert.deepEqual(Object.keys(out).sort(), ['dose', 'dose_state', 'medicine', 'occurred_at', 'unit']);
	assert.equal(out.dose, 0.5, 'a decimal comma reads as a point');
});

test('a correction sends only what changed, and keeps an untouched time exactly', () => {
	const draft = { ...draftOf(stored), dose: '1', route: '' };
	assert.deepEqual(body(dose, draft, stored, true), { dose: 1 });
	const noAmount = { ...stored, dose: null };
	assert.deepEqual(body(dose, { ...draftOf(noAmount), dose: '0' }, noAmount, true), { dose: 0 });
	const cleared = { ...draftOf(stored), unit: '' };
	assert.deepEqual(body(dose, cleared, stored, true), { unit: null }, 'an emptied field clears');
});

test('a writer who may not change links never sends the link', () => {
	const draft = { ...draftOf(stored), course_id: '' };
	assert.deepEqual(body(dose, draft, stored, false), {});
	assert.ok(!('course_id' in body(dose, draftOf(stored), null, false)));
});

test('missing required fields and the field a server error names', () => {
	assert.deepEqual(missing(dose, { ...draftOf(stored), dose_state: '' }), ['dose_state']);
	assert.equal(errorField(dose, 'dose_state: unknown value "maybe" (want one of taken, skipped, unknown)'), 'dose_state');
	assert.equal(errorField(dose, 'something else went wrong'), null);
	assert.equal(errorField(dose, 'colour: unknown field'), null);
});

test('a dose is placed at when it was taken, else when it was due', () => {
	assert.equal(when(dose, stored), '2030-01-04T08:20:00Z');
	assert.equal(when(dose, { ...stored, occurred_at: null }), '2030-01-04T08:00:00Z');
});

test('every health log label is translated in every language', () => {
	const tables: Record<string, Record<string, string>> = { en: dict.en, es: dict.es, ca, de, fr, it, pt };
	const keys: string[] = [];
	for (const spec of KINDS) {
		for (const suffix of ['title', 'add', 'note', 'empty', 'untitled']) keys.push(`hl_${spec.kind}_${suffix}`);
		for (const field of spec.fields) {
			keys.push(fieldKey(spec.kind, field.name));
			for (const option of field.options ?? []) keys.push(optionKey(spec.kind, field.name, option));
		}
	}
	for (const [lang, table] of Object.entries(tables)) {
		const gaps = keys.filter((key) => !table[key]);
		assert.deepEqual(gaps, [], `${lang} lacks health log labels`);
	}
});

test('the import review shows the proposed dose without raw source content or local identifiers', () => {
	const payload = {
		projection: 'health_log', record_kind: 'dose_event',
		record: { medicine: 'Synthetic tablets', dose_state: 'skipped', course_id: 'private', fhir: { text: 'raw' }, dose: null }
	};
	assert.deepEqual(reviewFields(payload)?.fields, [
		{ name: 'medicine', value: 'Synthetic tablets' },
		{ name: 'dose_state', value: 'skipped' }
	]);
	assert.equal(reviewFields({ ...payload, projection: 'record' }), null);
});

const pregnancy = kindUi('pregnancy_episode')!;

const episode: LogRecord = {
	id: 'pregnancy-1',
	kind: 'pregnancy_episode',
	effective_at: '2030-03-01T00:00:00Z',
	recorded_at: '2030-03-20T09:00:00Z',
	accepted_by: 'person',
	status: 'current',
	status_reason: null,
	supersedes: null,
	superseded_at: null,
	sensitivity: ['reproductive'],
	src: 'src-3',
	start_on: '2030-03-01',
	start_precision: 'month',
	estimated_due_on: '2030-12-05',
	ended_on: null,
	outcome: null,
	dating_source: 'lmp',
	note: null
};

test('a pregnancy ends by a correction that sends only the end and the outcome, as dates', () => {
	const draft = Object.fromEntries(pregnancy.fields.map((f) => [f.name, episode[f.name] == null ? '' : String(episode[f.name])]));
	assert.deepEqual(body(pregnancy, { ...draft, ended_on: '2030-11-30', outcome: 'live_birth' }, episode, true), {
		ended_on: '2030-11-30',
		outcome: 'live_birth'
	});
	assert.deepEqual(missing(pregnancy, { ...draft, start_on: '', estimated_due_on: '' }), [], 'the server says which date it needs');
	assert.equal(errorField(pregnancy, 'start_on: with start_precision month, give the first day of the month (YYYY-MM-01)'), 'start_on');
	assert.equal(errorField(pregnancy, 'ended_on: required with outcome (the day the pregnancy ended)'), 'ended_on');
});

test('a pregnancy is placed at its start, else its due date, shown as a day', () => {
	assert.equal(when(pregnancy, episode), '2030-03-01');
	assert.equal(when(pregnancy, { ...episode, start_on: null }), '2030-12-05');
	assert.ok(isDay('2030-03-01'));
	assert.ok(!isDay('2030-03-01T08:20:00Z'));
	assert.equal(pregnancy.titleField, undefined, 'every record is named "Pregnancy", never by a date');
});

test('only a reader of sensitive records sees the pregnancy card, while doses need records alone', () => {
	assert.ok(!readableBy(pregnancy, ['read:records']));
	assert.ok(readableBy(pregnancy, ['read:records', 'read:sensitive']));
	assert.ok(!readableBy(pregnancy, ['read:sensitive']));
	assert.ok(readableBy(dose, ['read:records']));
	const tables: Record<string, Record<string, string>> = { en: dict.en, es: dict.es, ca, de, fr, it, pt };
	for (const [lang, table] of Object.entries(tables)) assert.ok(table.hl_sensitive_only, lang);
});

test('dose amounts retain fractional precision in the display locale', () => {
	assert.equal(amount(0.001, 'en-US'), '0.001');
	assert.equal(amount(0.125, 'es-ES'), '0,125');
});

test('nonexistent times fail and an unchanged ambiguous time keeps its instant', () => {
	const original = process.env.TZ;
	try {
		process.env.TZ = 'Europe/Madrid';
		assert.throws(() => instant('2026-03-29T02:30', null), InvalidLocalTime);
		assert.equal(instant('2026-03-29T01:30', null), '2026-03-29T00:30:00.000Z');
		const saved = '2026-10-25T01:30:24Z';
		assert.equal(instant('2026-10-25T02:30', saved), saved);
	} finally {
		if (original === undefined) delete process.env.TZ;
		else process.env.TZ = original;
	}
});

test('same-strength courses show the plan, version status and date', () => {
	const course = {
		...stored, kind: 'medication' as const, title: 'Synthetic 400 mg',
		detail: { dose_text: '1 tablet', started: '2026-03-02' }
	};
	const old = courseLabel(course, 'Replaced', 'en-US');
	const current = courseLabel({ ...course, detail: { dose_text: '2 tablets' } }, 'Current', 'en-US');
	assert.match(old, /1 tablet · 2026-03-02 · Replaced · .*2030/);
	assert.match(current, /2 tablets · Current · .*2030/);
});

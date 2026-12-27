// An Apple Health export whose birth date is one day off the profile's waits in Import & review as a
// document_identity item: both dates in the reader's language, and its words in every language.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { birthDateConfirmEdits, birthDateHold } from '../src/lib/logic/inbox.ts';
import { LANGS } from '../src/lib/i18n/tables.ts';

const held = {
	kind: 'document_identity',
	reasons: ['birth_date_one_day'],
	payload: { export_birth_date: '2001-03-08', profile_birth_date: '2001-03-09' }
};

test('a held export shows both birth dates, long, in the reader language', () => {
	assert.deepEqual(birthDateHold(held, 'en'), { export: '8 March 2001', profile: '9 March 2001', confirmable: true });
	assert.deepEqual(birthDateHold(held, 'es'), { export: '8 de marzo de 2001', profile: '9 de marzo de 2001', confirmable: true });
});

test('confirming sends the two dates the page shows, as stored', () => {
	assert.deepEqual(birthDateConfirmEdits(held), { birth_dates: { export: '2001-03-08', profile: '2001-03-09' } });
});

test('once the profile date moved two days away, the export can only be discarded', () => {
	// refreshed by a refused confirmation: 2001-03-08 in the export, 2001-03-10 on the profile now
	const far = { ...held, reasons: ['birth_date_mismatch'], payload: { export_birth_date: '2001-03-08', profile_birth_date: '2001-03-10' } };
	assert.deepEqual(birthDateHold(far, 'en'), { export: '8 March 2001', profile: '10 March 2001', confirmable: false });
	assert.equal(birthDateHold({ ...far, kind: 'job_failed' }, 'en'), null);
});

test('any other item, or one without both dates, is no held export', () => {
	assert.equal(birthDateHold({ ...held, reasons: ['identity_mismatch'] }, 'en'), null);
	assert.equal(birthDateHold({ ...held, kind: 'job_failed' }, 'en'), null);
	assert.equal(birthDateHold({ ...held, payload: { export_birth_date: '2001-03-08' } }, 'en'), null);
	assert.equal(birthDateHold({ ...held, payload: { export_birth_date: 'soon', profile_birth_date: '2001-03-09' } }, 'en'), null);
});

test('the held export words exist in every language and name both dates', () => {
	for (const l of LANGS) {
		const tb = l.table as Record<string, string>;
		for (const k of ['i2_bd_t', 'i2_bd_d', 'i2_bd_yes', 'i2_bd_discard', 'i2_bd_discard_d', 'i2_bd_far_t', 'i2_bd_far_d', 'i2_act_apple_health_birth_date_confirm']) assert.ok(tb[k], `${l.code} ${k}`);
		for (const k of ['i2_bd_d', 'i2_bd_far_d']) assert.ok(tb[k].includes('{export}') && tb[k].includes('{profile}'), `${l.code} ${k}`);
	}
	assert.equal((LANGS.find((l) => l.code === 'es')?.table as Record<string, string>).i2_bd_yes, 'Sí, es mi exportación');
});

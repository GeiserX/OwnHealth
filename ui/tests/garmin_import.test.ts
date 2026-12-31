// What a Garmin account export import shows under the uploaded file (slice 30): the files it read, the
// readings they added or that nothing was new, a pill that says when nothing came in, and the line for a
// member who may not see Wearables. A cut-short ZIP reads as its own sentence, not as an unknown file.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { exportNothing, garminReadings, exportSummary, omittedCount, rowsLeftOut } from '../src/lib/logic/garmin_import.ts';
import { fitHidden } from '../src/lib/logic/fit_import.ts';
import { errKey } from '../src/lib/logic/errors.ts';
import { dict } from '../src/lib/i18n/dict.ts';

const garmin = { files_imported: 2, gps_left_out: false, not_imported: [{ member: 'a.txt', reason: 'unsupported' }] };

test('the readings line says what came in, or that every reading was already here', () => {
	assert.deepEqual(garminReadings({ accepted: 429, skipped: 0, reasons: {}, garmin }), { key: 'i2_garmin_readings', n: 429 });
	assert.deepEqual(garminReadings({ accepted: 0, skipped: 429, reasons: { duplicate: 429 }, garmin }), { key: 'i2_garmin_nothing_new', n: 429 });
	assert.equal(garminReadings({ accepted: 0, skipped: 0, reasons: {}, garmin }), null);
	assert.equal(garminReadings(null), null);
	for (const lang of ['en', 'es'] as const) {
		for (const key of ['i2_garmin_readings', 'i2_garmin_readings_one', 'i2_garmin_nothing_new', 'i2_garmin_nothing_new_one', 'i2_garmin_nothing', 'i2_garmin_reason_limit', 'fu_k_garmin_export', 'err_zip_unreadable', 'err_zip_too_many']) {
			assert.ok((dict[lang] as Record<string, string>)[key], `${lang} ${key}`);
		}
	}
});

test('an import that read no file says nothing was imported', () => {
	const done = (files_imported: number) => ({ kind: 'import.garmin_zip', state: 'done', result: { accepted: 0, garmin: { ...garmin, files_imported } } });
	assert.equal(exportNothing(done(0)), true);
	assert.equal(exportNothing(done(2)), false);
	assert.equal(exportNothing({ kind: 'import.garmin_zip', state: 'done', result: null }), false);
	assert.equal(exportNothing({ kind: 'import.fit', state: 'done', result: { garmin: { ...garmin, files_imported: 0 } } }), false);
	assert.equal(exportNothing(undefined), false);
	assert.deepEqual(exportSummary({ garmin: { ...garmin, gps_left_out: 'yes' } }), { ...garmin, gps_left_out: false });
	assert.equal(exportSummary({ garmin: { files_imported: '2', not_imported: [] } }), null);
});

test('a hidden Garmin result gets the Wearables line, as a FIT one does', () => {
	assert.equal(fitHidden({ kind: 'import.garmin_zip', state: 'done', result: null }), true);
	assert.equal(fitHidden({ kind: 'import.garmin_zip', state: 'done', result: { garmin } }), false);
	assert.equal(fitHidden({ kind: 'import.garmin_zip', state: 'running', result: null }), false);
});

test('a ZIP whose member list cannot be read is no unknown file', () => {
	const has = (k: string) => k in dict.en;
	assert.equal(errKey(null, 'garmin.zip: this ZIP could not be read; it may be incomplete', has), 'err_zip_unreadable');
	assert.equal(errKey(null, 'garmin.zip: this ZIP holds too many files to import', has), 'err_zip_too_many');
	assert.equal(errKey(null, 'x.zip: not a PDF, image, Apple Health export, FHIR bundle or genome facts file', has), 'err_unsupported_file');
});

test('a Fitbit Takeout result reads as an archive summary and counts the rows it left out', () => {
	const fitbit = { files_imported: 2, not_imported: [{ member: 'Takeout/Fitbit/Oxygen Saturation (SpO2)/Minute SpO2 - 2024-07-04.csv', reason: 'unsupported' }], rows_left_out: 3 };
	assert.deepEqual(exportSummary({ fitbit_takeout: fitbit }), { files_imported: 2, gps_left_out: false, not_imported: fitbit.not_imported, rows_left_out: 3 });
	assert.deepEqual(exportSummary({ fitbit_takeout: { ...fitbit, rows_left_out: 0 } }), { files_imported: 2, gps_left_out: false, not_imported: fitbit.not_imported });
	assert.equal(rowsLeftOut(fitbit), 3);
	for (const v of [null, undefined, {}, { rows_left_out: 'x' }, { rows_left_out: Number.NaN }]) assert.equal(rowsLeftOut(v), 0, JSON.stringify(v));
	assert.equal(fitHidden({ kind: 'import.fitbit_takeout', state: 'done', result: null }), true);
	for (const lang of ['en', 'es'] as const) {
		for (const key of ['i2_fitbit_rows_left_out', 'i2_fitbit_rows_left_out_one', 'i2_garmin_reason_invalid_csv', 'fu_k_fitbit_takeout']) {
			assert.ok(key in dict[lang], `${lang} ${key}`);
		}
		assert.match(dict[lang].err_unsupported_file, /Fitbit Takeout/);
		assert.match(dict[lang].err_unsupported_file, /Strava/);
	}
});

test('a Strava result carries both unmatched counts and keeps the Wearables permission', () => {
	const strava = { ...garmin, rows_without_file: 2, files_without_row: 1 };
	assert.deepEqual(exportSummary({ strava }), strava);
	assert.equal(exportNothing({ kind: 'import.strava_zip', state: 'done', result: { strava: { ...strava, files_imported: 0 } } }), true);
	assert.equal(fitHidden({ kind: 'import.strava_zip', state: 'done', result: null }), true);
	const has = (key: string) => key in dict.en;
	assert.equal(errKey(null, 'strava_zip_unreadable', has), 'err_strava_zip_unreadable');
	assert.equal(errKey(null, 'strava_zip_limit', has), 'err_strava_zip_limit');
});

test('files counted past a reason list add to the total and keep their reason', () => {
	const many = { ...garmin, not_imported_more: { no_readings: 2980, bad: 'x', zero: 0, part: 1.5 } };
	const summary = exportSummary({ garmin: many });
	assert.ok(summary);
	assert.deepEqual(summary.not_imported_more, [{ reason: 'no_readings', n: 2980 }]);
	assert.equal(omittedCount(summary), 2981);
	const plain = exportSummary({ garmin });
	assert.ok(plain);
	assert.equal(plain.not_imported_more, undefined);
	assert.equal(omittedCount(plain), 1);
	// a list is no count by reason: its positions would read as reasons
	const listed = exportSummary({ garmin: { ...garmin, not_imported_more: [3] } });
	assert.ok(listed);
	assert.equal(listed.not_imported_more, undefined);
	assert.equal(omittedCount(listed), 1);
	for (const lang of ['en', 'es'] as const) {
		for (const key of ['i2_garmin_unlisted', 'i2_garmin_unlisted_one']) {
			assert.ok((dict[lang] as Record<string, string>)[key], `${lang} ${key}`);
		}
	}
});

test('a mixed Gadgetbridge database never shows as imported, even on retry', () => {
	const job = { kind: 'import.gadgetbridge', state: 'done', result: { accepted: 0, reasons: { several_people: 14 } } };
	assert.equal(exportNothing(job), true);
	assert.equal(exportNothing({ ...job, state: 'running' }), false);
	assert.equal(exportNothing({ ...job, result: null }), false);
	assert.equal(exportNothing({ ...job, result: { accepted: 0, reasons: { duplicate: 14 } } }), false);
});

// issue 682: who may not open every file of the household gets the total alone
test('a mixed Gadgetbridge database with its total alone never shows as imported', () => {
	const job = (result: unknown) => ({ kind: 'import.gadgetbridge', state: 'done', result });
	assert.equal(exportNothing(job({ total: 14, reasons: { several_people: 14 } })), true);
	assert.equal(exportNothing(job({ total: 14, reasons: {} })), false);
	assert.equal(exportNothing(job({ reasons: { several_people: 14 } })), false, 'neither a count nor a total');
});

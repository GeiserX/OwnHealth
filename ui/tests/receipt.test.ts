// The receipt of an upload (logic/receipt.ts): every file has one outcome, the entries add up to the
// counters of the server's job results, nothing counts twice, and a missing count is said, never made up.
// Synthetic results in the shape of server ownhealth-core ingest.rs (ImportSummary).
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import type { ImportItem, JobInfo } from '../src/lib/api/types.ts';
import { againWith, entriesOf, folderFiles, newsOf, nextWaiting, onScreen, OUTCOMES, receipt, refusedFiles, replaceRows, resultDoc, toAsk, withJobs, withKnownJobs, withUpload, type ReceiptInput, type Upload } from '../src/lib/logic/receipt.ts';
import { LANGS } from '../src/lib/i18n/tables.ts';

type Result = Record<string, unknown> | null;
const summary = (accepted: number, queued: number, skipped: number, reasons: Record<string, number> = {}, more: Record<string, unknown> = {}) => ({
	document_id: 'd1', accepted, queued, skipped, reasons, ...more
});
const job = (id: number, kind: string, result: Result, state: JobInfo['state'] = 'done') => ({ id, kind: 'import.' + kind, state, result }) as JobInfo;
const file = (filename: string, more: Partial<ImportItem> = {}) => ({ filename, kind: 'pdf', sha256: filename, ...more }) as ImportItem;
const row = (name: string, j: JobInfo, more: Partial<ReceiptInput> = {}): ReceiptInput => ({ item: file(name, { job_id: j.id }), job: j, ...more });

/** Every file sits in one outcome, and the entry total is the sum of its parts. */
function adds(input: ReceiptInput[]) {
	const got = receipt(input);
	assert.equal(OUTCOMES.reduce((n, o) => n + got.files[o], 0), input.length, 'every file has one outcome');
	assert.equal(got.entries.imported + got.entries.review + got.entries.skipped + got.entries.read, got.entries.total);
	return got;
}

test('the entries of every import kind add up to the counters of its job', () => {
	const kinds: [string, Record<string, unknown>][] = [
		['pdf', summary(10, 3, 1, { duplicate: 1, low_confidence: 3 })],
		['fhir_bundle', summary(6, 2, 4, { duplicate: 4, unmapped: 2 })],
		['ccda', summary(5, 1, 0, { unmapped: 9 })],
		['apple_health', summary(900, 0, 100, { duplicate: 100 })],
		['cgm_csv', summary(8, 0, 2, { below_sensor_range: 1, above_sensor_range: 1 }, { cgm_csv: { other_rows: 2 } })],
		['fit', summary(32, 0, 0, {}, { fit: { activities: 1 } })],
		['gadgetbridge', summary(20, 0, 3, { bad_time: 3 })],
		['garmin_zip', summary(34, 0, 2, { duplicate: 2, legacy_export_unreadable: 1 }, { garmin: { files_imported: 2, not_imported: [] } })],
		['strava_zip', summary(7, 0, 0, {}, { strava: { files_imported: 1, not_imported: [] } })],
		['fitbit_takeout', summary(4, 0, 0, {}, { fitbit_takeout: { files_imported: 1, not_imported: [] } })]
	];
	let total = 0;
	const input = kinds.map(([kind, r], k) => {
		const server = (r.accepted as number) + (r.queued as number) + (r.skipped as number);
		total += server;
		assert.equal(entriesOf(job(k, kind, r))?.total, server, kind);
		return row(kind, job(k, kind, r), { doc: 'doc-' + k });
	});
	const got = adds(input);
	assert.equal(got.entries.total, total);
	assert.deepEqual(got.entries, { total: 1144, imported: 1026, review: 6, skipped: 112, read: 0, out: 2 });
	assert.equal(got.unknown, 0);
});

test('rows that the result names as left out stand beside the total, never in it', () => {
	// fixtures/cgm/clarity-en-mgdl.csv has 12 rows: 8 readings, one Low, one High and 2 that are no readings
	const dexcom = summary(8, 0, 2, { below_sensor_range: 1, above_sensor_range: 1 }, { cgm_csv: { other_rows: 2 } });
	const fitbit = summary(4, 0, 0, {}, { fitbit_takeout: { files_imported: 1, not_imported: [], rows_left_out: 3 } });
	const got = adds([row('clarity.csv', job(1, 'cgm_csv', dexcom), { doc: 'd1' }), row('takeout.zip', job(2, 'fitbit_takeout', fitbit), { doc: 'd2' })]);
	assert.deepEqual(got.rows.map((r) => [r.entries!.total, r.entries!.out]), [[10, 2], [4, 3]]);
	assert.equal(got.rows[0].entries!.total + got.rows[0].entries!.out, 12);
	assert.deepEqual([got.entries.total, got.entries.out], [14, 5]);
});

test('a result without usable counters is not known, and no number stands in for it', () => {
	for (const r of [{}, { accepted: 3 }, summary(-1, 0, 0), { accepted: '3', queued: 0, skipped: 0 }, summary(1.5, 0, 0)] as Result[]) {
		const got = adds([row('a.pdf', job(1, 'pdf', r))]);
		assert.equal(got.rows[0].entries, null, JSON.stringify(r));
		assert.equal(got.rows[0].outcome, 'unseen', JSON.stringify(r));
		assert.equal(got.rows[0].note, 'rc_unknown');
		assert.deepEqual([got.unknown, got.entries.total], [1, 0]);
	}
	// an archive is stored for its preview with no import job: it is not in, new or sent again, and keeps its link
	for (const duplicate of [false, true]) {
		const stored = adds([{ item: file('a.jsonl', { kind: 'clinical_archive_jsonl', document_id: 'd9', duplicate }), doc: 'd9', open: 0 }]);
		assert.deepEqual([stored.rows[0].outcome, stored.files.imported, stored.rows[0].next], ['unseen', 0, { key: 'rc_open', href: '?doc=d9' }]);
	}
	// a device export with no readings leaves `queued` out; another kind that does so is not known
	assert.equal(entriesOf(job(1, 'garmin_zip', { accepted: 0, skipped: 0, reasons: {} }))?.total, 0);
	assert.equal(entriesOf(job(1, 'fhir_bundle', { accepted: 0, skipped: 0, reasons: {} })), null);
});

test('zeros of a run that did not read the file are no count', () => {
	const cases: [string, string, string, string | null][] = [
		['already_imported', 'pdf', 'repeated', null],
		['ocr_queued', 'pdf', 'unseen', 'rc_reading'],
		['encrypted_original', 'pdf', 'skipped', 'rc_locked'],
		['not_assigned_or_retracted', 'ccda', 'skipped', 'rc_moved'],
		['retracted', 'fit', 'skipped', 'rc_moved'],
		['moved', 'cgm_csv', 'skipped', 'rc_moved']
	];
	for (const [reason, kind, outcome, note] of cases) {
		const got = adds([row('a', job(1, kind, summary(0, 0, 0, { [reason]: 1 })))]);
		assert.deepEqual([got.rows[0].outcome, got.rows[0].note, got.rows[0].entries], [outcome, note, null], reason);
	}
	// the document of such a run is withdrawn or elsewhere: no link comes from its result
	assert.equal(resultDoc(job(1, 'fhir_bundle', summary(1, 0, 0))), 'd1');
	assert.equal(resultDoc(job(1, 'cgm_csv', summary(0, 0, 0, { moved: 1 }))), undefined);
	// an Apple Health export held for its birth date is one question, not one entry
	const held = adds([row('export.zip', job(1, 'apple_health', summary(0, 1, 0, { birth_date_one_day: 1 })), { doc: 'd1' })]);
	assert.deepEqual([held.rows[0].outcome, held.rows[0].entries], ['review', null]);
	// once answered, another job imports it or it is discarded: this job never says "imported"
	const at = (open: number) => adds([{ item: file('export.zip', { job_id: 1 }), job: job(1, 'apple_health', summary(0, 1, 0, { birth_date_one_day: 1 })), doc: 'd1', open }]).rows[0].outcome;
	assert.deepEqual([at(1), at(0)], ['review', 'unseen']);
});

for (const kind of ['fhir_bundle', 'ccda', 'apple_health'])
	test(`a file of the kind ${kind} that was imported before is a repeated file, and a retry of its first job is not`, () => {
		// the server answers a repeat with the counts of the first import and its marker
		const again = job(2, kind, summary(6, 2, 4, { duplicate: 4, already_imported: 1 }));
		const repeat = adds([row('again', again, { doc: 'd1', open: 0 })]);
		assert.deepEqual([repeat.rows[0].outcome, repeat.rows[0].entries, repeat.rows[0].note, repeat.rows[0].next], ['repeated', null, null, { key: 'rc_open', href: '?doc=d1' }]);
		assert.deepEqual([repeat.files.repeated, repeat.files.imported, repeat.entries.total, repeat.unknown], [1, 0, 0, 0]);
		// what still waits from the first import is said first
		assert.equal(adds([row('again', again, { doc: 'd1', open: 2 })]).rows[0].outcome, 'review');
		// beside a new file only the new file counts
		const both = adds([row('new', job(3, kind, summary(5, 0, 1)), { doc: 'd2', open: 0 }), row('again', again, { doc: 'd1', open: 0 })]);
		assert.deepEqual([both.files.imported, both.files.repeated, both.entries.imported, both.entries.total], [1, 1, 5, 6]);
		// a retry of the job that saved the entries gives its own counts and no marker
		const retry = adds([row('first', job(1, kind, summary(6, 2, 4, { duplicate: 4 })), { doc: 'd1', open: 0 })]);
		assert.deepEqual([retry.rows[0].outcome, retry.entries.imported, retry.entries.total], ['imported', 6, 12]);
	});

// issue 631: who may not open every file of the household gets the total alone
const total = (n: number, reasons: Record<string, number> = {}) => ({ document_id: 'd1', total: n, reasons });

for (const kind of ['fhir_bundle', 'ccda', 'apple_health'])
	test(`a file of the kind ${kind} with its total alone says how many entries were read, and nothing about them`, () => {
		const at = (r: Result, open?: number) => adds([row('a', job(1, kind, r), { doc: 'd1', open })]);
		const read = at(total(43), 0);
		assert.deepEqual(read.entries, { total: 43, imported: 0, review: 0, skipped: 0, read: 43, out: 0 });
		// imported, repeated or skipped: the total does not tell them apart, so none is said
		assert.deepEqual([read.rows[0].outcome, read.rows[0].note, read.unknown], ['unseen', null, 0]);
		assert.deepEqual(read.rows[0].next, { key: 'rc_open', href: '?doc=d1' });
		assert.equal(at(total(43)).rows[0].outcome, 'unseen', 'before the page has read the document');
		// what waits for this reader comes from the review list, not from the result
		assert.equal(at(total(43), 2).rows[0].outcome, 'review');
		// a file without entries brought nothing
		assert.equal(at(total(0), 0).rows[0].outcome, 'skipped');
		// the reasons about the file itself keep their own answer, with no number
		const cases: [string, string, string | null][] = [
			['already_imported', 'repeated', null],
			['birth_date_one_day', 'review', 'rc_unknown'],
			['encrypted_original', 'skipped', 'rc_locked'],
			['moved', 'skipped', 'rc_moved'],
			['not_assigned_or_retracted', 'skipped', 'rc_moved'],
			['retracted', 'skipped', 'rc_moved']
		];
		for (const [reason, outcome, note] of cases) {
			const got = at(total(1, { [reason]: 1 }));
			assert.deepEqual([got.rows[0].outcome, got.rows[0].note, got.rows[0].entries], [outcome, note, null], reason);
			const full = at(summary(0, 1, 0, { [reason]: 1 }));
			assert.deepEqual(got.rows, full.rows, `${reason}: the same as with every count`);
		}
	});

// issue 682: a device's file too
test('a device file with its total alone says how many readings were read, and keeps the rows left out', () => {
	const files: [string, Record<string, unknown>, number][] = [
		['fit', { fit: { activities: 1 } }, 0],
		['cgm_csv', { cgm_csv: { vendor: 'libreview', devices: [], other_rows: 2 } }, 2],
		['gadgetbridge', { gadgetbridge: { devices: ['Band'] } }, 0],
		['garmin_zip', { garmin: { files_imported: 1, not_imported: [] } }, 0],
		['strava_zip', { strava: { files_imported: 1, not_imported: [] } }, 0],
		['fitbit_takeout', { fitbit_takeout: { files_imported: 1, not_imported: [], rows_left_out: 3 } }, 3]
	];
	for (const [kind, details, out] of files) {
		const got = adds([row('a', job(1, kind, { ...total(43), ...details }), { doc: 'd1', open: 0 })]);
		assert.deepEqual(got.entries, { total: 43, imported: 0, review: 0, skipped: 0, read: 43, out }, kind);
		assert.deepEqual([got.rows[0].outcome, got.unknown], ['unseen', 0], kind);
	}
});

test('files with a total alone and files with every count add up in one receipt', () => {
	const got = adds([
		row('a.json', job(1, 'fhir_bundle', total(43)), { doc: 'd1', open: 0 }),
		row('run.fit', job(2, 'fit', summary(32, 0, 2, { duplicate: 2 })), { doc: 'd2', open: 0 })
	]);
	assert.deepEqual(got.entries, { total: 77, imported: 32, review: 0, skipped: 2, read: 43, out: 0 });
	assert.deepEqual([got.files.unseen, got.files.imported, got.unknown], [1, 1, 0]);
	// two jobs of one document count once
	const twice = adds([1, 2].map((id) => row('e' + id, job(id, 'apple_health', total(10)), { doc: 'd1', open: 0 })));
	assert.deepEqual([twice.entries.total, twice.rows[1].note], [10, 'rc_counted']);
});

test('the text pages of a PDF keep their count while its scanned pages are read by another job', () => {
	const pdf = (accepted: number, queued: number, skipped: number) => job(1, 'pdf', summary(accepted, queued, skipped, { ocr_queued: 1 }));
	const mixed = adds([row('mixed.pdf', pdf(9, 1, 0), { doc: 'd1' })]);
	assert.deepEqual(mixed.entries, { total: 10, imported: 9, review: 1, skipped: 0, read: 0, out: 0 });
	assert.deepEqual([mixed.rows[0].outcome, mixed.rows[0].note, mixed.partial, mixed.unknown], ['review', 'rc_reading', 1, 0]);
	// reviewed since: the file is in, and the note still says that its scanned pages are not counted
	const reviewed = adds([row('mixed.pdf', pdf(9, 1, 0), { doc: 'd1', open: 0 })]);
	assert.deepEqual([reviewed.rows[0].outcome, reviewed.rows[0].note, reviewed.entries.total], ['imported', 'rc_reading', 10]);
	// a scan alone counted nothing, and its result is in the document
	const scan = adds([row('scan.pdf', pdf(0, 0, 0), { doc: 'd1', open: 0 })]);
	assert.deepEqual([scan.rows[0].outcome, scan.rows[0].entries, scan.partial, scan.unknown], ['unseen', null, 0, 1]);
	assert.deepEqual(scan.rows[0].next, { key: 'rc_open', href: '?doc=d1' });
});

test('each outcome names its next step', () => {
	const pdf = (state: JobInfo['state'], r: Result = null) => job(1, 'pdf', r, state);
	const next = (input: ReceiptInput) => {
		const r = receipt([input]).rows[0];
		return [r.outcome, r.next.key, r.next.href];
	};
	assert.deepEqual(next(row('a', pdf('done', summary(2, 0, 0)), { doc: 'd1' })), ['imported', 'rc_open', '?doc=d1']);
	assert.deepEqual(next(row('a', pdf('done', summary(2, 1, 0)), { doc: 'd1' })), ['review', 'rc_go', '?doc=d1']);
	// a scan that waits for typed values: the link opens its form, not the list of rows
	assert.deepEqual(next(row('scan.jpg', pdf('done', summary(0, 1, 0, { pending_document: 1 })), { doc: 'd1', open: 1, entry: 'i1' })), ['review', 'rc_go', '?item=i1']);
	assert.deepEqual(next({ item: file('a', { duplicate: true, document_id: 'd1' }), doc: 'd1' }), ['repeated', 'rc_open', '?doc=d1']);
	assert.deepEqual(next({ item: file('a', { duplicate: true, document_id: 'd1' }), doc: 'd1', open: 2 }), ['review', 'rc_go', '?doc=d1']);
	assert.deepEqual(next({ item: file('a', { duplicate: true, document_id: 'd1' }), doc: 'd1', failedBefore: true }), ['failed', 'rc_why', '?doc=d1']);
	assert.deepEqual(next(row('a', job(1, 'gadgetbridge', summary(0, 0, 5, { several_people: 5 })), { doc: 'd1' })), ['skipped', 'rc_pick', undefined]);
	for (const state of ['failed', 'dead'] as const) assert.deepEqual(next(row('a', job(1, 'fit', null, state))), ['failed', 'rc_again', undefined], state);
	for (const state of ['queued', 'running'] as const) assert.deepEqual(next(row('a', pdf(state))), ['running', 'rc_wait', undefined], state);
	assert.deepEqual(next({ item: file('a', { job_id: null }) }), ['unseen', 'rc_docs', '/documents']);
	// the panel no longer asks for this job, so it does not say that it still runs
	assert.deepEqual(next(row('a', pdf('running'), { lost: true })), ['unseen', 'rc_docs', '/documents']);
	assert.equal(receipt([{ item: file('a', { document_id: 'd1' }), doc: 'd1', wait: true }]).rows[0].next.key, 'rc_wait');
});

test('a file waits for review while its document has open items, and no longer', () => {
	const done = job(1, 'fhir_bundle', summary(4, 2, 0));
	const at = (open?: number) => receipt([row('a.json', done, { doc: 'd1', open })]).rows[0].outcome;
	assert.deepEqual([at(undefined), at(2), at(0)], ['review', 'review', 'imported']);
});

test('an import that saved no entry never reads as imported', () => {
	const at = (kind: string, r: Result, open?: number) => {
		const got = adds([row('a', job(1, kind, r), { doc: 'd1', open })]).rows[0];
		return [got.outcome, got.next.key];
	};
	// nothing in the file, or nothing of it was taken: the document is kept and can be opened
	for (const kind of ['pdf', 'fhir_bundle', 'ccda', 'apple_health']) {
		assert.deepEqual(at(kind, summary(0, 0, 0), 0), ['skipped', 'rc_open'], kind);
		assert.deepEqual(at(kind, summary(0, 0, 3, { 'skip:no_value': 3 }), 0), ['skipped', 'rc_open'], kind);
	}
	// a device file with no reading in it: another file is the next step
	for (const kind of ['fit', 'cgm_csv', 'gadgetbridge']) assert.deepEqual(at(kind, summary(0, 0, 0), 0), ['skipped', 'rc_pick'], kind);
	assert.deepEqual(at('garmin_zip', summary(0, 0, 0, {}, { garmin: { files_imported: 1, not_imported: [] } }), 0), ['skipped', 'rc_pick']);
	// a PDF skips only rows that are stored; a FHIR bundle also skips what still waits for review elsewhere
	assert.deepEqual(at('pdf', summary(0, 0, 5, { duplicate: 2, identical_in_earlier_edition: 3 }), 0), ['repeated', 'rc_open']);
	assert.deepEqual(at('fhir_bundle', summary(0, 0, 5, { duplicate: 5 }), 0), ['skipped', 'rc_open']);
	// every item was decided, and the job cannot tell how: accepted or rejected
	assert.deepEqual(at('pdf', summary(0, 2, 0), 0), ['unseen', 'rc_open']);
	assert.deepEqual(at('pdf', summary(0, 2, 1, { duplicate: 1 }), 0), ['unseen', 'rc_open']);
	// the scanned pages of a PDF whose text rows were all known are still being read
	assert.deepEqual(at('pdf', summary(0, 0, 4, { duplicate: 4, ocr_queued: 1 }), 0), ['unseen', 'rc_open']);
	// one saved entry is enough
	assert.deepEqual(at('pdf', summary(1, 2, 3), 0), ['imported', 'rc_open']);
});

test('an item about the whole file is no entry', () => {
	for (const why of ['pending_document', 'near_duplicate']) {
		const at = (open?: number) => adds([row('scan.jpg', job(1, 'pdf', summary(0, 1, 0, { [why]: 1 })), { doc: 'd1', open })]);
		assert.deepEqual([undefined, 1, 0].map((open) => at(open).rows[0].outcome), ['review', 'review', 'unseen'], why);
		assert.deepEqual([at(0).rows[0].entries, at(0).unknown], [null, 1], why);
		// beside rows of a table it is left out of their count
		const mixed = adds([row('a.pdf', job(1, 'pdf', summary(4, 3, 0, { [why]: 1 })), { doc: 'd1' })]);
		assert.deepEqual(mixed.entries, { total: 6, imported: 4, review: 2, skipped: 0, read: 0, out: 0 }, why);
	}
	// a result that names more such items than it queued is not known
	assert.equal(entriesOf(job(1, 'pdf', summary(4, 0, 0, { near_duplicate: 1 }))), null);
});

test('a repeated file, a second answer and two files of one document count once', () => {
	const first = row('a.pdf', job(1, 'pdf', summary(10, 0, 0)), { doc: 'd1' });
	// the same PDF again in one upload: the server names the document and starts no job
	const pdf = adds([first, { item: file('a.pdf', { duplicate: true, document_id: 'd1' }), doc: 'd1' }]);
	assert.deepEqual([pdf.files.imported, pdf.files.repeated, pdf.entries.total, pdf.unknown], [1, 1, 10, 0]);
	// and one document with open rows waits once
	const open = adds([{ ...first, open: 3 }, { item: file('a.pdf', { duplicate: true, document_id: 'd1' }), doc: 'd1', open: 3 }]);
	assert.deepEqual([open.files.review, open.files.repeated], [1, 1]);
	// the same FHIR file twice: the second has no job and no document
	const fhir = adds([row('b.json', job(2, 'fhir_bundle', summary(5, 0, 0)), { doc: 'd2' }), { item: file('b.json', { job_id: null }) }]);
	assert.deepEqual([fhir.rows[1].outcome, fhir.rows[1].next.href, fhir.entries.total], ['repeated', '?doc=d2', 5]);
	// one activity as .fit and .fit.gz: two jobs, one document; whichever ends first, the count is the same
	const brought = job(3, 'fit', summary(32, 0, 0));
	const met = job(4, 'fit', summary(0, 0, 32, { duplicate: 32 }));
	for (const pair of [[brought, met], [met, brought]]) {
		const got = adds(pair.map((j, k) => row('run' + k, j, { doc: 'd1' })));
		assert.deepEqual([got.files.imported, got.files.repeated, got.entries.total, got.entries.imported], [1, 1, 32, 32]);
	}
	// what waits for review counts as brought too: the run that found it all stored takes nothing away
	const waits = job(5, 'fit', summary(0, 5, 0));
	for (const pair of [[waits, met], [met, waits]])
		assert.equal(adds(pair.map((j, k) => row('run' + k, j, { doc: 'd1' }))).entries.review, 5);
	// two jobs that both answer with the document's stored counts
	const stored = adds([1, 2].map((id) => row('e' + id, job(id, 'apple_health', summary(9, 0, 1)), { doc: 'd1' })));
	assert.deepEqual([stored.entries.total, stored.rows[1].note], [10, 'rc_counted']);
});

test('a second copy in one upload is a repeated file only once the first one is in', () => {
	const pair = (first: JobInfo) => adds([row('a.pdf', first, { doc: 'd1' }), { item: file('a.pdf', { duplicate: true, document_id: 'd1' }), doc: 'd1' }]).rows.map((r) => r.outcome);
	assert.deepEqual(pair(job(1, 'pdf', null, 'running')), ['running', 'running']);
	assert.deepEqual(pair(job(1, 'pdf', null, 'dead')), ['failed', 'failed']);
	assert.deepEqual(pair(job(1, 'pdf', summary(2, 0, 0))), ['imported', 'repeated']);
	// one button sends the file again, not two
	const fit = adds([row('run.fit', job(2, 'fit', null, 'dead')), { item: file('run.fit', { job_id: null }) }]);
	assert.deepEqual(fit.rows.map((r) => !!r.next.again), [true, false]);
});

test('a file sent again while its first job waits or runs follows that job', () => {
	const pdf = file('a.pdf', { document_id: 'd1', job_id: 1 });
	const fit = file('run.fit', { kind: 'fit', job_id: 2 });
	const answers = [file('a.pdf', { document_id: 'd1', duplicate: true }), file('run.fit', { kind: 'fit', job_id: null }), file('new.pdf', { job_id: 3 })];
	const ids = (jobs: Record<number, JobInfo>) => withKnownJobs(answers, [pdf, fit], jobs).map((i) => i.job_id);
	const running = { 1: job(1, 'pdf', null, 'running') };
	assert.deepEqual(ids(running), [1, 2, 3]);
	// so the first job decides what the receipt says of it
	const [again] = withKnownJobs(answers, [pdf, fit], running);
	const at = (j: JobInfo) => receipt([{ item: again, job: j, doc: 'd1' }]).rows[0].outcome;
	assert.deepEqual([at(running[1]), at(job(1, 'pdf', null, 'dead')), at(job(1, 'pdf', summary(2, 0, 0)))], ['running', 'failed', 'imported']);
	// an ended job changes nothing: the server's own answer stands
	assert.deepEqual(ids({ 1: job(1, 'pdf', summary(2, 0, 0)), 2: job(2, 'fit', null, 'dead') }), [undefined, null, 3]);
	// a file the panel never sent has no job to follow, and the newest job of a file wins
	assert.equal(withKnownJobs([file('other.pdf', { job_id: null })], [pdf], {})[0].job_id, null);
	assert.equal(withKnownJobs(answers, [{ ...pdf, job_id: 9 }, pdf], {})[0].job_id, 9);
	// an earlier answer that named no job does not hide the job before it
	assert.equal(withKnownJobs(answers, [{ ...pdf, job_id: null }, pdf], {})[0].job_id, 1);
	// the first job of genome facts never gets the files sent beside them now, so it says nothing about those
	const facts = file('genome-facts.json', { kind: 'genome_facts', job_id: 4 });
	assert.equal(withKnownJobs([{ ...facts, job_id: null }], [facts], {})[0].job_id, null);
});

test('a poll that answers twice, or answers one job twice, counts it once', () => {
	const done = job(1, 'pdf', summary(10, 2, 0));
	let jobs = withJobs({}, [job(1, 'pdf', null, 'running'), job(2, 'fit', summary(3, 0, 0))]);
	for (const answer of [[done, done], [done]]) jobs = withJobs(jobs, answer);
	assert.deepEqual(Object.keys(jobs), ['1', '2']);
	const got = adds(Object.values(jobs).map((j) => row('f' + j.id, j, { doc: 'doc-' + j.id })));
	assert.deepEqual([got.files.running, got.entries.total], [0, 15]);
});

test('the same export again is a repeated file; values refused for another reason are not', () => {
	const at = (reasons: Record<string, number>) => receipt([row('a', job(1, 'cgm_csv', summary(0, 0, 8, reasons)))]).rows[0].outcome;
	assert.deepEqual([at({ duplicate: 8 }), at({ duplicate: 7, bad_time: 1 })], ['repeated', 'skipped']);
});

test('"send again" replaces the failed row, so the file and its entries count once', () => {
	const items = [file('a.pdf', { job_id: 1 }), file('run.fit', { kind: 'fit', job_id: 2 })];
	const jobs: Record<number, JobInfo> = { 1: job(1, 'pdf', summary(3, 0, 0)), 2: job(2, 'fit', null, 'dead') };
	const view = (list: ImportItem[]) => adds(list.map((item) => ({ item, job: jobs[item.job_id!], doc: 'doc-' + item.filename })));
	assert.deepEqual([view(items).files.failed, view(items).entries.total], [1, 3]);
	const at = againWith(items, 1);
	assert.deepEqual(at, [1]);
	const after = replaceRows(items, at, [file('run.fit', { kind: 'fit', job_id: 5 })]);
	jobs[5] = job(5, 'fit', summary(32, 0, 0));
	const got = view(after);
	assert.deepEqual([after.length, got.files.failed, got.files.imported, got.entries.total], [2, 0, 2, 35]);
});

test('genome facts are sent again with the VCF and index that came with them, and share their outcome', () => {
	const items = [file('calls.vcf.gz', { kind: 'vcf', attached_to: 'genome_facts' }), file('report.pdf', { job_id: 7 }), file('genome-facts.json', { kind: 'genome_facts', job_id: 1 })];
	assert.deepEqual(againWith(items, 2), [0, 2]);
	assert.deepEqual(againWith(items, 1), [1]);
	const got = adds(items.map((item) => ({ item, job: item.job_id === 1 ? job(1, 'genome_facts', null, 'dead') : undefined })));
	assert.deepEqual(got.rows.map((r) => r.outcome), ['failed', 'running', 'failed']);
	// two facts files that ended differently: nothing tells whose files these are, in either order
	const vcf = { item: items[0] };
	const facts = [job(1, 'genome_facts', null, 'dead'), job(2, 'genome_facts', summary(40, 0, 0))].map((j) => ({ item: file('facts-' + j.id, { kind: 'genome_facts', job_id: j.id }), job: j }));
	for (const order of [facts, [...facts].reverse()]) assert.equal(adds([vcf, ...order]).rows[0].outcome, 'unseen');
	assert.equal(adds([vcf, facts[1]]).rows[0].outcome, 'imported');
	// a run that did not link every raw file proves the facts, not the files beside them
	for (const why of ['raw_file_missing', 'structural_facts_read_late', 'duplicate_facts_file']) {
		const got = adds([vcf, { ...facts[1], job: job(2, 'genome_facts', summary(40, 0, 0, { [why]: 1 })) }]);
		assert.deepEqual(got.rows.map((r) => r.outcome), ['unseen', 'imported'], why);
	}
	// facts with no job to follow prove nothing, and neither does a result that is kept back
	assert.equal(adds([vcf, { item: file('facts', { kind: 'genome_facts', job_id: null }) }]).rows[0].outcome, 'unseen');
	assert.equal(adds([vcf, { ...facts[1], job: job(2, 'genome_facts', null) }]).rows[0].outcome, 'unseen');
});

test('an earlier upload stays while an import is open or a file failed, and shows no file of a newer one', () => {
	const upload = (id: number, items: ImportItem[]): Upload<string> => ({ id, items, sent: items.map((i) => i.filename), archive: false, left: [], opens: true, told: 'nothing' });
	const fit = file('run.fit', { kind: 'fit', job_id: 1 });
	const shown = (list: Upload<string>[], jobs: Record<number, JobInfo>) =>
		onScreen(list.map((u) => ({ u, got: receipt(u.items.map((item) => ({ item, job: jobs[item.job_id!] }))) })), jobs).map((v) => v.u.id);
	const both = withUpload(upload(2, [file('new.pdf', { job_id: 2 })]), [upload(1, [fit])]);
	const done = { 2: job(2, 'pdf', summary(1, 0, 0)) };
	assert.deepEqual(shown(both, done), [2, 1]);
	assert.deepEqual(shown(both, { ...done, 1: job(1, 'fit', null, 'dead') }), [2, 1]);
	assert.deepEqual(shown(both, { ...done, 1: job(1, 'fit', summary(3, 0, 0)) }), [2]);
	// the newest one stays when it has settled, and so do all the open ones before it
	assert.deepEqual(shown([...both, upload(0, [file('old.fit', { job_id: 9 })])], done), [2, 1, 0]);
	// A and B, then A alone: A leaves the earlier upload, and B keeps its own file for "send again"
	const pdf = file('a.pdf', { job_id: 3 });
	const [, rest] = withUpload(upload(4, [{ ...pdf, job_id: 5 }]), [upload(3, [pdf, fit])]);
	assert.deepEqual([rest.items, rest.sent], [[fit], ['run.fit']]);
	// an answer that names no job and no repeat does not cover the file
	assert.equal(withUpload(upload(4, [{ ...fit, job_id: null }]), [upload(3, [fit])])[1].items.length, 1);
	// a file sent again keeps its upload on screen until the next upload
	const again = { ...upload(1, [fit]), opens: false };
	const settled = { ...done, 1: job(1, 'fit', summary(3, 0, 0)) };
	assert.deepEqual(shown([both[0], again], settled), [2, 1]);
	assert.deepEqual(shown(withUpload(upload(5, [file('c.pdf', { job_id: 2 })]), [again]), settled), [5]);
});

test('a VCF leaves the earlier upload only together with its genome facts', () => {
	const upload = (id: number, items: ImportItem[]): Upload<string> => ({ id, items, sent: items.map((i) => i.filename), archive: false, left: [], opens: true, told: 'nothing' });
	const vcf = file('calls.vcf.gz', { kind: 'vcf', attached_to: 'genome_facts' });
	const facts = file('genome-facts.json', { kind: 'genome_facts', job_id: 1 });
	const fit = file('run.fit', { kind: 'fit', job_id: 2 });
	const left = (answer: Partial<ImportItem>) => withUpload(upload(2, [{ ...facts, ...answer }, vcf]), [upload(1, [facts, vcf, fit])])[1].sent;
	assert.deepEqual(left({ job_id: 3 }), ['run.fit']);
	assert.deepEqual(left({ job_id: null, duplicate: true }), ['run.fit']);
	// the facts stay with the earlier upload, so "send again" there still has every file
	assert.deepEqual(left({ job_id: null }), ['genome-facts.json', 'calls.vcf.gz', 'run.fit']);
});

test('a result the server keeps back is not shown here: no number, no reason, no link to a document', () => {
	const kinds = ['fit', 'cgm_csv', 'garmin_zip', 'strava_zip', 'fitbit_takeout', 'gadgetbridge', 'pdf', 'fhir_bundle'];
	const seen = kinds.map((kind) => JSON.stringify(adds([row('a', job(1, kind, null))])));
	assert.equal(new Set(seen).size, 1, 'the receipt is the same for every kind');
	const r = receipt([row('a', job(1, 'cgm_csv', null))]).rows[0];
	assert.deepEqual([r.outcome, r.entries, r.note, r.next, r.doc], ['unseen', null, null, { key: 'rc_docs', href: '/documents' }, undefined]);
	// genome results have a page of their own: no number, no repeat and no link here
	const genome = job(1, 'genome_facts', summary(0, 2, 12, { duplicate_facts_file: 1 }));
	assert.equal(resultDoc(genome), undefined);
	const g = receipt([row('genome-facts.json', genome)]).rows[0];
	assert.deepEqual([g.outcome, g.entries, g.next.href], ['unseen', null, '/documents']);
	const taken = receipt([row('genome-facts.json', job(1, 'genome_facts', summary(12, 0, 0)))]).rows[0];
	assert.deepEqual([taken.outcome, taken.entries, taken.next.href], ['imported', null, undefined]);
});

test('the next document to review is one of this upload, then another one, never the open one', () => {
	const [a, b, c] = ['a', 'b', 'c'].map((id) => ({ id }));
	assert.equal(nextWaiting([a, b], [c], null), a);
	assert.equal(nextWaiting([a, b], [c], 'a'), b);
	assert.equal(nextWaiting([a], [a, c], 'a'), c);
	assert.equal(nextWaiting([a], [a], 'a'), null);
});

test('a chosen folder sends the genome files and lists every other one with its path', () => {
	const list = ['genome-facts.json', 'calls.vcf.gz', 'calls.vcf.gz.tbi', 'report.html', 'notes.pdf'].map((name) => ({ name, webkitRelativePath: 'alex/' + name }));
	const { files, left } = folderFiles(list);
	assert.deepEqual(files.map((f) => f.name), ['genome-facts.json', 'calls.vcf.gz', 'calls.vcf.gz.tbi']);
	assert.deepEqual(left, [{ name: 'alex/report.html', why: 'folder' }, { name: 'alex/notes.pdf', why: 'folder' }]);
	assert.equal(files.length + left.length, list.length);
});

test('a refused upload lists every file, the refused one with its reason', () => {
	const why = (names: string[], message: string) => refusedFiles(names, message).map((f) => f.why);
	assert.deepEqual(why(['a.pdf', 'notes.txt'], 'notes.txt: not a PDF, image, …'), ['batch', 'refused']);
	assert.deepEqual(why(['a', 'a: b'], 'a: b: no importer'), ['batch', 'refused']);
	// a refusal that names no file: only a file sent alone is surely the refused one
	assert.deepEqual(why(['a.pdf', 'b.pdf'], 'no name'), ['batch', 'batch']);
	assert.deepEqual(why(['a.pdf'], 'no name'), ['refused']);
});

test('every key the receipt picks at run time exists in every language', () => {
	const logic = readFileSync(new URL('../src/lib/logic/receipt.ts', import.meta.url), 'utf8');
	const keys = new Set([...[...logic.matchAll(/'(rc_[a-z_]+)'/g)].map((m) => m[1]), ...OUTCOMES.map((o) => 'rc_f_' + o), 'rc_read', 'rc_e_read']);
	assert.ok(keys.size > 15);
	for (const l of LANGS) for (const k of keys) assert.ok((l.table as Record<string, string>)[k]?.trim(), `${l.code} ${k}`);
});

test('the panel speaks once per upload: its live region stays out of the polled table', () => {
	const panel = readFileSync(new URL('../src/lib/components/pages2/UploadPanel.svelte', import.meta.url), 'utf8');
	assert.equal((panel.match(/role="status"/g) ?? []).length, 1);
	assert.doesNotMatch(panel, /aria-live/);
	assert.match(panel, /\{:else if v\?\.wait\}\{t\('rc_working'\)\}/);
});

/** One file whose job answers `states`, one after the other: after each answer, the outcome and the next step on screen,
 * whether the panel asks again, and what the page learns. */
function followed(states: JobInfo['state'][], result: Result = null) {
	const u: Upload = { id: 1, items: [file('a.pdf', { job_id: 1 })], sent: [], archive: false, left: [], opens: true, told: 'nothing' };
	return states.map((state) => {
		const jobs = { 1: job(1, 'pdf', state === 'done' ? result : null, state) };
		const news = newsOf(u, jobs);
		if (news) u.told = news;
		const { outcome, next } = receipt([{ item: u.items[0], job: jobs[1] }]).rows[0];
		return [outcome, next.key, toAsk([u], jobs).length > 0, news];
	});
}

test('a failure shows at once and is asked about until it is final: the import was saved after all', () => {
	assert.deepEqual(followed(['running', 'failed', 'done'], summary(4, 0, 0)), [
		['running', 'rc_wait', true, null],
		['failed', 'rc_again', true, 'ended'],
		['imported', 'rc_none', false, 'settled']
	]);
});

test('a failure shows at once and is asked about until it is final: its review item is there only then', () => {
	assert.deepEqual(followed(['running', 'failed', 'dead', 'dead']), [
		['running', 'rc_wait', true, null],
		['failed', 'rc_again', true, 'ended'],
		['failed', 'rc_again', false, 'settled'],
		['failed', 'rc_again', false, null]
	]);
});

test('a failure that stays without its end is a failure all the time, told once and still asked about', () => {
	const got = followed(['running', ...Array<JobInfo['state']>(40).fill('failed')]).slice(1);
	assert.deepEqual(got[0], ['failed', 'rc_again', true, 'ended']);
	for (const at of got.slice(1)) assert.deepEqual(at, ['failed', 'rc_again', true, null]);
});

test('an import with a final answer is told once, and a job of two uploads is asked about once', () => {
	assert.deepEqual(followed(['queued', 'done', 'done'], summary(1, 0, 0)).map((r) => r[3]), [null, 'settled', null]);
	const u = (id: number): Upload => ({ id, items: [file('a.pdf', { job_id: 1 }), file('b.pdf', { job_id: 2 })], sent: [], archive: false, left: [], opens: true, told: 'nothing' });
	assert.deepEqual(toAsk([u(1), u(2)], { 2: job(2, 'pdf', null, 'dead') }), [1]);
});

test('a file sent again before its failure is final keeps following that import when the server starts no other', () => {
	const known = [file('a.pdf', { job_id: 1 })];
	const answer = [file('a.pdf', { job_id: null, duplicate: true, document_id: 'd1' })];
	const at = (state: JobInfo['state']) => withKnownJobs(answer, known, { 1: job(1, 'pdf', null, state) })[0].job_id;
	assert.deepEqual([at('running'), at('failed'), at('dead'), at('done')], [1, 1, null, null]);
});

// issue 631 and the follow-up of a failure, together: the reader gets the total alone, and the import was saved after all
test('a file with its total alone follows its job from a failure to the total, and nothing of the failure stays', () => {
	const u: Upload = { id: 1, items: [file('bundle.json', { kind: 'fhir_bundle', job_id: 1 })], sent: [], archive: false, left: [], opens: true, told: 'nothing' };
	let jobs: Record<number, JobInfo> = {};
	const at = (state: JobInfo['state'], result: Result = null) => {
		jobs = withJobs(jobs, [job(1, 'fhir_bundle', result, state)]);
		const news = newsOf(u, jobs);
		if (news) u.told = news;
		const got = adds([{ item: u.items[0], job: jobs[1], doc: resultDoc(jobs[1]) }]);
		return { got, news, asks: toAsk([u], jobs) };
	};
	const none = { total: 0, imported: 0, review: 0, skipped: 0, read: 0, out: 0 };

	const running = at('running');
	assert.deepEqual([running.got.rows[0].outcome, running.got.entries, running.news, running.asks], ['running', none, null, [1]]);
	const failed = at('failed');
	assert.deepEqual([failed.got.rows[0].outcome, failed.got.entries, failed.news, failed.asks], ['failed', none, 'ended', [1]]);
	assert.deepEqual([failed.got.files.failed, failed.got.rows[0].next], [1, { key: 'rc_again', again: true }]);

	const done = at('done', total(43));
	assert.deepEqual([done.got.entries, done.got.rows[0].entries], [{ ...none, total: 43, read: 43 }, { ...none, total: 43, read: 43 }]);
	// the total does not say what became of the entries, and "send again" is gone
	assert.deepEqual([done.got.rows[0].outcome, done.got.rows[0].note, done.got.rows[0].next], ['unseen', null, { key: 'rc_open', href: '?doc=d1' }]);
	assert.deepEqual([done.got.files.failed, done.got.files.unseen, done.got.unknown], [0, 1, 0]);
	assert.deepEqual([done.news, done.asks], ['settled', []]);
});

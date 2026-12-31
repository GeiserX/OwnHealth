// The Documents page groups each file under the year of the day it counts from, the same day the Done
// picker and the timeline show.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { documentState, documentYears, scannerLayerNote, uploadStartsOpen } from '../src/lib/logic/documents.ts';
import { LANGS } from '../src/lib/i18n/tables.ts';

const doc = (id: string, collected_at: string | null, evidence_day: string | null) => ({ id, collected_at, evidence_day });

test('a report dated only by its report date sits under its year, and the undated files stay in one group', () => {
	// newest evidence first, as GET /profiles/{p}/documents sorts the list
	const rows = [
		doc('A_mamografia_solo_informe', null, '2026-11-08'),
		doc('C_mamografia', '2026-09-01T08:00:00Z', '2026-09-01'),
		doc('LabNorte_2025-07-15', '2025-07-15T08:00:00Z', '2025-07-15'),
		doc('D_sin_fecha', null, null),
		doc('scan', null, null)
	];
	assert.deepEqual(
		documentYears(rows, 'Undated').map(([y, l]) => [y, l.map((d) => d.id)]),
		[
			['2026', ['A_mamografia_solo_informe', 'C_mamografia']],
			['2025', ['LabNorte_2025-07-15']],
			['Undated', ['D_sin_fecha', 'scan']]
		]
	);
});

test('the upload panel opens once per profile, from that profile\'s own empty queue', () => {
	const shown = new Set<string>();
	const empty = (slug: string) => ({ slug, items: [] });
	const full = (slug: string) => ({ slug, items: [{ id: 'r1' }] });
	// A has nothing waiting: its panel opens once
	assert.equal(uploadStartsOpen(shown, 'robin', empty('robin'), false, false), true);
	assert.equal(uploadStartsOpen(shown, 'robin', empty('robin'), false, false), false, 'closed by the person: stays closed');
	// the switch to B runs while A's queue is still on screen: nothing is decided for B yet
	assert.equal(uploadStartsOpen(shown, 'sam', full('robin'), false, false), false);
	assert.equal(uploadStartsOpen(shown, 'sam', null, true, false), false, 'B is still loading');
	assert.equal(uploadStartsOpen(shown, 'sam', empty('sam'), false, false), true, "B's own empty queue opens B's panel");
	// back to A: decided before, so its panel does not open again
	assert.equal(uploadStartsOpen(shown, 'robin', empty('robin'), false, false), false);
	// a profile with work waiting, or a link that opens one document, keeps the panel closed
	assert.equal(uploadStartsOpen(new Set(), 'kim', full('kim'), false, false), false);
	assert.equal(uploadStartsOpen(new Set(), 'kim', empty('kim'), false, true), false);
});

// A scan that carries another tool's invisible OCR layer has the document flag `scanner_ocr_layer`,
// the list of its pages. A screen says the layer was not used, and adds that OwnHealth's OCR read the
// page only when it can tell that from the pages' own flags.
test('a document without a scanner layer flag gets no note', () => {
	assert.equal(scannerLayerNote(null), null);
	assert.equal(scannerLayerNote(undefined), null);
	assert.equal(scannerLayerNote({}), null);
	assert.equal(scannerLayerNote({ hidden_text: [1] }), null);
	assert.equal(scannerLayerNote({ scanner_ocr_layer: [] }), null);
});

test('a malformed scanner layer flag gets no note', () => {
	for (const bad of [true, 'yes', { words: 3 }, [1, '2'], [0], [1.5], [-1]])
		assert.equal(scannerLayerNote({ scanner_ocr_layer: bad }), null, JSON.stringify(bad));
});

test('the Documents list, which has no page details, only ever says the layer was not used', () => {
	assert.equal(scannerLayerNote({ scanner_ocr_layer: [1, 2] }), 'unused');
	assert.equal(scannerLayerNote({ scanner_ocr_layer: [1] }, null), 'unused');
	// a hidden-text warning on the same document does not take the note away
	assert.equal(scannerLayerNote({ hidden_text: [1], scanner_ocr_layer: [1] }), 'unused');
});

test('the full sentence needs every listed page read by OwnHealth OCR', () => {
	const read = { ocr: { engine: 'x', words: 40 } };
	const flags = { scanner_ocr_layer: [1, 3] };
	const page = (page_no: number, f: Record<string, unknown> | null | undefined) => ({ page_no, flags: f });
	assert.equal(scannerLayerNote(flags, [page(1, read), page(2, {}), page(3, read)]), 'read');
	assert.equal(scannerLayerNote(flags, [page(1, read), page(3, { scanner_ocr_layer: { words: 9 } })]), 'unused');
	assert.equal(scannerLayerNote(flags, [page(1, read)]), 'unused', 'page 3 has no details');
	assert.equal(scannerLayerNote(flags, [page(1, read), page(3, null)]), 'unused');
	assert.equal(scannerLayerNote(flags, [page(1, read), page(3, undefined)]), 'unused');
	assert.equal(scannerLayerNote(flags, []), 'unused');
	// page flags that are not an object are not a read either, and do not throw
	const odd = [{ page_no: 1, flags: read }, { page_no: 3, flags: 'ocr' as unknown as Record<string, unknown> }];
	assert.equal(scannerLayerNote(flags, odd), 'unused');
});

test('every language has both scanner layer sentences, and the full one only adds to the short one', () => {
	const en = LANGS.find((l) => l.code === 'en')!.table;
	for (const l of LANGS) {
		const short = l.table.i2_scanner_layer_unused;
		const full = l.table.i2_scanner_layer_read;
		assert.ok(short.trim() && full.trim(), l.code);
		assert.ok(full.startsWith(short) && full.length > short.length, `${l.code}: the full sentence opens with the short one`);
		assert.ok(full.includes('OwnHealth'), `${l.code}: the full sentence names whose OCR read the page`);
		if (l.code !== 'en') assert.notEqual(short, en.i2_scanner_layer_unused, `${l.code}: left in English`);
	}
});

test('both screens print the scanner layer note through the helper, apart from the warning', () => {
	const docs = readFileSync(new URL('../src/routes/documents/+page.svelte', import.meta.url), 'utf8');
	const review = readFileSync(new URL('../src/routes/import-review/+page.svelte', import.meta.url), 'utf8');
	// the list is given document flags only, so it can never claim an OCR read
	assert.match(docs, /scannerLayerNote\(d\.flags\)/);
	assert.match(docs, /i2_scanner_layer_unused/);
	assert.doesNotMatch(docs, /i2_scanner_layer_read/);
	// the review screen passes the page details, and prints whichever sentence the helper picks
	assert.match(review, /scannerLayerNote\([^)]*pages_info[^)]*\)/);
	assert.match(review, /'i2_scanner_layer_' \+/);
	// only the helper knows the flag: neither screen keys a warning, or anything else, on it
	assert.doesNotMatch(docs, /scanner_ocr_layer/);
	assert.doesNotMatch(review, /scanner_ocr_layer/);
	// on the review screen the note is its own block, next to the untrusted-text note and not inside it
	assert.match(review, /\{#if scanNote\}[^{]*<div[^>]*role="note"[^>]*>\{t\('i2_scanner_layer_' \+ scanNote\)\}<\/div>\s*\{\/if\}\s*\{#if untrusted\}/);
});

test('the review screen also shows the scanner layer note in the archive panel and on a scan waiting for values', () => {
	const review = readFileSync(new URL('../src/routes/import-review/+page.svelte', import.meta.url), 'utf8');
	// an archive PDF replaces the rows card with the archive panel: the note shows there too
	const archive = review.slice(review.indexOf('<div class="archive-panel">'), review.indexOf('{:else}', review.indexOf('<div class="archive-panel">')));
	assert.match(archive, /\{#if scanNote\}[^{]*role="note"[^>]*>\{t\('i2_scanner_layer_' \+ scanNote\)\}/);
	// with OCR off, a scan with such a layer is only a pending_document item, typed in by hand: its form says why
	const entry = review.slice(review.indexOf('{#if entering === it.id && prof}'), review.indexOf('<ManualEntry'));
	assert.match(entry, /scannerLayerNote\(summary\?\.flags, [^)]*pages_info[^)]*\)/);
	assert.match(entry, /role="note"[^>]*>\{t\('i2_scanner_layer_' \+ /);
});

// A device export whose readings a later import has to bring back (#686) carries `reading`. The job list holds the
// newest jobs that name a profile, so it never holds the job of such a reading.
test('an export that still owes its readings never says that it is imported', () => {
	assert.equal(documentState({ status: 'active', reading: 'failed' }), 'dead');
	assert.equal(documentState({ status: 'active', reading: 'queued' }), 'queued');
	// the listed job is the upload of before, done or not: the document knows better
	assert.equal(documentState({ status: 'active', reading: 'failed' }, 'done'), 'dead');
	assert.equal(documentState({ status: 'active', reading: 'queued' }, 'dead'), 'queued');
});

test('a withdrawn document and one with items to review keep their own state', () => {
	assert.equal(documentState({ status: 'retracted', open_review: 2 }, 'dead'), 'retracted');
	assert.equal(documentState({ status: 'active', open_review: 2, reading: 'failed' }, 'dead'), 'review');
});

test('a document that owes nothing shows its newest job, and is imported when that is done or unknown', () => {
	const shown = (job?: string) => documentState({ status: 'active', open_review: 0 }, job);
	assert.deepEqual(['queued', 'running', 'failed', 'dead', 'done'].map(shown), ['queued', 'running', 'dead', 'dead', 'imported']);
	assert.equal(shown(), 'imported');
});

test('the Documents page prints that state, and tells who may upload the way back', () => {
	const docs = readFileSync(new URL('../src/routes/documents/+page.svelte', import.meta.url), 'utf8');
	assert.match(docs, /\{@const docState = documentState\(d, jobs\[d\.id\]\?\.state\)\}/);
	assert.match(docs, /\{#if d\.reading === 'failed' && canWrite\}<div[^>]*>\{t\('i2_reading_failed'\)\}<\/div>\{\/if\}/);
	// nor does the pill carry the error of a job
	assert.match(docs, /title=\{d\.reading \? '' : /);
	const en = LANGS.find((l) => l.code === 'en')!.table.i2_reading_failed;
	assert.equal(en, 'The last reading of this file failed, so some of its readings can be missing. Upload the same file again.');
	for (const l of LANGS) {
		// the words have no place for a file name or a count
		for (const key of ['i2_job_queued', 'i2_job_dead', 'i2_reading_failed'] as const) assert.doesNotMatch(l.table[key] ?? '', /[{}\d]/, `${l.code}: ${key}`);
		assert.ok(l.table.i2_reading_failed?.trim(), l.code);
		if (l.code !== 'en') assert.notEqual(l.table.i2_reading_failed, en, `${l.code}: left in English`);
	}
});

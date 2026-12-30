// The receipt of an upload on /import-review, with routed answers: each file says what happened and what
// to do next, the totals add up, a failed file sent again counts once, and the next review is one click away.
import { Buffer } from 'node:buffer';
import { expect, test, type Locator, type Page } from '@playwright/test';

const A = '19c7430c-bb62-429e-b311-92286a9ca5a1';
const B = '19c7430c-bb62-429e-b311-92286a9ca5b2';
const doc = (id: string, filename: string) => ({
	id, filename, status: 'active', doc_type: 'lab_report', provider_name: 'LabNorte', collected_at: null,
	pages: 0, pages_info: [], flags: {}, mime: 'application/pdf', open_review: 1
});
const rowOf = (id: string, document_id: string, profile_id: string) => ({
	id, document_id, profile_id, kind: 'candidate_row', status: 'open', reasons: ['low_confidence'], row_conf: 0.5, created_at: '2026-09-14T08:00:00Z',
	payload: { page_no: 1, checks: [], observation: { printed_name: 'Glucose', printed_value: '92', printed_unit: 'mg/dL', value_num: '92', unit_ucum: 'mg/dL', alias_group: 'glucose' } }
});
const pdf = (name: string) => ({ name, mimeType: 'application/pdf', buffer: Buffer.from('%PDF-synthetic', 'utf8') });
const counts = (document_id: string, accepted: number, queued: number, skipped: number) => ({ document_id, accepted, queued, skipped, reasons: {} });

const reports = () => [doc(A, 'labnorte-a.pdf'), doc(B, 'labnorte-b.pdf')];
const SCAN = '19c7430c-bb62-429e-b311-92286a9ca5d5';

/** Two lab reports of Alex with one row each to review (and `scan`, a photo that waits for typed values), and an
 * open upload panel. A test may change `list` later: the page then reads the changed documents. */
async function open(page: Page, list = reports(), scan?: string) {
	const me = await (await page.request.get('/api/me')).json();
	const alex = me.profiles.find((p: { slug: string }) => p.slug === 'alex').id;
	const docs = () => list.map((d) => ({ ...d, profile_id: alex }));
	const items: object[] = [rowOf('19c7430c-bb62-429e-b311-92286a9ca5c3', A, alex), rowOf('19c7430c-bb62-429e-b311-92286a9ca5c4', B, alex)];
	const waits = { id: SCAN, document_id: scan, profile_id: alex, kind: 'pending_document', status: 'open', reasons: [], row_conf: null, created_at: '2026-09-14T08:00:00Z', payload: { pages: [1] } };
	if (scan) items.push(waits);
	await page.route(/\/api\/profiles\/alex\/documents(\?|$)/, (route) => route.fulfill({ json: { items: docs() } }));
	await page.route(/\/api\/documents\/[0-9a-f-]{36}$/, (route) => route.fulfill({ json: docs().find((d) => route.request().url().endsWith(d.id)) }));
	await page.route('**/api/review?**', (route) =>
		route.fulfill({ json: { items, open: items.length } }));
	await page.route(`**/api/review/${SCAN}`, (route) => route.fulfill({ json: waits }));
	await page.goto('/import-review?profile=alex&lang=en');
	await page.getByRole('button', { name: 'Alex Rivera', exact: true }).click();
	const upload = page.getByRole('button', { name: 'Upload', exact: true });
	if ((await upload.getAttribute('aria-expanded')) !== 'true') await upload.click();
	return page.locator('section.up');
}

/** The status of the last upload, then those of the uploads before it. The panel can hold another status, the note
 * that a feature is off. */
const receiptOf = (panel: Locator) => panel.locator('.rc-sum[role="status"]').first();
const earlierOf = (panel: Locator) => panel.locator('.rc-sum[role="status"]').nth(1);
const HEADING = 'The upload before this one:';

test('the receipt adds up, a failed file sent again counts once, and the next review is one click away', async ({ page }) => {
	const docs = reports();
	const panel = await open(page, docs);
	let sends = 0;
	await page.route('**/api/imports', (route) => {
		sends++;
		// what the page reads after the retry names the open document differently, so the answer shows on screen
		if (sends === 2) docs[1].filename = 'labnorte-b, read again.pdf';
		return route.fulfill({ json: { items: sends === 1
			? [
				{ filename: 'labnorte-a.pdf', kind: 'pdf', sha256: 'a', document_id: A, duplicate: false, job_id: 1 },
				{ filename: 'labnorte-b.pdf', kind: 'pdf', sha256: 'b', document_id: B, duplicate: false, job_id: 2 },
				{ filename: 'labnorte-a.pdf', kind: 'pdf', sha256: 'a', document_id: A, duplicate: true },
				{ filename: 'run.fit', kind: 'fit', sha256: 'r', job_id: 3 }
			]
			: [{ filename: 'run.fit', kind: 'fit', sha256: 'r', job_id: 4 }] } });
	});
	let ended = false;
	await page.route('**/api/jobs?ids=**', (route) => {
		const all = [
			{ id: 1, kind: 'import.pdf', state: ended ? 'done' : 'running', document_id: A, result: ended ? counts(A, 9, 1, 2) : null },
			{ id: 2, kind: 'import.pdf', state: ended ? 'done' : 'queued', document_id: B, result: ended ? { ...counts(B, 4, 1, 0), reasons: { ocr_queued: 1 } } : null },
			{ id: 3, kind: 'import.fit', state: ended ? 'dead' : 'queued', last_error: ended ? 'not a readable FIT file: it is cut short' : null, result: null },
			{ id: 4, kind: 'import.fit', state: 'done', result: null }
		];
		const ids = new URL(route.request().url()).searchParams.get('ids')!.split(',').map(Number);
		return route.fulfill({ json: { jobs: all.filter((j) => ids.includes(j.id)) } });
	});
	await panel.locator('input[type=file]').first().setInputFiles([pdf('labnorte-a.pdf'), pdf('labnorte-b.pdf'), pdf('labnorte-a.pdf'), pdf('run.fit')]);

	const said = receiptOf(panel);
	await expect(said).toHaveText('Importing. The totals appear here when every file has finished.');
	ended = true;
	// the repeated file is neither a second document to review nor a second count of its entries
	await expect(said).toContainText('Files: 4 · waiting for review: 2 · already imported: 1 · failed: 1');
	await expect(said).toContainText('Entries the import counted: 17 · imported: 13 · sent to review: 2 · skipped: 2');
	// the second one has scanned pages too: its text pages count, and the totals say what they leave out
	await expect(said).toContainText('files with scanned pages not in these totals: 1');
	await expect(panel.getByText('Entries the import counted: 12 · imported: 9 · sent to review: 1 · skipped: 2', { exact: true })).toBeVisible();

	// the first document is open now, so the next one is the other
	await expect(page).toHaveURL(new RegExp(`doc=${A}`));
	await panel.getByRole('link', { name: 'Next to review: labnorte-b.pdf' }).click();
	await expect(page).toHaveURL(new RegExp(`doc=${B}`));
	await expect(panel.getByRole('link', { name: 'Next to review: labnorte-a.pdf' })).toBeVisible();

	await panel.getByRole('button', { name: 'Send again' }).click();
	await expect(said).toContainText('Files: 4 · waiting for review: 2 · already imported: 1 · result not shown here: 1');
	await expect(said).toContainText('Entries the import counted: 17 ');
	expect(sends).toBe(2);
	// the page reads its lists again: once the new answer is on screen, the document that was open is still open
	const picker = page.locator('select').filter({ has: page.locator(`option[value="${B}"]`) });
	await expect(picker.locator('option:checked')).toHaveText('labnorte-b, read again.pdf');
	await expect(picker).toHaveValue(B);
	await expect(page).toHaveURL(new RegExp(`doc=${B}`));
	await expect(panel.getByRole('link', { name: 'Next to review: labnorte-a.pdf' })).toBeVisible();
	// the reader may not see wearables: the sentence of before, and no link to a document
	await expect(panel.getByText('What this file brought is shared only with people who can see Wearables.')).toBeVisible();
	await expect(panel.getByRole('link', { name: 'run.fit' })).toHaveCount(0);
});

// issue 631: who may not open every file of the household gets the total of such an import alone
test('a file with its total alone says how many entries were read, and the totals name them as a part of their own', async ({ page }) => {
	const panel = await open(page);
	let csv: object = { accepted: 18, skipped: 2 };
	let sends = 0;
	await page.route('**/api/imports', (route) => {
		sends++;
		return route.fulfill({ json: { items: [
			{ filename: 'bundle.json', kind: 'fhir_bundle', sha256: 'f' + sends, document_id: A, duplicate: false, job_id: 2 * sends - 1 },
			{ filename: 'sensor.csv', kind: 'libreview_csv', sha256: 'c' + sends, duplicate: false, job_id: 2 * sends }
		] } });
	});
	await page.route('**/api/jobs?ids=**', (route) => {
		const ids = new URL(route.request().url()).searchParams.get('ids')!.split(',').map(Number);
		return route.fulfill({ json: { jobs: ids.map((id) => id % 2
			? { id, kind: 'import.fhir_bundle', state: 'done', document_id: A, result: { document_id: A, total: 43, reasons: {} } }
			: { id, kind: 'import.cgm_csv', state: 'done', result: { queued: 0, reasons: {}, ...csv } }) } });
	});
	const pick = panel.locator('input[type=file]').first();
	const said = receiptOf(panel);
	await pick.setInputFiles([pdf('bundle.json'), pdf('sensor.csv')]);
	await expect(said).toContainText('Entries the import counted: 63 · imported: 18 · skipped: 2 · no breakdown here: 43');
	await expect(panel.getByText('Entries read: 43', { exact: true })).toBeVisible();

	// rows that the other file left out are still told
	csv = { accepted: 0, skipped: 0, cgm_csv: { other_rows: 5 } };
	await pick.setInputFiles([pdf('bundle.json'), pdf('sensor.csv')]);
	await expect(said).toContainText('Entries the import counted: 43 · no breakdown here: 43 · rows left out, not in this count: 5');
});

test('a refused upload lists every file with its reason and says nothing was stored', async ({ page }) => {
	const panel = await open(page);
	await page.route('**/api/imports', (route) => route.fulfill({ status: 415, json: { detail: {
		code: 'unsupported_file', message: 'notes.bin: not a PDF, image, Apple Health export, FHIR bundle or genome facts file'
	} } }));
	await panel.locator('input[type=file]').first().setInputFiles([pdf('labnorte-a.pdf'), pdf('notes.bin')]);
	await expect(panel.getByText('Nothing from this upload was stored. Files: 2 · left out: 2')).toBeVisible();
	await expect(panel.getByRole('listitem').filter({ hasText: 'labnorte-a.pdf' })).toContainText('another file of this upload was refused');
	await expect(panel.getByRole('listitem').filter({ hasText: 'notes.bin' })).toContainText('This file type is not supported');
});

test('after a refused upload the receipt of the one before it stands under its own heading', async ({ page }) => {
	const panel = await open(page);
	let sends = 0;
	await page.route('**/api/imports', (route) => {
		sends++;
		return sends === 2
			? route.fulfill({ status: 415, json: { detail: { code: 'unsupported_file', message: 'notes.bin: no importer' } } })
			: route.fulfill({ json: { items: [{ filename: 'labnorte-a.pdf', kind: 'pdf', sha256: 'a' + sends, document_id: A, duplicate: false, job_id: sends }] } });
	});
	await page.route('**/api/jobs?ids=**', (route) => {
		const id = Number(new URL(route.request().url()).searchParams.get('ids'));
		return route.fulfill({ json: { jobs: [{ id, kind: 'import.pdf', state: 'done', document_id: A, result: counts(A, 9, 1, 2) }] } });
	});
	const pick = panel.locator('input[type=file]').first();
	const said = receiptOf(panel);
	await pick.setInputFiles([pdf('labnorte-a.pdf')]);
	await expect(said).toContainText('Files: 1 · waiting for review: 1');
	await expect(panel.getByText(HEADING)).toHaveCount(0);
	await pick.setInputFiles([pdf('notes.bin')]);
	await expect(panel.getByText('Nothing from this upload was stored. Files: 1 · left out: 1')).toBeVisible();
	await expect(panel.getByText(HEADING)).toBeVisible();
	await expect(said).toBeEmpty();
	await expect(earlierOf(panel)).toContainText(/^Files: 1 · waiting for review: 1/);
	await pick.setInputFiles([pdf('labnorte-a.pdf')]);
	await expect(said).toContainText(/^Files: 1 · waiting for review: 1/);
	await expect(panel.getByText(HEADING)).toHaveCount(0);
});

test('a file sent again while its first import runs takes the outcome of that import', async ({ page }) => {
	const panel = await open(page);
	let sends = 0;
	await page.route('**/api/imports', (route) => {
		sends++;
		return route.fulfill({ json: { items: sends === 1
			? [{ filename: 'labnorte-a.pdf', kind: 'pdf', sha256: 'a', document_id: A, duplicate: false, job_id: 1 }]
			: [{ filename: 'labnorte-a.pdf', kind: 'pdf', sha256: 'a', document_id: A, duplicate: true }, { filename: 'run.fit', kind: 'fit', sha256: 'r', job_id: 2 }] } });
	});
	let ended = false;
	await page.route('**/api/jobs?ids=**', (route) => {
		const all = [
			{ id: 1, kind: 'import.pdf', state: ended ? 'dead' : 'running', last_error: null, document_id: A, result: null },
			{ id: 2, kind: 'import.fit', state: 'done', result: null }
		];
		const ids = new URL(route.request().url()).searchParams.get('ids')!.split(',').map(Number);
		return route.fulfill({ json: { jobs: all.filter((j) => ids.includes(j.id)) } });
	});
	const pick = panel.locator('input[type=file]').first();
	const said = receiptOf(panel);
	await pick.setInputFiles([pdf('labnorte-a.pdf')]);
	await expect(said).toHaveText('Importing. The totals appear here when every file has finished.');
	await pick.setInputFiles([pdf('labnorte-a.pdf'), pdf('run.fit')]);
	// the second answer is on screen before the first import ends
	await expect(panel.getByText('run.fit', { exact: true })).toBeVisible();
	await expect(said).toHaveText('Importing. The totals appear here when every file has finished.');
	ended = true;
	await expect(said).toContainText('Files: 2 · failed: 1 · result not shown here: 1');
	await expect(panel.getByText('Already imported', { exact: true })).toHaveCount(0);
});

test('an upload that still runs stays below a newer one, and its failed file can be sent again', async ({ page }) => {
	const panel = await open(page);
	const answers = [
		{ filename: 'run.fit', kind: 'fit', sha256: 'r', job_id: 1 },
		{ filename: 'labnorte-a.pdf', kind: 'pdf', sha256: 'a', document_id: A, duplicate: false, job_id: 2 },
		{ filename: 'run.fit', kind: 'fit', sha256: 'r', job_id: 3 }
	];
	let release!: () => void;
	const held = new Promise<void>((resolve) => { release = resolve; });
	await page.route('**/api/imports', async (route) => {
		const answer = answers.shift();
		if (!answers.length) await held;
		await route.fulfill({ json: { items: [answer] } });
	});
	let ended = false;
	await page.route('**/api/jobs?ids=**', (route) => {
		const all = [
			{ id: 1, kind: 'import.fit', state: ended ? 'dead' : 'running', last_error: ended ? 'not a readable FIT file: it is cut short' : null, result: null },
			{ id: 2, kind: 'import.pdf', state: 'done', document_id: A, result: counts(A, 9, 1, 2) },
			{ id: 3, kind: 'import.fit', state: 'done', result: null }
		];
		const ids = new URL(route.request().url()).searchParams.get('ids')!.split(',').map(Number);
		return route.fulfill({ json: { jobs: all.filter((j) => ids.includes(j.id)) } });
	});
	const pick = panel.locator('input[type=file]').first();
	const said = receiptOf(panel);
	await pick.setInputFiles([pdf('run.fit')]);
	await expect(said).toHaveText('Importing. The totals appear here when every file has finished.');
	await pick.setInputFiles([pdf('labnorte-a.pdf')]);
	// the report is finished and open while the first file still runs, each with its own totals
	await expect(said).toContainText(/^Files: 1 · waiting for review: 1/);
	await expect(page).toHaveURL(new RegExp(`doc=${A}`));
	await expect(panel.getByText(HEADING)).toBeVisible();
	await expect(earlierOf(panel)).toHaveText('Importing. The totals appear here when every file has finished.');
	ended = true;
	await expect(earlierOf(panel)).toContainText('Files: 1 · failed: 1');
	await expect(panel.getByText('This FIT file is cut short, so it cannot be read.')).toBeVisible();
	await expect(said).toContainText(/^Files: 1 · waiting for review: 1/);
	await panel.getByRole('button', { name: 'Send again' }).click();
	// only the upload of that file says that it is on its way: the totals of the newer one are not read out again
	await expect(earlierOf(panel)).toHaveText('Uploading…');
	await expect(said).toContainText(/^Files: 1 · waiting for review: 1/);
	release();
	// the answer and the focus stay there until the next upload
	await expect(earlierOf(panel)).toContainText('Files: 1 · result not shown here: 1');
	await expect(earlierOf(panel)).toBeFocused();
	await expect(panel.getByText(HEADING)).toBeVisible();
	await expect(said).toContainText(/^Files: 1 · waiting for review: 1/);
	expect(answers).toEqual([]);
});

test('"Go to review" opens the form of a scan that waits for typed values', async ({ page }) => {
	const P = '19c7430c-bb62-429e-b311-92286a9ca5e6';
	const panel = await open(page, [...reports(), { ...doc(P, 'scan.jpg'), mime: 'image/jpeg' }], P);
	await page.route('**/api/imports', (route) => route.fulfill({ json: { items: [{ filename: 'scan.jpg', kind: 'image', sha256: 's', document_id: P, duplicate: false, job_id: 1 }] } }));
	await page.route('**/api/jobs?ids=**', (route) => route.fulfill({ json: { jobs: [
		{ id: 1, kind: 'import.pdf', state: 'done', document_id: P, result: { ...counts(P, 0, 1, 0), reasons: { pending_document: 1 } } }
	] } }));
	await panel.locator('input[type=file]').first().setInputFiles([pdf('scan.jpg')]);
	await expect(page).toHaveURL(new RegExp(`doc=${P}`));
	await expect(page.locator('.entry')).toHaveCount(0);
	await panel.getByRole('link', { name: 'Go to review' }).click();
	await expect(page).toHaveURL(new RegExp(`item=${SCAN}`));
	await expect(page.locator('.entry')).toBeVisible();
	// after another document the same link opens the form again
	await page.locator('.entry').getByRole('button', { name: 'Cancel' }).click();
	await expect(page.locator('.entry')).toHaveCount(0);
	await page.getByRole('combobox', { name: 'Document', exact: true }).selectOption(B);
	await expect(page).toHaveURL(new RegExp(`doc=${B}`));
	await panel.getByRole('link', { name: 'Go to review' }).click();
	await expect(page).toHaveURL(new RegExp(`item=${SCAN}`));
	await expect(page.locator('.entry')).toBeVisible();
});

for (const end of ['done', 'dead', 'failed'] as const) {
	test(`a file whose job says failed shows that at once and then its final answer: ${end}`, async ({ page }) => {
		const panel = await open(page);
		await page.route('**/api/imports', (route) => route.fulfill({ json: { items: [{ filename: 'run.pdf', kind: 'pdf', sha256: 'r', job_id: 1 }] } }));
		let state: 'running' | 'failed' | 'done' | 'dead' = 'running';
		let asked = 0;
		await page.route('**/api/jobs?ids=**', (route) => {
			asked++;
			const last_error = state === 'failed' || state === 'dead' ? 'synthetic failure' : null;
			return route.fulfill({ json: { jobs: [{ id: 1, kind: 'import.pdf', state, last_error, result: state === 'done' ? counts(A, 4, 0, 0) : null }] } });
		});
		// the state of the job at each time the page read the review total
		const totals: string[] = [];
		page.on('request', (r) => { if (new URL(r.url()).pathname === '/api/me') totals.push(state); });
		await panel.locator('input[type=file]').first().setInputFiles([pdf('run.pdf')]);
		const said = receiptOf(panel);
		await expect(said).toHaveText('Importing. The totals appear here when every file has finished.');
		state = 'failed';
		await expect(said).toContainText('Files: 1 · failed: 1');
		await expect.poll(() => totals).toContain('failed');
		const before = asked;
		state = end;
		if (end === 'done') await expect(said).toContainText('Entries the import counted: 4 · imported: 4');
		if (end === 'failed') {
			await expect.poll(() => asked, { timeout: 15_000 }).toBeGreaterThan(before + 2);
			// told once, and never as an import that still runs
			expect(totals.filter((s) => s === 'failed')).toHaveLength(1);
			await expect(said).toContainText('Files: 1 · failed: 1');
			return;
		}
		await expect.poll(() => totals).toContain(end);
		await expect(panel.getByRole('button', { name: 'Send again' })).toHaveCount(end === 'dead' ? 1 : 0);
		// the answer is final: no more questions
		const last = asked;
		await page.waitForTimeout(5000); // two and a half poll periods
		expect(asked).toBe(last);
	});
}

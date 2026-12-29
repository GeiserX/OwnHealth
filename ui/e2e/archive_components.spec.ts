import { Buffer } from 'node:buffer';
import { expect, test, type Page } from '@playwright/test';
import { mark, marked, noteShown } from './sign_in';

const docId = '19c7430c-bb62-429e-b311-92286a9ca5e1';
const documentName = 'Synthetic component report.pdf';
const document = {
	id: docId, filename: documentName, status: 'active', doc_type: 'lab_report', flags: { archive_source: true, reviewed_ingest: true },
	pages: 0, pages_info: [], mime: 'application/pdf', open_review: 0
};

/** A promise and its release, to keep an answer back. */
function gate() {
	let release!: () => void;
	const held = new Promise<void>((resolve) => { release = resolve; });
	return { held, release };
}

test('ArchiveReview identifies each link and submits the selected match', async ({ page, request }) => {
	const me = await (await request.get('/api/me')).json();
	const profile = me.profiles.find((p: { slug: string }) => p.slug === 'alex');
	const record = { label: 'Glucose', value: '92', unit: 'mg/dL', date: '2026-09-14', detail: null };
	const facts = { first: { ...record, id: 'first' }, second: { ...record, id: 'second', value: '93' } };
	const matches = ['first', 'second', 'missing'].map((id) => ({ id, exact: true }));
	let accepted = false;
	await page.route(`**/api/documents/${docId}`, route => route.fulfill({ json: { ...document, profile_id: profile.id } }));
	await page.route(`**/api/documents/${docId}/archive`, async route => {
		if (route.request().method() === 'POST') {
			expect(route.request().postDataJSON()).toEqual({ version: 'preview', key: 'row', target: 'second', as: me.user.id });
			accepted = true;
			await route.fulfill({ json: { accepted: 1 } });
			return;
		}
		await route.fulfill({ json: { version: 'preview', facts, rows: accepted ? [] : [{
			key: 'row', line: 2, kind: 'observation', ...record, matches, outcome: 'ambiguous',
			reasons: [], page: 1, document_id: docId, can_edit: false
		}] } });
	});
	await page.goto(`/import-review?lang=en&doc=${docId}`);
	const section = page.getByRole('region', { name: 'Review archive' });
	const toggle = section.getByRole('button', { name: 'Glucose Needs a closer look' });
	await toggle.click();
	const controls = await toggle.getAttribute('aria-controls');
	expect(controls).toBeTruthy();
	await expect(page.locator(`[id="${controls}"]`)).toBeVisible();
	await expect(section.getByRole('button', { name: /Link this source to record 1, Glucose.*92 mg\/dL.*2026-09-14/ })).toBeVisible();
	await expect(section.getByRole('button', { name: /Link this source to record/ })).toHaveCount(2);
	await section.getByRole('button', { name: /Link this source to record 2, Glucose.*93 mg\/dL.*2026-09-14/ }).click();
	await expect(section.getByText('Rows accepted: 1', { exact: true })).toBeVisible();
	await expect(section.getByText('There are no archive rows to review for this file.')).toBeVisible();
});

test.describe('an answer in flight', () => {
	// The page route must hold the page itself, also when the share target worker would claim the tab.
	test.use({ serviceWorkers: 'block' });

	test('an archive approval from the page of another account stores nothing, reads nothing more, and the page loads again', async ({ page, request }) => {
		const me = await (await request.get('/api/me')).json();
		const profile = me.profiles.find((p: { slug: string }) => p.slug === 'alex');
		const record = { label: 'Glucose', value: '92', unit: 'mg/dL', date: '2026-09-14', detail: null };
		const [answer, asked, load] = [gate(), gate(), gate()];
		let signedIn: string = me.user.id;
		const stored: string[] = [];
		let sent = 0;
		let reads = 0;
		await page.route(`**/api/documents/${docId}`, route => route.fulfill({ json: { ...document, profile_id: profile.id } }));
		await page.route(`**/api/documents/${docId}/archive`, async route => {
			if (route.request().method() === 'POST') {
				const { as } = route.request().postDataJSON();
				sent += 1;
				await answer.held;
				if (as !== signedIn) return route.fulfill({ status: 409, json: { detail: { code: 'another_account', message: 'refused' } } });
				stored.push(as);
				return route.fulfill({ json: { accepted: 1 } });
			}
			reads += 1;
			return route.fulfill({ json: { version: 'preview', facts: { first: { ...record, id: 'first' } }, rows: stored.length ? [] : [{
				key: 'row', line: 2, kind: 'observation', ...record, matches: [{ id: 'first', exact: true }], outcome: 'exact',
				reasons: [], page: 1, document_id: docId, can_edit: false
			}] } });
		});
		await page.goto(`/import-review?lang=en&doc=${docId}`);
		const section = page.getByRole('region', { name: 'Review archive' });
		const accept = section.locator('button.pri');
		await expect(accept).toBeEnabled();
		await mark(page);
		await accept.click();
		await expect.poll(() => sent).toBe(1);
		await expect(accept).toBeDisabled();
		// somebody else signs in, in another tab
		signedIn = '7a0c1d52-3b1e-4c58-9a55-0f6f3e6b7a09';
		await page.route('**/api/me', route => route.fulfill({ json: { ...me, user: { ...me.user, id: signedIn } } }));
		// The page is held while it loads again, so what the old one still reads is counted. Playwright gets no answer from the page then.
		await page.route((at) => at.pathname === '/import-review', async route => {
			asked.release();
			await load.held;
			await route.fallback();
		});
		const before = reads;
		const card = '[aria-label="Review archive"]';
		const shown = await noteShown(page, { error: `${card} [role="alert"]`, off: `${card} button.pri:disabled` });
		answer.release();
		await asked.held;
		await new Promise((done) => setTimeout(done, 500)); // no page.waitForTimeout: Playwright can ask the held page for its trace
		expect(reads).toBe(before);
		const again = page.waitForEvent('load');
		load.release();
		await again;
		expect(await marked(page)).toBe(false);
		const only = { error: 0, off: 1 };
		expect(await shown()).toEqual({ most: only, last: only });
		await expect(accept).toBeEnabled();
		expect([sent, stored]).toEqual([1, []]);
		// what they accept now is theirs
		await accept.click();
		await expect(section.getByText('Rows accepted: 1', { exact: true })).toBeVisible();
		expect(stored).toEqual([signedIn]);
	});
});

test('DocumentFacts retries a failed load and shows the accepted page link', async ({ page }) => {
	let attempts = 0;
	await page.route('**/api/profiles/alex/documents?**', route => route.fulfill({ json: { items: [document] } }));
	await page.route(`**/api/documents/${docId}/facts`, async route => {
		if (++attempts === 1) {
			await route.fulfill({ status: 503, json: { detail: 'Synthetic service failure' } });
		} else {
			await route.fulfill({ json: { facts: [{
				id: 'fact', kind: 'observation', label: 'Glucose', value: '92', unit: 'mg/dL', saved_cmp: null, saved_value: '92',
				saved_unit: 'mg/dL', src_id: 'source', page: 2
			}] } });
		}
	});
	await page.goto('/documents?lang=en');
	await page.getByRole('textbox', { name: 'Search the text of every document…' }).fill('synthetic');
	await page.getByRole('textbox', { name: 'Search the text of every document…' }).press('Enter');
	await page.getByRole('row').filter({ hasText: documentName }).getByRole('button', { name: 'Accepted facts' }).click();
	const section = page.getByRole('region', { name: 'Accepted facts' });
	await expect(section.getByRole('alert')).toBeVisible();
	await section.getByRole('button', { name: 'Refresh preview' }).click();
	await expect(section.getByRole('alert')).toHaveCount(0);
	await expect(section.getByText(/Glucose.*92.*mg\/dL/)).toBeVisible();
	await expect(section.getByRole('link', { name: 'Open page 2' })).toHaveAttribute('href', `/api/documents/${docId}/file#page=2`);
});

test('DocumentFacts shows the saved reading and labels a different print', async ({ page }) => {
	const fact = { kind: 'observation', label: 'Glucose', saved_cmp: null, saved_unit: 'mg/dL', src_id: 'source', page: 1 };
	await page.route('**/api/profiles/alex/documents?**', route => route.fulfill({ json: { items: [document] } }));
	await page.route(`**/api/documents/${docId}/facts`, route => route.fulfill({ json: { facts: [
		{ ...fact, id: 'edited', value: '92', unit: 'mg/dL', saved_value: '94' },
		{ ...fact, id: 'limit', label: 'Ferritin', value: '<5', unit: 'mg/dL', saved_cmp: '<', saved_value: '5' },
		{ ...fact, id: 'cited', label: 'Sodium', value: null, unit: null, saved_value: '140', saved_unit: 'mmol/L' }
	] } }));
	await page.goto('/documents?lang=en');
	await page.getByRole('textbox', { name: 'Search the text of every document…' }).fill('synthetic');
	await page.getByRole('textbox', { name: 'Search the text of every document…' }).press('Enter');
	await page.getByRole('row').filter({ hasText: documentName }).getByRole('button', { name: 'Accepted facts' }).click();
	const section = page.getByRole('region', { name: 'Accepted facts' });
	await expect(section.getByText(/Glucose · 94 mg\/dL · Printed: 92 mg\/dL/)).toBeVisible();
	// The saved comparator stays with its number, and a page that only corroborates shows no print.
	await expect(section.getByRole('listitem').filter({ hasText: 'Ferritin' })).toHaveText(/^Lab reading · Ferritin · <5 mg\/dL\s*Open page 1$/);
	await expect(section.getByRole('listitem').filter({ hasText: 'Sodium' })).toHaveText(/^Lab reading · Sodium · 140 mmol\/L\s*Open page 1$/);
});

for (const mime of ['application/pdf', 'image/png']) {
	test(`the row editor still saves a reviewed ${mime} outside the clinical archive`, async ({ page }) => {
		const itemId = '19c7430c-bb62-429e-b311-92286a9ca5e2';
		const ordinary = { ...document, mime, flags: { reviewed_ingest: true } };
		const candidate = {
			id: itemId, document_id: docId, kind: 'candidate_row', status: 'open', seen: 'v1:synthetic',
			reasons: [], row_conf: 0.94, payload: { observation: {
				printed_name: 'Glucose', printed_value: '92', printed_unit: 'mg/dL',
				value_num: '92', unit_ucum: 'mg/dL', alias_group: 'glucose'
			} }
		};
		let accepted = false;
		await page.route(`**/api/documents/${docId}`, route => route.fulfill({ json: ordinary }));
		await page.route('**/api/profiles/alex/documents**', route => route.fulfill({ json: { items: [ordinary] } }));
		await page.route('**/api/review?**', route => route.fulfill({ json: {
			items: accepted ? [] : [candidate], open: Number(!accepted)
		} }));
		await page.route(`**/api/review/${itemId}/accept`, route => {
			expect(route.request().postDataJSON()).toEqual({ kind: 'candidate_row', day: null, edits: { value_num: '94.5' }, seen: 'v1:synthetic', as: expect.any(String) });
			accepted = true;
			return route.fulfill({ json: { id: itemId, status: 'accepted', result_ids: [] } });
		});
		await page.goto(`/import-review?lang=en&doc=${docId}`);
		await expect(page.locator('.dochd').getByText(documentName, { exact: true })).toBeVisible();
		const row = page.locator(`[data-row="${itemId}"]`);
		await row.getByRole('button', { name: 'Edit', exact: true }).click();
		const value = row.getByRole('textbox', { name: 'Value', exact: true });
		const save = row.getByRole('button', { name: 'Save and accept' });
		await value.fill('invalid');
		await save.click();
		await expect(row.getByRole('alert')).toHaveText('Type a number, with a point or a comma for decimals.');
		await value.fill('94,5');
		await save.click();
		await expect(row).toHaveCount(0);
		expect(accepted).toBe(true);
	});
}

test('archive review can reject a spurious PDF row and reload the queue', async ({ page, request }) => {
	const me = await (await request.get('/api/me')).json();
	const profile = me.profiles.find((p: { slug: string }) => p.slug === 'alex');
	const key = '19c7430c-bb62-429e-b311-92286a9ca5e2';
	let rejected = false;
	let queueAfterReject = false;
	await page.route(`**/api/documents/${docId}`, route => route.fulfill({ json: { ...document, profile_id: profile.id } }));
	await page.route('**/api/review?**', route => {
		queueAfterReject ||= rejected;
		return route.fulfill({ json: { items: [], open: 0 } });
	});
	await page.route(`**/api/review/${key}/reject`, route => {
		rejected = true;
		return route.fulfill({ json: { id: key, status: 'rejected' } });
	});
	await page.route(`**/api/documents/${docId}/archive`, route => route.fulfill({ json: {
		version: 'preview', facts: {}, rows: rejected ? [] : [{
			key, line: null, kind: 'observation', label: 'Glucose', value: '92', unit: 'mg/dL',
			date: '2026-09-14', detail: null, matches: [], outcome: 'unmatched', reasons: [],
			page: 1, document_id: docId, can_edit: false
		}]
	} }));
	await page.goto(`/import-review?lang=en&doc=${docId}`);
	const section = page.getByRole('region', { name: 'Review archive' });
	await section.getByRole('button', { name: /Glucose/ }).click();
	await section.getByRole('button', { name: 'Reject', exact: true }).click();
	await section.getByRole('textbox', { name: 'Reason', exact: true }).fill('Synthetic extraction error');
	await section.getByRole('button', { name: 'Reject', exact: true }).click();
	await expect(section.getByText('There are no archive rows to review for this file.')).toBeVisible();
	await expect.poll(() => queueAfterReject).toBe(true);
});

test('archive review keeps the file available to a viewer', async ({ page, request }) => {
	const me = await (await request.get('/api/me')).json();
	const profile = me.profiles.find((p: { slug: string }) => p.slug === 'alex');
	await page.route('**/api/me', route => route.fulfill({ json: {
		...me, profiles: [{ ...profile, role: 'viewer', archive_intake: false, scopes: ['read:labs'] }]
	} }));
	await page.route(`**/api/documents/${docId}`, route => route.fulfill({ json: { ...document, profile_id: profile.id, pages: 1, pages_info: [{ page_no: 1, width_pt: 612, height_pt: 792 }] } }));
	await page.route(`**/api/documents/${docId}/archive`, route => route.fulfill({ status: 404, json: {} }));
	await page.goto(`/import-review?lang=en&doc=${docId}`);
	await expect(page.locator('.dochd').getByText(documentName, { exact: true })).toBeVisible();
	await expect(page.locator('.dochd').getByRole('button', { name: /^Zoom/ })).toBeVisible();
	await expect(page.getByRole('region', { name: 'Review archive' })).toHaveCount(0);
});

test('archive file picker lists only supported image types', async ({ page }) => {
	await page.goto('/import-review?lang=en');
	await page.getByRole('button', { name: 'Upload', exact: true }).click();
	const [chooser] = await Promise.all([
		page.waitForEvent('filechooser'),
		page.getByRole('button', { name: 'Upload clinical archive' }).click()
	]);
	const accept = (await chooser.element().getAttribute('accept'))?.split(',') ?? [];
	expect(accept).toEqual(expect.arrayContaining(['.png', '.jpg', '.jpeg', '.heic', '.heif']));
	expect(accept).not.toContain('image/*');
});

async function uploadSidecar(page: Page) {
	await page.goto('/import-review?lang=en');
	await page.getByRole('button', { name: 'Upload', exact: true }).click();
	await page.locator('input[accept*=".jsonl"]').setInputFiles([
		{ name: 'source.pdf', mimeType: 'application/pdf', buffer: Buffer.from('%PDF-synthetic', 'utf8') },
		{ name: 'synthetic.jsonl', mimeType: 'application/x-ndjson', buffer: Buffer.from('{}\n', 'utf8') }
	]);
	await expect(page.getByText('synthetic.jsonl', { exact: true })).toBeVisible();
}

test('a sidecar link waits for the PDF job from the same upload', async ({ page }) => {
	let done = false;
	await page.route('**/api/imports', route => route.fulfill({ json: { items: [
		{ filename: 'source.pdf', kind: 'pdf', sha256: 'source', job_id: 744 },
		{ filename: 'synthetic.jsonl', kind: 'clinical_archive_jsonl', sha256: 'manifest', document_id: docId }
	] } }));
	await page.route('**/api/jobs?ids=744*', route => route.fulfill({ json: { jobs: [
		{ id: 744, kind: 'import.pdf', state: done ? 'done' : 'running' }
	] } }));
	await uploadSidecar(page);
	const link = page.getByRole('link', { name: 'synthetic.jsonl' });
	await expect(link).toHaveCount(0);
	done = true;
	await expect(link).toBeVisible();
});

test('accepted facts close when their document is retracted', async ({ page }) => {
	let retracted = false;
	await page.route('**/api/profiles/alex/documents?**', route => route.fulfill({ json: {
		items: [retracted ? { ...document, status: 'retracted' } : document]
	} }));
	await page.route(`**/api/documents/${docId}/facts`, route => route.fulfill({ json: {
		facts: [{ id: 'fact', label: 'Glucose', value: '92', unit: 'mg/dL' }]
	} }));
	await page.route(`**/api/documents/${docId}/retract`, route => {
		retracted = true;
		return route.fulfill({ json: { status: 'retracted' } });
	});
	await page.goto('/documents?lang=en');
	await page.getByRole('textbox', { name: 'Search the text of every document…' }).fill('synthetic');
	await page.getByRole('textbox', { name: 'Search the text of every document…' }).press('Enter');
	const row = page.getByRole('row').filter({ hasText: documentName });
	await row.getByRole('button', { name: 'Accepted facts' }).click();
	const facts = page.getByRole('region', { name: 'Accepted facts' });
	await expect(facts).toBeVisible();
	await row.getByRole('button', { name: 'Retract', exact: true }).click();
	await page.getByRole('textbox', { name: 'Reason', exact: true }).fill('Synthetic retraction');
	await page.getByRole('button', { name: 'Retract', exact: true }).last().click();
	await expect(row.getByText('Retracted', { exact: true })).toBeVisible();
	await expect(facts).toHaveCount(0);
});

test('Portuguese archive batch approval reads naturally for one match', async ({ page, request }) => {
	const me = await (await request.get('/api/me')).json();
	const profile = me.profiles.find((p: { slug: string }) => p.slug === 'alex');
	await page.route(`**/api/documents/${docId}`, route => route.fulfill({ json: { ...document, profile_id: profile.id } }));
	await page.route(`**/api/documents/${docId}/archive`, route => route.fulfill({ json: {
		version: 'preview', facts: {}, rows: [{
			key: 'row', line: 2, kind: 'observation', label: 'Glucose', value: '92', unit: 'mg/dL',
			date: '2026-09-14', detail: null, matches: [], outcome: 'exact', reasons: [],
			page: 1, document_id: docId, can_edit: false
		}]
	} }));
	await page.goto(`/import-review?lang=pt&doc=${docId}`);
	await expect(page.getByRole('button', { name: 'Correspondências exatas a aceitar: 1' })).toBeVisible();
});

test('a failed decision stays visible through automatic reload until Refresh preview', async ({ page, request }) => {
	const me = await (await request.get('/api/me')).json();
	const profile = me.profiles.find((p: { slug: string }) => p.slug === 'alex');
	let loads = 0;
	await page.route(`**/api/documents/${docId}`, route => route.fulfill({ json: { ...document, profile_id: profile.id } }));
	await page.route(`**/api/documents/${docId}/archive`, route => {
		if (route.request().method() === 'POST') return route.fulfill({ status: 409, json: {} });
		return route.fulfill({ json: { version: String(++loads), facts: {}, rows: [{
			key: 'row', line: null, kind: 'observation', label: `Reading ${loads}`, matches: [], outcome: 'unmatched', reasons: []
		}] } });
	});
	await page.goto(`/import-review?lang=en&doc=${docId}`);
	const section = page.getByRole('region', { name: 'Review archive' });
	await section.getByRole('button', { name: /Reading 1/ }).click();
	await section.getByRole('button', { name: 'Save as a new reading' }).click();
	await expect(section.getByRole('button', { name: /Reading 2/ })).toBeVisible();
	await expect(section.getByRole('alert')).toBeVisible();
	await section.getByRole('button', { name: 'Refresh preview' }).click();
	await expect(section.getByRole('button', { name: /Reading 3/ })).toBeVisible();
	await expect(section.getByRole('alert')).toHaveCount(0);
});

test('a correction that may be saved already asks before it is stored', async ({ page, request }) => {
	const me = await (await request.get('/api/me')).json();
	const profile = me.profiles.find((p: { slug: string }) => p.slug === 'alex');
	const key = '19c7430c-bb62-429e-b311-92286a9ca5e3';
	const sent: { edits?: unknown; separate_for?: string }[] = [];
	await page.route(`**/api/documents/${docId}`, route => route.fulfill({ json: { ...document, profile_id: profile.id } }));
	await page.route(`**/api/review/${key}`, route => route.fulfill({ json: {
		id: key, document_id: docId, kind: 'candidate_row', status: 'open', reasons: [], row_conf: 1,
		payload: { archive_pdf: true, observation: {
			printed_name: 'Glucose', printed_value: '92', printed_unit: 'mg/dL', value_num: '92', unit_ucum: 'mg/dL', alias_group: 'glucose'
		} }
	} }));
	await page.route(`**/api/documents/${docId}/archive`, route => {
		const saved = sent.some((decision) => decision.separate_for === 'v1:third');
		if (route.request().method() === 'POST') {
			const decision = route.request().postDataJSON();
			sent.push(decision);
			if (decision.separate_for === 'v1:third') return route.fulfill({ json: { accepted: 1 } });
			// each refusal has its own question: the third one comes for an answer that is out of date
			const question = ['v1:first', 'v1:second', 'v1:third'][sent.length - 1];
			return route.fulfill({ status: 409, json: { detail: { code: 'result_may_be_saved', message: 'refused', result_ids: [key], question } } });
		}
		return route.fulfill({ json: { version: 'preview', facts: {}, rows: saved ? [] : [{
			key, line: null, kind: 'observation', label: 'Glucose', value: '92', unit: 'mg/dL',
			date: '2026-09-14', detail: null, matches: [], outcome: 'conflict', reasons: [],
			page: 1, document_id: docId, can_edit: true
		}] } });
	});
	await page.goto(`/import-review?lang=en&doc=${docId}`);
	const section = page.getByRole('region', { name: 'Review archive' });
	await section.getByRole('button', { name: /Glucose/ }).click();
	await section.getByRole('button', { name: 'Edit', exact: true }).click();
	const value = section.getByRole('textbox', { name: 'Value', exact: true });
	const save = section.getByRole('button', { name: 'Save and accept' });
	const separate = section.getByRole('button', { name: 'Save as a separate result' });
	const question = section.getByRole('alert');
	await value.fill('94');
	await expect(separate).toHaveCount(0);
	await save.click();
	await expect(question).toHaveText(/^A saved result may already hold this value/);
	await expect(separate).toBeEnabled();

	// another correction is another question
	await value.fill('95');
	await expect(separate).toHaveCount(0);
	await expect(question).toHaveCount(0);
	await save.click();
	await separate.click();
	// another result was saved meanwhile: the server asks again, and the answer is for the new question
	await expect.poll(() => sent.length).toBe(3);
	await expect(separate).toBeEnabled();
	await expect(question).toHaveText(/^A saved result may already hold this value/);
	await separate.click();
	await expect(section.getByText('There are no archive rows to review for this file.')).toBeVisible();
	expect(sent.map(({ edits, separate_for }) => ({ edits, separate_for }))).toEqual([
		{ edits: { value_num: '94' }, separate_for: undefined },
		{ edits: { value_num: '95' }, separate_for: undefined },
		{ edits: { value_num: '95' }, separate_for: 'v1:second' },
		{ edits: { value_num: '95' }, separate_for: 'v1:third' }
	]);
});

test('a "yes" to the question counts only for the rows it was asked about', async ({ page, request }) => {
	const me = await (await request.get('/api/me')).json();
	const profile = me.profiles.find((p: { slug: string }) => p.slug === 'alex');
	const key = '19c7430c-bb62-429e-b311-92286a9ca5e5';
	let version = 'first';
	let afterRefusal: string | undefined;
	const sent: { version: string; separate_for?: string }[] = [];
	await page.route(`**/api/documents/${docId}`, route => route.fulfill({ json: { ...document, profile_id: profile.id } }));
	await page.route(`**/api/review/${key}`, route => route.fulfill({ json: {
		id: key, document_id: docId, kind: 'candidate_row', status: 'open', reasons: [], row_conf: 1,
		payload: { archive_pdf: true, observation: {
			printed_name: 'Glucose', printed_value: '92', printed_unit: 'mg/dL', value_num: '92', unit_ucum: 'mg/dL', alias_group: 'glucose'
		} }
	} }));
	await page.route(`**/api/documents/${docId}/archive`, route => {
		if (route.request().method() === 'POST') {
			const { version: on, separate_for } = route.request().postDataJSON();
			sent.push({ version: on, separate_for });
			if (separate_for) return route.fulfill({ json: { accepted: 1 } });
			version = afterRefusal ?? version;
			return route.fulfill({ status: 409, json: { detail: { code: 'result_may_be_saved', message: 'refused', result_ids: [key], question: `v1:${on}` } } });
		}
		return route.fulfill({ json: { version, facts: {}, rows: [{
			key, line: null, kind: 'observation', label: 'Glucose', value: '92', unit: 'mg/dL',
			date: version === 'first' ? '2026-09-14' : '2026-09-15', detail: null, matches: [], outcome: 'conflict', reasons: [],
			page: 1, document_id: docId, can_edit: true
		}] } });
	});
	await page.goto(`/import-review?lang=en&doc=${docId}`);
	const section = page.getByRole('region', { name: 'Review archive' });
	await section.getByRole('button', { name: /Glucose/ }).click();
	await section.getByRole('button', { name: 'Edit', exact: true }).click();
	const value = section.getByRole('textbox', { name: 'Value', exact: true });
	const save = section.getByRole('button', { name: 'Save and accept' });
	const separate = section.getByRole('button', { name: 'Save as a separate result' });
	const failed = section.getByText('The preview or decision could not be saved. Refresh and try again.');

	// the row changes while the question is on screen
	await value.fill('94');
	await save.click();
	await expect(separate).toBeEnabled();
	version = 'second';
	await section.getByRole('button', { name: 'Refresh preview' }).click();
	await expect(section.getByText(/2026-09-15/)).toBeVisible();
	await separate.click();
	await expect(failed).toBeVisible();
	await expect(separate).toHaveCount(0);

	// the row changes before the page has read it again: the question is not asked about the new one
	afterRefusal = 'third';
	await save.click();
	await expect.poll(() => sent.length).toBe(2);
	await expect(save).toBeEnabled();
	await expect(failed).toBeVisible();
	await expect(separate).toHaveCount(0);

	// asked and answered on the same rows
	afterRefusal = undefined;
	await save.click();
	await separate.click();
	await expect.poll(() => sent).toEqual([
		{ version: 'first', separate_for: undefined },
		{ version: 'second', separate_for: undefined },
		{ version: 'third', separate_for: undefined },
		{ version: 'third', separate_for: 'v1:third' }
	]);
});

test('the question about a correction goes away when the correction changes or closes', async ({ page, request }) => {
	const me = await (await request.get('/api/me')).json();
	const profile = me.profiles.find((p: { slug: string }) => p.slug === 'alex');
	const key = '19c7430c-bb62-429e-b311-92286a9ca5e4';
	let answer: Promise<void> | undefined;
	let previewFails = false;
	let previewWaits: Promise<void> | undefined;
	const sent: string[] = [];
	await page.route(`**/api/documents/${docId}`, route => route.fulfill({ json: { ...document, profile_id: profile.id } }));
	await page.route(`**/api/review/${key}`, route => route.fulfill({ json: {
		id: key, document_id: docId, kind: 'candidate_row', status: 'open', reasons: [], row_conf: 1,
		payload: { archive_pdf: true, observation: {
			printed_name: 'Glucose', printed_value: '92', printed_unit: 'mg/dL', value_num: '92', unit_ucum: 'mg/dL', alias_group: 'glucose'
		} }
	} }));
	await page.route(`**/api/documents/${docId}/archive`, async route => {
		if (route.request().method() === 'POST') {
			sent.push(route.request().postDataJSON().edits.value_num);
			await answer;
			return route.fulfill({ status: 409, json: { detail: { code: 'result_may_be_saved', message: 'refused', result_ids: [key], question: 'v1:one' } } });
		}
		await previewWaits;
		if (previewFails) return route.fulfill({ status: 503, json: { detail: 'unavailable' } });
		return route.fulfill({ json: { version: 'preview', facts: {}, rows: [{
			key, line: null, kind: 'observation', label: 'Glucose', value: '92', unit: 'mg/dL',
			date: '2026-09-14', detail: null, matches: [], outcome: 'conflict', reasons: [],
			page: 1, document_id: docId, can_edit: true
		}] } });
	});
	await page.goto(`/import-review?lang=en&doc=${docId}`);
	const section = page.getByRole('region', { name: 'Review archive' });
	await section.getByRole('button', { name: /Glucose/ }).click();
	await section.getByRole('button', { name: 'Edit', exact: true }).click();
	const value = section.getByRole('textbox', { name: 'Value', exact: true });
	const save = section.getByRole('button', { name: 'Save and accept' });
	const separate = section.getByRole('button', { name: 'Save as a separate result' });
	const failed = section.getByText('The preview or decision could not be saved. Refresh and try again.');

	// the value changes before the answer to the first one comes
	let release!: () => void;
	answer = new Promise<void>((resolve) => { release = resolve; });
	await value.fill('94');
	await save.click();
	await expect.poll(() => sent).toEqual(['94']);
	await value.fill('95');
	release();
	await expect(failed).toBeVisible();
	await expect(separate).toHaveCount(0);
	await expect(value).toHaveValue('95');

	// the preview fails after the answer: the correction opens again with the value of the row
	previewFails = true;
	await expect(save).toBeEnabled();
	await save.click();
	await expect(value).toHaveCount(0);
	await expect(failed).toBeVisible();
	previewFails = false;
	await section.getByRole('button', { name: 'Refresh preview' }).click();
	await expect(value).toHaveValue('92');
	await expect(separate).toHaveCount(0);
	expect(sent).toEqual(['94', '95']);

	// a refresh that runs already takes no correction: it could close the editor before the answer comes
	let refreshed!: () => void;
	previewWaits = new Promise<void>((resolve) => { refreshed = resolve; });
	await value.fill('94');
	await section.getByRole('button', { name: 'Refresh preview' }).click();
	await expect(save).toBeDisabled();
	refreshed();
	await expect(save).toBeEnabled();
	await expect(value).toHaveValue('94');
});

test('archive upload requires the profile’s own grant even during break glass', async ({ page, request }) => {
	const me = await (await request.get('/api/me')).json();
	const profile = me.profiles.find((p: { slug: string }) => p.slug === 'alex');
	await page.route('**/api/me', route => route.fulfill({ json: {
		...me, profiles: [{ ...profile, role: 'caregiver', scopes: ['read:records', 'read:sensitive'], break_glass: true, archive_intake: false }]
	} }));
	await page.goto('/import-review?lang=en');
	await page.getByRole('button', { name: 'Upload', exact: true }).click();
	await expect(page.locator('input[type=file][accept*=".pdf"]').first()).toBeAttached();
	await expect(page.getByRole('button', { name: 'Upload clinical archive' })).toHaveCount(0);
});

test('archive PDF rows stay out of ordinary controls while metadata loads', async ({ page }) => {
	const id = '19c7430c-bb62-429e-b311-92286a9ca5e2';
	const item = {
		id, document_id: docId, kind: 'candidate_row', status: 'open', reasons: [], row_conf: 1,
		payload: { archive_pdf: true, observation: { printed_name: 'Glucose', printed_value: '92' } }
	};
	let release!: () => void;
	const waiting = new Promise<void>(resolve => { release = resolve; });
	await page.route(`**/api/documents/${docId}`, async route => {
		await waiting;
		await route.fulfill({ json: document });
	});
	await page.route('**/api/review?**', route => route.fulfill({ json: { items: [item], open: 1 } }));
	await page.goto(`/import-review?lang=en&doc=${docId}`);
	try {
		await expect(page.locator('.rowshd')).toBeVisible();
		await expect(page.locator(`[data-row="${id}"]`)).toHaveCount(0);
		await expect(page.getByRole('button', { name: /Accept the rows that pass/ })).toHaveCount(0);
	} finally {
		release();
	}
});

test('agent proposals remain actionable alongside archive review at phone width', async ({ page, request }) => {
	await page.setViewportSize({ width: 375, height: 800 });
	const me = await (await request.get('/api/me')).json();
	const profile = me.profiles.find((p: { slug: string }) => p.slug === 'alex');
	const id = '19c7430c-bb62-429e-b311-92286a9ca5e3';
	const proposal = {
		id, document_id: docId, kind: 'agent_proposal', status: 'open', seen: 'v1:card', reasons: [],
		payload: { kind: 'observations', rows: [{
			input: { name: 'Glucose', value: '92', unit: 'mg/dL', page: 1 },
			grounding: 'grounded', bbox: [1, 1, 2, 2], observation: {}
		}] }
	};
	let accepted = false;
	await page.route(`**/api/documents/${docId}`, route => route.fulfill({ json: { ...document, profile_id: profile.id } }));
	await page.route(`**/api/documents/${docId}/archive`, route => route.fulfill({ json: { version: 'preview', facts: {}, rows: [] } }));
	await page.route('**/api/review?**', route => route.fulfill({ json: { items: accepted ? [] : [proposal], open: Number(!accepted) } }));
	await page.route(`**/api/review/${id}/accept`, route => {
		expect(route.request().postDataJSON()).toEqual({ edits: { rows: [0] }, seen: 'v1:card', as: expect.any(String) });
		accepted = true;
		return route.fulfill({ json: { id, status: 'accepted', result_ids: [] } });
	});
	await page.goto(`/import-review?lang=en&doc=${docId}`);
	await expect(page.getByRole('region', { name: 'Review archive' })).toBeVisible();
	const row = page.locator(`[data-row="${id}"]`);
	await expect(row.getByRole('checkbox', { name: /Glucose/ })).toBeChecked();
	await expect(row.getByRole('button', { name: 'Reject' })).toBeEnabled();
	expect(await page.evaluate(() => window.document.documentElement.scrollWidth)).toBeLessThanOrEqual(375);
	await row.getByRole('button', { name: /Accept/ }).click();
	await expect(row).toHaveCount(0);
	expect(accepted).toBe(true);
});

test('a large archive polls every job before showing the sidecar link', async ({ page }) => {
	const sources = Array.from({ length: 201 }, (_, i) => ({
		filename: `source-${i}.pdf`, kind: 'pdf', sha256: String(i), job_id: i + 1
	}));
	let done = false;
	await page.route('**/api/imports', route => route.fulfill({ json: { items: [
		...sources, { filename: 'synthetic.jsonl', kind: 'clinical_archive_jsonl', sha256: 'manifest', document_id: docId }
	] } }));
	await page.route('**/api/jobs?**', route => {
		const query = new URL(route.request().url()).searchParams;
		// the page also asks for the newest imports of the profile
		if (!query.has('ids')) return route.fulfill({ json: { jobs: [] } });
		const limit = Number(query.get('limit') ?? 50);
		if (limit > 200) return route.fulfill({ status: 422, json: {} });
		const ids = query.get('ids')!.split(',').map(Number).sort((a, b) => b - a).slice(0, limit);
		return route.fulfill({ json: { jobs: ids.map(id => ({ id, kind: 'import.pdf', state: !done && id === 1 ? 'running' : 'done' })) } });
	});
	await uploadSidecar(page);
	await expect(page.getByRole('row').filter({ hasText: 'source-0.pdf' })).toContainText('Importing');
	const link = page.getByRole('link', { name: 'synthetic.jsonl' });
	await expect(link).toHaveCount(0);
	done = true;
	await expect(link).toBeVisible();
});

test('stopped polling offers Retry and access to the saved sidecar with a warning', async ({ page }) => {
	let state = 'offline';
	await page.route('**/api/imports', route => route.fulfill({ json: { items: [
		{ filename: 'source.pdf', kind: 'pdf', sha256: 'source', job_id: 744 },
		{ filename: 'synthetic.jsonl', kind: 'clinical_archive_jsonl', sha256: 'manifest', document_id: docId }
	] } }));
	await page.route('**/api/jobs?**', route => state === 'offline'
		? route.fulfill({ status: 503, json: {} })
		: route.fulfill({ json: { jobs: [{ id: 744, kind: 'import.pdf', state }] } }));
	await uploadSidecar(page);
	const link = page.getByRole('link', { name: 'synthetic.jsonl' });
	await expect(link).toHaveCount(0);
	const panel = page.getByRole('region', { name: 'Upload', exact: true });
	await expect(panel.getByRole('alert')).toBeVisible({ timeout: 15_000 });
	await expect(link).toHaveAttribute('href', `?doc=${docId}`);
	await expect(panel.getByText(/source files may not be ready/i)).toBeVisible();
	state = 'running';
	await panel.getByRole('button', { name: 'Retry' }).click();
	await expect(panel.getByText('Importing', { exact: true })).toBeVisible();
	await expect(panel.getByRole('alert')).toHaveCount(0);
	await expect(link).toHaveCount(0);
	state = 'done';
	await expect(link).toBeVisible();
});

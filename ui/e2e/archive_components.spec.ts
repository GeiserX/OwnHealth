import { expect, test } from '@playwright/test';

const docId = '19c7430c-bb62-429e-b311-92286a9ca5e1';
const documentName = 'Synthetic component report.pdf';
const document = {
	id: docId, filename: documentName, status: 'active', doc_type: 'lab_report', flags: { archive_source: true, reviewed_ingest: true },
	pages: 0, pages_info: [], mime: 'application/pdf', open_review: 0
};

test('ArchiveReview identifies each link and submits the selected match', async ({ page }) => {
	const record = { label: 'Glucose', value: '92', unit: 'mg/dL', date: '2026-09-14', detail: null, exact: true };
	const matches = [{ ...record, id: 'first' }, { ...record, id: 'second' }];
	let accepted = false;
	await page.route(`**/api/documents/${docId}`, route => route.fulfill({ json: document }));
	await page.route(`**/api/documents/${docId}/archive`, async route => {
		if (route.request().method() === 'POST') {
			expect(route.request().postDataJSON()).toEqual({ version: 'preview', key: 'row', target: 'second' });
			accepted = true;
			await route.fulfill({ json: { accepted: 1 } });
			return;
		}
		await route.fulfill({ json: { version: 'preview', rows: accepted ? [] : [{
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
	await section.getByRole('button', { name: /Link this source to record 2, Glucose.*92 mg\/dL.*2026-09-14/ }).click();
	await expect(section.getByText('Rows accepted: 1', { exact: true })).toBeVisible();
	await expect(section.getByText('There are no archive rows to review for this file.')).toBeVisible();
});

test('DocumentFacts retries a failed load and shows the accepted page link', async ({ page }) => {
	let attempts = 0;
	await page.route('**/api/profiles/alex/documents?**', route => route.fulfill({ json: { items: [document] } }));
	await page.route(`**/api/documents/${docId}/facts`, async route => {
		if (++attempts === 1) {
			await route.fulfill({ status: 503, json: { detail: 'Synthetic service failure' } });
		} else {
			await route.fulfill({ json: { facts: [{
				id: 'fact', kind: 'observation', label: 'Glucose', value: '92', unit: 'mg/dL', src_id: 'source', page: 2
			}] } });
		}
	});
	await page.goto('/documents?lang=en&q=synthetic');
	await page.getByRole('row').filter({ hasText: documentName }).getByRole('button', { name: 'Accepted facts' }).click();
	const section = page.getByRole('region', { name: 'Accepted facts' });
	await expect(section.getByRole('alert')).toBeVisible();
	await section.getByRole('button', { name: 'Refresh preview' }).click();
	await expect(section.getByRole('alert')).toHaveCount(0);
	await expect(section.getByText(/Glucose.*92.*mg\/dL/)).toBeVisible();
	await expect(section.getByRole('link', { name: 'Open page 2' })).toHaveAttribute('href', `/api/documents/${docId}/file#page=2`);
});

for (const mime of ['application/pdf', 'image/png']) {
	test(`the row editor still saves a reviewed ${mime} outside the clinical archive`, async ({ page }) => {
		const itemId = '19c7430c-bb62-429e-b311-92286a9ca5e2';
		const ordinary = { ...document, mime, flags: { reviewed_ingest: true } };
		const candidate = {
			id: itemId, document_id: docId, kind: 'candidate_row', status: 'open',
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
			expect(route.request().postDataJSON()).toEqual({ edits: { value_num: '94' } });
			accepted = true;
			return route.fulfill({ json: { id: itemId, status: 'accepted', result_ids: [] } });
		});
		await page.goto(`/import-review?lang=en&doc=${docId}`);
		await expect(page.locator('.dochd').getByText(documentName, { exact: true })).toBeVisible();
		const row = page.locator(`[data-row="${itemId}"]`);
		await row.getByRole('button', { name: 'Edit', exact: true }).click();
		await row.getByRole('textbox', { name: 'Value', exact: true }).fill('94');
		await row.getByRole('button', { name: 'Save and accept' }).click();
		await expect(row).toHaveCount(0);
		expect(accepted).toBe(true);
	});
}

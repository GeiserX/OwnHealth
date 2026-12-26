// A corrected result's source panel: the page its value was printed on is its own line, apart from
// the list of edits, and a source without one shows neither. The answers are made up here.
import { expect, test, type Page } from '@playwright/test';

const doc = '5b0c1c52-8d1e-4f0e-9a55-3f0a5f1f2c11';
const src = 'synthetic-corrected-value';
const label = 'Synthetic corrected value';
const image = '<svg xmlns="http://www.w3.org/2000/svg" width="2" height="2"><rect width="2" height="2"/></svg>';

const printed = {
	document: { id: doc, doc_type: 'lab_report', mime: 'application/pdf', pages: 3 },
	location: { page: 2, bbox: [100, 200, 300, 220], units: 'pt' }
};
const corrections = [
	{ recorded_at: '2026-10-01T09:00:00Z', reason: 'misread', from: { value: '97', unit: 'mg/dL' }, to: { value: '98', unit: 'mg/dL' } },
	{ recorded_at: '2026-10-02T09:00:00Z', reason: 'misread again', from: { value: '98', unit: 'mg/dL' }, to: { value: '99', unit: 'mg/dL' } }
];

async function openPanel(page: Page, extra: object) {
	const pages: string[] = [];
	await page.route('**/api/profiles/alex/timeline?*', async (route) => {
		const response = await route.fetch();
		const timeline = await response.json();
		timeline.events = [{ date: '2026-04-21', type: 'lab', title: 'Synthetic result', flags: [], src, src_label: label }];
		await route.fulfill({ response, json: timeline });
	});
	await page.route('**/api/sources/' + src, (route) => route.fulfill({ json: {
		src_id: src, kind: 'manual', label, status: 'current', facts: [], document: null, location: null,
		import_ref: null, created_at: '2026-10-02T09:00:00Z', text: null, ...extra
	} }));
	await page.route('**/api/documents/' + doc, (route) => route.fulfill({
		json: { flags: {}, pages_info: [{ page_no: 2, width_pt: 600, height_pt: 800 }] }
	}));
	await page.route('**/api/documents/' + doc + '/pages/**', (route) => {
		pages.push(new URL(route.request().url()).pathname);
		return route.fulfill({ body: image, contentType: 'image/svg+xml' });
	});
	await page.goto('/timeline?lang=en');
	await page.getByRole('button', { name: /open source.*synthetic corrected value/i }).click();
	return { panel: page.getByRole('dialog', { name: label }), pages };
}

test('a corrected value shows its printed page and its edits apart', async ({ page }) => {
	const { panel, pages } = await openPanel(page, { printed, corrections });
	await expect(panel.getByRole('row', { name: 'Printed on Page 2 / 3' })).toBeVisible();
	await expect(panel.getByRole('img', { name: 'Page 2' })).toBeVisible();
	await expect(panel.locator('.bb')).toHaveCount(1);
	expect(pages).toEqual(['/api/documents/' + doc + '/pages/2.png']);
	const edits = panel.getByRole('list', { name: 'Version history' }).getByRole('listitem');
	await expect(edits).toHaveCount(2);
	await expect(edits.nth(0)).toContainText('97 mg/dL → 98 mg/dL');
	await expect(edits.nth(0)).toContainText('Reason for the change: misread');
	await expect(edits.nth(1)).toContainText('98 mg/dL → 99 mg/dL');
});

test('a source with no printed page to offer shows no line for one', async ({ page }) => {
	const { panel, pages } = await openPanel(page, {});
	await expect(panel.getByRole('row', { name: /Status/ })).toBeVisible();
	await expect(panel.getByText('Printed on')).toHaveCount(0);
	await expect(panel.getByRole('list')).toHaveCount(0);
	await expect(panel.getByRole('img')).toHaveCount(0);
	expect(pages).toEqual([]);
});

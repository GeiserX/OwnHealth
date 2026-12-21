import { Buffer } from 'node:buffer';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { expect, test } from '@playwright/test';

const pdfName = 'Synthetic archive report.pdf';
const fixture = new URL('../../server/crates/ownhealth-core/tests/fixtures/demo-report.pdf', import.meta.url);

test.use({ viewport: { width: 390, height: 844 }, colorScheme: 'dark' });

test('links exact archive matches and opens the accepted page on a phone', async ({ page }) => {
	// Keep the fixture's byte offsets and give this draw a date separate from the demo records.
	const text = readFileSync(fileURLToPath(fixture), 'latin1');
	const original = Buffer.from(text.replaceAll('14/09/2026', '08/03/2024'), 'latin1');
	const saved = await page.request.post('/api/profiles/alex/manual-observations', {
		data: { name: 'Colesterol LDL', loinc: '13457-7', value: '97', unit: 'mg/dL', date: '2024-03-08' }
	});
	await expect(saved).toBeOK();
	const lab = { alias_group: 'ldl_c', name: 'Colesterol LDL', date: '2024-03-08', value: '97', unit: 'mg/dL', method: 'calculated' };
	const digest = await crypto.subtle.digest('SHA-256', Uint8Array.from(original));
	const sha256 = Array.from(new Uint8Array(digest), byte => byte.toString(16).padStart(2, '0')).join('');
	const source = { sha256, page: 1 };
	const sidecar = [
		JSON.stringify({ schema: 'ownhealth.clinical-archive/v1' }),
		JSON.stringify({ kind: 'observation', lab, source }),
		JSON.stringify({ kind: 'observation', lab: { ...lab, value: '103' }, source }),
		JSON.stringify({ kind: 'observation', lab: { ...lab, date: '2024-03-23' }, source }),
		'Unreadable synthetic line'
	].join('\n');

	await page.goto('/import-review?lang=en');
	await page.getByRole('button', { name: 'Upload', exact: true }).click();
	await expect(page.getByRole('button', { name: 'Upload clinical archive' })).toBeVisible();
	await page.locator('input[type=file][accept*=".jsonl"]').setInputFiles([
		{ name: pdfName, mimeType: 'application/pdf', buffer: original },
		{ name: 'Synthetic archive.jsonl', mimeType: 'application/x-ndjson', buffer: Buffer.from(sidecar, 'utf8') }
	]);

	const preview = page.getByRole('region', { name: 'Review archive' });
	const counts = preview.getByRole('list', { name: 'Preview counts' });
	for (const outcome of ['Exact match', 'Values differ', 'No saved match', 'Skipped']) {
		await expect(counts.getByText(`1 · ${outcome}`, { exact: true })).toBeVisible({ timeout: 30_000 });
	}
	await preview.getByRole('button', { name: 'Line 5 Skipped' }).click();
	await expect(preview.getByText('This line could not be read.', { exact: false })).toBeVisible();
	await preview.getByRole('button', { name: 'Accept 1 exact matches' }).click();
	await expect(preview.getByText('Rows accepted: 1', { exact: true })).toBeVisible();
	await expect(counts.getByText('1 · Source already linked')).toBeVisible();

	await page.goto('/documents?lang=en');
	await page.getByRole('textbox', { name: 'Search the text of every document…' }).fill(pdfName);
	await page.getByRole('textbox', { name: 'Search the text of every document…' }).press('Enter');
	await page.getByRole('row').filter({ hasText: pdfName }).getByRole('button', { name: 'Accepted facts' }).click();
	const facts = page.getByRole('region', { name: 'Accepted facts' });
	await expect(facts.getByText(/Colesterol LDL.*97.*mg\/dL/)).toBeVisible();
	await expect(facts.getByRole('link', { name: 'Open page 1' })).toHaveAttribute('href', /\/api\/documents\/[^/]+\/file#page=1$/);
	expect(await page.evaluate(() => matchMedia('(prefers-color-scheme: dark)').matches)).toBe(true);
	expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(390);
});

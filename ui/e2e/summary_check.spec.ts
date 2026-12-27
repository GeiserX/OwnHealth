// A doctor summary that is open while one of its values is corrected elsewhere: the notice appears when
// the page gets the focus back, making the summary again clears it, and so does another profile.
import { expect, test, type Page } from '@playwright/test';

const NOTICE = /A value on this summary may be out of date/;

async function addAllergy(page: Page, substance: string): Promise<string> {
	const r = await page.request.post('/api/profiles/alex/records/allergy', { data: { substance } });
	expect(r.status()).toBe(201);
	return (await r.json()).id;
}

async function correct(page: Page, id: string, substance: string): Promise<string> {
	const r = await page.request.post(`/api/profiles/alex/records/allergy/${id}/correct`, { data: { substance, reason: 'typing error' } });
	expect(r.status()).toBe(201);
	return (await r.json()).id;
}

/** The person comes back to the tab after the 30 s the page waits between two questions; waits for the answer. */
async function comeBack(page: Page): Promise<void> {
	const answer = page.waitForResponse((r) => /\/api\/profiles\/alex\/summary\/[^/]+\/check$/.test(new URL(r.url()).pathname));
	await page.clock.fastForward(31_000);
	await page.evaluate(() => window.dispatchEvent(new Event('focus')));
	expect((await answer).status()).toBe(200);
}

test('a corrected value marks the open summary until it is made again or the profile changes', async ({ page }) => {
	const name = `Synthetic pollen ${Date.now()}`;
	let id = await addAllergy(page, name);
	try {
		await page.clock.install();
		await page.goto('/summary?lang=en');
		await page.getByRole('button', { name: 'Show the summary' }).click();
		const sheet = page.getByRole('region', { name: 'Doctor summary, PDF' });
		await expect(sheet.locator('iframe')).toBeVisible();
		await comeBack(page);
		await expect(page.getByText(NOTICE)).toHaveCount(0);

		id = await correct(page, id, `${name} b`);
		await comeBack(page);
		await expect(sheet.getByRole('status')).toHaveText(NOTICE);

		await sheet.getByRole('button', { name: 'Make the summary again' }).click();
		await expect(page.getByText(NOTICE)).toHaveCount(0);
		await expect(sheet.locator('iframe')).toBeVisible();
		await expect(page.getByRole('button', { name: 'Show the summary' })).toBeFocused();
		await comeBack(page);
		await expect(page.getByText(NOTICE)).toHaveCount(0);

		id = await correct(page, id, `${name} c`);
		await comeBack(page);
		await expect(sheet.getByRole('status')).toHaveText(NOTICE);
		await page.getByRole('button', { name: 'Lucía Rivera', exact: true }).click();
		await expect(page.getByRole('heading', { level: 1 })).toContainText('Lucía');
		await expect(page.getByText(NOTICE)).toHaveCount(0);
		await expect(sheet.locator('iframe')).toHaveCount(0);
	} finally {
		await page.request.post(`/api/profiles/alex/records/allergy/${id}/retract`, { data: { reason: 'synthetic check done' } });
	}
});

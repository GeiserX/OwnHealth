// The Medications screen closes an open form when the person switches profile, so a medicine typed for
// one person is never saved to another. Demo household: Alex has current medicines, Lucía has none.
import { expect, test, type Request } from '@playwright/test';

test('switching profile closes the open medicine forms', async ({ page }) => {
	const otherProfileWrites: string[] = [];
	const isCreateRecord = (request: Request) => request.method() === 'POST'
		&& /^\/api\/profiles\/[^/]+\/records\/medication$/.test(new URL(request.url()).pathname);
	await page.route('**/api/profiles/*/records/medication', async (route) => {
		const request = route.request();
		if (isCreateRecord(request)) {
			if (new URL(request.url()).pathname === '/api/profiles/lucia/records/medication') {
				otherProfileWrites.push(request.url());
			}
			await route.abort();
		} else {
			await route.continue();
		}
	});
	await page.goto('/drug-check?lang=en');
	const current = page.locator('section[aria-labelledby="med-current"]');
	const sub = page.locator('.ph .sub');
	await expect(current.locator('.medrow').first()).toBeVisible();

	// a medicine typed for Alex, then Lucía: the form closes, and a new one on Lucía starts empty
	await current.getByRole('button', { name: 'Add by hand' }).click();
	const form = current.getByRole('form', { name: 'Add by hand' });
	const medicine = form.getByLabel('Medicine or supplement');
	const draft = 'Synthetic draft for Alex';
	await medicine.fill(draft);
	await page.getByRole('button', { name: 'Lucía Rivera', exact: true }).click();
	await expect(sub).toContainText('Lucía Rivera');
	// If the old draft survives, exercise its Save button. The route aborts the write.
	if (await form.isVisible() && await medicine.inputValue() === draft) {
		await Promise.all([
			page.waitForEvent('requestfailed', { predicate: isCreateRecord }),
			form.locator('button[type="submit"]').click()
		]);
	}
	expect(otherProfileWrites).toEqual([]);
	await expect(current.getByRole('form')).toHaveCount(0);
	await expect(current.getByRole('button', { name: 'Add by hand' })).toHaveAttribute('aria-expanded', 'false');
	await current.getByRole('button', { name: 'Add by hand' }).click();
	await expect(medicine).toHaveValue('');
	await current.getByRole('button', { name: 'Add by hand' }).click();

	// "No longer taken" opened on Alex's medicine stays closed after a trip to Lucía and back
	await page.getByRole('button', { name: 'Alex Rivera', exact: true }).click();
	await expect(sub).toContainText('Alex Rivera');
	const row = current.locator('.medrow').first();
	await row.getByRole('button', { name: 'No longer taken' }).click();
	await expect(row.getByRole('form', { name: 'No longer taken' })).toBeVisible();
	await page.getByRole('button', { name: 'Lucía Rivera', exact: true }).click();
	await expect(sub).toContainText('Lucía Rivera');
	await page.getByRole('button', { name: 'Alex Rivera', exact: true }).click();
	await expect(sub).toContainText('Alex Rivera');
	await expect(current.locator('.medrow').first()).toBeVisible();
	await expect(current.getByRole('form')).toHaveCount(0);

	// "Correct" opened on Alex's medicine also stays closed after a trip to Lucía and back
	await row.getByRole('button', { name: 'Correct', exact: true }).click();
	await expect(row.getByRole('form', { name: 'Correct', exact: true })).toBeVisible();
	await page.getByRole('button', { name: 'Lucía Rivera', exact: true }).click();
	await expect(sub).toContainText('Lucía Rivera');
	await page.getByRole('button', { name: 'Alex Rivera', exact: true }).click();
	await expect(sub).toContainText('Alex Rivera');
	await expect(current.locator('.medrow').first()).toBeVisible();
	await expect(current.getByRole('form')).toHaveCount(0);
	expect(otherProfileWrites).toEqual([]);
});

test('a save finishing after a profile switch keeps the new medicine draft', async ({ page }) => {
	const endpoint = '**/api/profiles/alex/records/medication';
	let release = () => {};
	const held = new Promise<void>((resolve) => (release = resolve));
	await page.route(endpoint, async (route) => {
		if (route.request().method() === 'POST') await held;
		await route.continue();
	});
	const isSave = (request: Request) => request.method() === 'POST'
		&& new URL(request.url()).pathname === '/api/profiles/alex/records/medication';
	await page.goto('/drug-check?lang=en');
	const current = page.locator('section[aria-labelledby="med-current"]');
	const add = current.getByRole('button', { name: 'Add by hand' });
	const form = current.getByRole('form', { name: 'Add by hand' });
	const medicine = form.getByLabel('Medicine or supplement');
	const draft = 'Synthetic draft for Lucía';
	await expect(current.locator('.medrow').first()).toBeVisible();
	await add.click();
	await medicine.fill('Synthetic pending medicine for Alex');
	const sent = page.waitForRequest(isSave);
	const done = page.waitForResponse((response) => isSave(response.request()));
	try {
		await form.getByRole('button', { name: 'Save', exact: true }).click();
		await sent;
		await page.getByRole('button', { name: 'Lucía Rivera', exact: true }).click();
		await expect(page.locator('.ph .sub')).toContainText('Lucía Rivera');
		await expect(form).toBeHidden();
		await add.click();
		await medicine.fill(draft);
	} finally {
		release();
	}

	const response = await done;
	expect(response.ok()).toBe(true);
	await response.finished();
	// Give the page a paint after handling the completed response.
	await page.evaluate(() => new Promise<void>((resolve) => requestAnimationFrame(() => requestAnimationFrame(() => resolve()))));
	await expect(medicine).toHaveValue(draft);
});

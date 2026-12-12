import { expect, test } from '@playwright/test';

test('02 editing a card retires both files even when reissue fails', async ({ page }) => {
	await page.goto('/summary?lang=en');
	const card = page.locator('.ice');
	const issue = card.getByRole('button', { name: 'Create emergency card' });
	await card.getByLabel('Add a QR for the live summary').check();
	await issue.click();
	await expect(card.locator('a[download]')).toHaveCount(2);
	await card.getByLabel('Contact name').fill('Alex');
	await expect(card.locator('a[download]')).toHaveCount(0);
	await expect(card.locator('a[href="/links"]')).toBeVisible();
	await page.route('**/ice', route => route.fulfill({ status: 500 }));
	await issue.click();
	await expect(card.getByRole('alert')).toBeVisible();
	await expect(card.locator('.result')).toHaveCount(0);
});

test('05 a failed anonymous request cannot expose the named PDF', async ({ page }) => {
	await page.goto('/due/next-draw?lang=en');
	const sheet = page.locator('.ndgrid');
	await expect(sheet.locator('iframe')).toHaveCount(1);
	let fail!: () => void;
	const pending = new Promise<void>(resolve => { fail = resolve; });
	await page.route('**/next-draw.pdf?*', async route => {
		await pending;
		await route.fulfill({ status: 500 });
	});
	await sheet.getByRole('checkbox').check();
	try {
		await expect(sheet.locator('iframe')).toHaveCount(0);
		await expect(sheet.locator('.acts a[href]')).toHaveCount(0);
	} finally {
		fail();
	}
	await expect(sheet.getByRole('button', { name: 'Retry' })).toBeVisible();
	await expect(sheet.locator('iframe')).toHaveCount(0);
	await expect(sheet.locator('.acts button')).toBeDisabled();
	await expect(sheet.locator('.acts a[href]')).toHaveCount(0);
});

test('29 consent covers a single generation and failure removes the sheet', async ({ page }) => {
	const requests: boolean[] = [];
	await page.route('**/api/me', async route => {
		const response = await route.fetch();
		const me = await response.json();
		me.profiles.find((p: { slug: string }) => p.slug === 'alex').genome_sensitive_ui = true;
		await route.fulfill({ response, json: me });
	});
	await page.route('**/summary.pdf', route => {
		requests.push(route.request().postDataJSON().include_sensitive);
		return requests.length === 1 ? route.fulfill({ contentType: 'application/pdf', body: '%PDF-1.4' }) : route.fulfill({ status: 500 });
	});
	await page.goto('/summary?lang=en');
	const sensitive = page.getByLabel('Include sensitive genome findings');
	await sensitive.check();
	const show = page.getByRole('button', { name: 'Show the summary' });
	await show.click();
	await expect(page.locator('.sheet iframe')).toHaveCount(1);
	await expect(sensitive).not.toBeChecked();
	await page.locator('[name=lang][value=es]').check();
	await expect(page.locator('.sheet iframe')).toHaveCount(0);
	await show.click();
	await expect.poll(() => requests).toEqual([true, false]);
	await expect(page.locator('.sheet').getByRole('button', { name: 'Retry' })).toBeVisible();
	await expect(page.locator('.sheet iframe')).toHaveCount(0);
	await expect(page.locator('.acts a[href]')).toHaveCount(0);
});

// What a person meets on the first screens of a new install: recovery codes they can copy or keep
// as a file, and no internal labels in the words of the dashboard and Family (roadmap phase chips
// such as "v0.1", rule pack file names, rule ids). The provenance stays one hover or one click away.
import { readFileSync } from 'node:fs';
import { expect, test, type Page } from '@playwright/test';

/** A fresh set of recovery codes on Settings (the demo user may hold none yet, or a set to replace). */
async function newCodes(page: Page): Promise<string[]> {
	await page.goto('/settings?lang=en');
	await page.getByRole('button', { name: /^(Create recovery codes|New recovery codes)$/ }).click();
	const confirm = page.getByRole('button', { name: 'Make new codes' });
	const box = page.getByTestId('recovery-codes');
	await expect(confirm.or(box)).toBeVisible();
	if (await confirm.isVisible()) await confirm.click();
	await expect(box.locator('div')).toHaveCount(10);
	return box.locator('div').allTextContents();
}

test('new recovery codes can be copied, and saved as a .txt file named after the household', async ({ page, context }) => {
	await context.grantPermissions(['clipboard-read', 'clipboard-write']);
	const codes = await newCodes(page);
	await expect(page.getByText('Shown once. Keep them somewhere offline.')).toBeVisible();
	await page.getByRole('button', { name: 'Copy', exact: true }).click();
	await expect(page.getByRole('status').filter({ hasText: 'Copied' })).toBeVisible();
	expect(await page.evaluate(() => navigator.clipboard.readText())).toBe(codes.join('\n'));

	const [file] = await Promise.all([page.waitForEvent('download'), page.getByRole('button', { name: 'Download .txt' }).click()]);
	expect(file.suggestedFilename()).toMatch(/^ownhealth-recovery-codes-[a-z0-9]+(-[a-z0-9]+)*-\d{4}-\d{2}-\d{2}\.txt$/);
	const lines = readFileSync(await file.path(), 'utf8').trimEnd().split('\n');
	expect(lines[0]).toMatch(/^OwnHealth recovery codes for .+, made on \d{4}-\d{2}-\d{2}\. Each code logs in once if every passkey is lost\.$/);
	expect(lines.slice(1)).toEqual(codes);
});

test('when the browser refuses the clipboard, Copy selects the codes and says how to copy them', async ({ page }) => {
	await page.addInitScript(() => {
		Object.defineProperty(navigator, 'clipboard', { value: { writeText: () => Promise.reject(new DOMException('refused', 'NotAllowedError')) } });
	});
	const codes = await newCodes(page);
	await page.getByRole('button', { name: 'Copy', exact: true }).click();
	await expect(page.getByRole('status').filter({ hasText: 'Selected. Press Ctrl+C' })).toBeVisible();
	const selected = await page.evaluate(() => getSelection()?.toString() ?? '');
	for (const c of codes) expect(selected).toContain(c);
});

const INTERNAL = [/\bv\d+\.\d+\b/, /\.yaml\b/, /\b(?:rule|regla) [a-z]+\.[a-z_.]+/];

for (const lang of ['es', 'en']) {
	test(`the dashboard and Family speak to a person in ${lang}: no phase chips, rule files or rule ids`, async ({ page }) => {
		await page.goto(`/?lang=${lang}`);
		const main = page.locator('main');
		await expect(main.locator('.sc').first()).toBeVisible();
		await expect(main.locator('.due').first()).toBeVisible();
		const text = await main.innerText();
		for (const re of INTERNAL) expect(text, String(re)).not.toMatch(re);
		await expect(page.locator('.phase')).toHaveCount(0);
		// the provenance is still there: the rule behind a card and a Due row on hover
		await expect(main.locator('.sc .ft a').first()).toHaveAttribute('title', /\S+: \S+/);
		await expect(main.locator(`.due [title^="${lang === 'es' ? 'Regla' : 'Rule'} "]`).first()).toBeAttached();
		// and the footer's hashes behind one click
		const tech = main.locator('details.tech');
		await expect(tech.getByText('state_hash')).toBeHidden();
		await tech.locator('summary').click();
		await expect(tech.getByText('state_hash')).toBeVisible();
		await expect(tech.getByText(/get_health_status/)).toBeVisible();

		await page.goto(`/family?lang=${lang}`);
		await expect(main.getByTestId('pedigree')).toBeVisible();
		const fam = await main.innerText();
		for (const re of INTERNAL) expect(fam, String(re)).not.toMatch(re);
		await expect(page.locator('.phase')).toHaveCount(0);
		const src = main.locator('.ped details.rules');
		await src.locator('summary').click();
		await expect(src.getByText(/relationships\.yaml/)).toBeVisible();
	});
}

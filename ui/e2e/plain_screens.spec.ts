// What a person meets on the first screens of a new install: recovery codes they can copy or keep
// as a file, and no internal labels in the words of the dashboard, Family and the Due screens
// (roadmap phase chips such as "v0.1", rule pack file names, rule ids). The provenance stays one
// hover or one click away.
import { readFileSync } from 'node:fs';
import { expect, test, type Page } from '@playwright/test';

/** A fresh set of recovery codes on Settings (the demo user may hold none yet, or a set to replace). */
async function newCodes(page: Page): Promise<string[]> {
	await page.goto('/settings?lang=en');
	// the page loads the account after its first frame and draws the card again: click after that
	await page.waitForLoadState('networkidle');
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
	expect(lines[0]).toMatch(/^OwnHealth recovery codes for .+, made on \d{4}-\d{2}-\d{2}\. Each code lets you in once if you lose your passkeys or forget your password\.$/);
	expect(lines.slice(1)).toEqual(codes);
});

test('an invited member gets codes named after them, not after the person who runs the household', async ({ browser, baseURL }) => {
	const owner = await browser.newContext({ baseURL });
	const headers = { Origin: baseURL! };
	const n = Date.now();
	const invite = await owner.request.post('/api/household/invites', { headers, data: { display_name: `Luis Ortega ${n}`, locale: 'en' } });
	expect(invite.status()).toBe(201);
	const { code } = await invite.json();
	const owners = (await (await owner.request.get('/api/me')).json()).user.display_name as string;
	await owner.close();

	const ctx = await browser.newContext({ baseURL, colorScheme: 'dark' });
	const page = await ctx.newPage();
	await page.goto(`/enroll?code=${encodeURIComponent(code)}&lang=en`);
	await page.getByLabel('Password (at least 12 characters)').fill('synthetic-pass-phrase-54');
	await page.getByRole('button', { name: 'Set password' }).click();
	await expect(page.getByTestId('recovery-codes').locator('div')).toHaveCount(10);
	const [file] = await Promise.all([page.waitForEvent('download'), page.getByRole('button', { name: 'Download .txt' }).click()]);
	expect(file.suggestedFilename()).toMatch(new RegExp(`^ownhealth-recovery-codes-([a-z0-9-]+-)?luis-ortega-${n}-\\d{4}-\\d{2}-\\d{2}\\.txt$`));
	const head = readFileSync(await file.path(), 'utf8').split('\n')[0];
	expect(head).toMatch(new RegExp(`^OwnHealth recovery codes for Luis Ortega ${n}, made on `));
	expect(head).not.toContain(owners);
	await ctx.close();
});

test('when the browser refuses the clipboard, Copy selects the codes and says how to copy them', async ({ page }) => {
	await page.addInitScript(() => {
		Object.defineProperty(navigator, 'clipboard', { value: { writeText: () => Promise.reject(new DOMException('refused', 'NotAllowedError')) } });
	});
	const codes = await newCodes(page);
	await page.getByRole('button', { name: 'Copy', exact: true }).click();
	const status = page.getByTestId('recovery-codes').locator('xpath=following-sibling::div[1]').getByRole('status');
	// a phone has no Ctrl key: the words name the browser's menu and the file as the other ways
	await expect(status).toHaveText("Selected. Copy them with your browser's menu or Ctrl+C (⌘C on a Mac), or use Download .txt.");
	const selected = await page.evaluate(() => getSelection()?.toString() ?? '');
	for (const c of codes) expect(selected).toContain(c);

	// new codes replace the list in place: the answer about the old ones goes with them
	await page.getByRole('button', { name: 'New recovery codes' }).click();
	await page.getByRole('button', { name: 'Make new codes' }).click();
	await expect(page.getByTestId('recovery-codes').locator('div').first()).not.toHaveText(codes[0]);
	await expect(status).toHaveText('');
});

test('a copy that ends after new codes came does not say Copied beside them', async ({ page }) => {
	// a clipboard that takes 3 s to answer, so new codes arrive while the copy of the old ones runs
	await page.addInitScript(() => {
		Object.defineProperty(navigator, 'clipboard', { value: { writeText: () => new Promise<void>((ok) => setTimeout(ok, 3000)) } });
	});
	const codes = await newCodes(page);
	await page.getByRole('button', { name: 'Copy', exact: true }).click();
	const copied = Date.now();
	await page.getByRole('button', { name: 'New recovery codes' }).click();
	await page.getByRole('button', { name: 'Make new codes' }).click();
	await expect(page.getByTestId('recovery-codes').locator('div').first()).not.toHaveText(codes[0]);
	expect(Date.now() - copied, 'the new codes came before the copy ended').toBeLessThan(3000);
	// read once, after the old copy ended and before an old "Copied" would fade (4 s): no retry hides it
	await page.waitForTimeout(3500 - (Date.now() - copied));
	const status = page.getByTestId('recovery-codes').locator('xpath=following-sibling::div[1]').getByRole('status');
	expect(await status.textContent()).toBe('');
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
		// each card's source link says which card it belongs to, so a links list tells them apart
		const names = await main.locator('.sc .ft a').evaluateAll((as) => as.map((a) => a.getAttribute('aria-label') ?? a.textContent));
		expect(names.length).toBeGreaterThan(1);
		expect(new Set(names).size).toBe(names.length);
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

// A rule id as the rule files write it ('es.cancer.cervix_hpv', 'infect.hcv.once_adult', 'recency.kidney').
const BARE_ID = /\b[a-z]+(?:\.[a-z0-9_]+){2,}\b|\b[a-z]+\.[a-z]+_[a-z0-9_]+\b|\brecency\.[a-z_]+\b/;

for (const lang of ['es', 'en']) {
	test(`the Due list and the next draw speak to a person in ${lang}: no rule ids, hashes or rule files`, async ({ page }) => {
		const me = await (await page.request.get('/api/me')).json();
		const slug = me.profiles[0].slug as string;
		const due = await (await page.request.get(`/api/profiles/${slug}/due?lang=${lang}`)).json();
		const draw = await (await page.request.get(`/api/profiles/${slug}/next-draw?lang=${lang}`)).json();
		const dueRules: string[] = [...due.items, ...(due.hidden ?? [])].flatMap((i: { rule?: string }) => (i.rule ? [i.rule] : []));
		const drawRules: string[] = draw.sections.flatMap((s: { items: { reasons: { rule: string }[] }[] }) => s.items.flatMap((i) => i.reasons.map((r) => r.rule)));
		// control: the demo profile has rows with rules on both screens, and the pattern catches some
		expect(dueRules.length).toBeGreaterThan(0);
		expect(drawRules.length).toBeGreaterThan(0);
		expect(dueRules.some((r) => BARE_ID.test(r))).toBe(true);
		expect(drawRules.some((r) => BARE_ID.test(r))).toBe(true);

		const main = page.locator('main');
		for (const [path, rules, hash] of [
			['/due', dueRules, 'prevention_hash'],
			['/due/next-draw', drawRules, 'state_hash']
		] as const) {
			await page.goto(`${path}?lang=${lang}`);
			await expect(main.locator('.due').first()).toBeVisible();
			const text = await main.innerText();
			for (const re of [...INTERNAL, BARE_ID]) expect(text, `${path} ${re}`).not.toMatch(re);
			for (const r of rules) expect(text, `${path} ${r}`).not.toContain(r);
			// the rule behind a row is still there on hover
			await expect(main.locator(`.due [title*="${lang === 'es' ? 'Regla' : 'Rule'} "]`).first()).toBeAttached();
			// and the hash and the rule files behind one click
			const tech = main.locator('details.tech');
			await expect(tech.getByText(hash)).toBeHidden();
			await tech.locator('summary').click();
			await expect(tech.getByText(hash)).toBeVisible();
			await expect(tech.getByText(/\.yaml/)).toBeVisible();
		}
	});
}

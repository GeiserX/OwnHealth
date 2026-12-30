// Home, then Biomarkers, then home again: no step sends the same request twice, and each step asks the
// server anew, so a value accepted in between shows. Demo household: Alex, Sam, Lucía and Carmen.
import { expect, test, type Page } from '@playwright/test';

/** Counts every GET to the API by path and query. */
function counted(page: Page) {
	let seen: Record<string, number> = {};
	page.on('request', (request) => {
		const u = new URL(request.url());
		if (request.method() !== 'GET' || !u.pathname.startsWith('/api/')) return;
		const key = u.pathname + u.search;
		seen[key] = (seen[key] ?? 0) + 1;
	});
	return () => {
		const was = seen;
		seen = {};
		return was;
	};
}
const twice = (seen: Record<string, number>) => Object.entries(seen).filter(([, n]) => n > 1);
const ALEX = '/api/profiles/alex/dashboard?lang=en';

async function homeLoaded(page: Page) {
	const members = (await (await page.request.get('/api/me')).json()).profiles.length;
	expect(members).toBeGreaterThan(1);
	const rows = page.getByRole('region', { name: 'Household at a glance' }).getByRole('row');
	await expect(rows).toHaveCount(members + 1);
	for (let i = 1; i <= members; i++) await expect(rows.nth(i).getByRole('cell').nth(1)).toHaveText(/^\d+$/);
	await expect(page.locator('.dash')).toBeVisible();
}

test('home, Biomarkers and home again send no request twice in a step, and keep no answer between steps', async ({ page }) => {
	const take = counted(page);
	await page.goto('/?lang=en');
	await homeLoaded(page);
	const home = take();
	expect(home[ALEX]).toBe(1);
	expect(twice(home)).toEqual([]);

	await page.locator('nav.menu a[href="/biomarkers"]').click();
	await expect(page.locator('table.bml tbody tr').first()).toBeVisible();
	await expect(page.locator('table.bml .pill').first()).toBeVisible();
	const list = take();
	expect(list[ALEX]).toBe(1);
	expect(twice(list)).toEqual([]);

	// what the server answers changed in between: the page shows the new value
	const changed = 'Synthetic value changed between the visits';
	await page.route('**/api/profiles/alex/dashboard?*', async (route) => {
		const response = await route.fetch();
		await route.fulfill({ response, json: { ...(await response.json()), subtitle: changed } });
	});
	await page.locator('nav.menu a[href="/"]').click();
	await homeLoaded(page);
	await expect(page.locator('.ph .sub')).toHaveText(changed);
	const back = take();
	expect(back[ALEX]).toBe(1);
	expect(twice(back)).toEqual([]);
});

test('a profile switch while the dashboard loads never draws the earlier profile', async ({ page }) => {
	const late = 'Synthetic late answer for Alex';
	let release = () => {};
	const held = new Promise<void>((resolve) => (release = resolve));
	await page.route('**/api/profiles/alex/dashboard?*', async (route) => {
		const response = await route.fetch();
		const body = await response.json();
		await held;
		await route.fulfill({ response, json: { ...body, subtitle: late } });
	});
	const asked = page.waitForRequest('**/api/profiles/alex/dashboard?*');
	const answered = page.waitForResponse('**/api/profiles/alex/dashboard?*');
	await page.goto('/?lang=en');
	await asked;
	const heading = page.getByRole('heading', { level: 1 });
	await expect(heading).toContainText('Alex Rivera');
	try {
		await page.getByRole('button', { name: 'Lucía Rivera', exact: true }).click();
		await expect(heading).toContainText('Lucía Rivera');
		await expect(page.locator('.dash')).toBeVisible();
	} finally {
		release();
	}
	await (await answered).finished();
	// Alex's household row takes the answer; the page of Lucía does not
	await expect(page.getByRole('region', { name: 'Household at a glance' }).getByRole('row').filter({ hasText: 'Alex Rivera' }).getByRole('cell').nth(1)).toHaveText(/^\d+$/);
	await expect(page.getByText(late)).toHaveCount(0);
	await expect(heading).toContainText('Lucía Rivera');
});

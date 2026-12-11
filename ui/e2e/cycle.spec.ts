// The Cycle page: a day picked with the keyboard is logged, a period known only by its first and last
// day is stored, and days with nothing recorded stay unknown instead of being filled in. The page fits
// a phone in the dark theme. Synthetic profile and values only.
import { expect, test as base, type Page } from '@playwright/test';

async function create(page: Page, url: string, data: Record<string, unknown>) {
	const response = await page.request.post(url, { data });
	expect(response.status(), await response.text()).toBe(201);
	return response.json();
}

const test = base.extend<{ profile: string }>({
	profile: async ({ page }, use) => {
		const slug = 'cycle-' + crypto.randomUUID().slice(0, 8);
		await create(page, '/api/household/profiles', {
			slug, display_name: 'Sam Demo', role: 'guardian', relationship: 'other'
		});
		const profile = '/api/profiles/' + slug;
		await page.addInitScript((slug) => localStorage.setItem('oh.profile', slug), slug);
		try {
			await use(profile);
		} finally {
			const deleted = await page.request.delete(profile, { params: { confirm: slug } });
			expect(deleted.ok(), await deleted.text()).toBe(true);
		}
	}
});

test.use({ timezoneId: 'Europe/Madrid', colorScheme: 'dark' });

test('a day picked with the keyboard is logged, a period is stored, and other days stay unknown', async ({ page, profile }) => {
	await page.goto('/?lang=en');
	await page.getByRole('link', { name: 'Cycle', exact: true }).click();
	await expect(page.getByRole('heading', { name: 'Cycle', exact: true, level: 1 })).toBeVisible();
	const calendar = page.locator('table.cal');
	await expect(calendar).toHaveAttribute('aria-busy', 'false');

	// Today holds the focus stop; the left arrow moves to yesterday, across a month edge if needed.
	const today = calendar.locator('button[tabindex="0"]');
	await today.focus();
	await page.keyboard.press('ArrowLeft');
	const yesterday = page.locator('button.day:focus');
	await expect(yesterday).toHaveAttribute('aria-pressed', 'true');
	await expect(yesterday).toHaveAttribute('aria-label', /: Nothing recorded$/);

	await page.getByRole('button', { name: 'Log this day' }).click();
	await page.getByRole('combobox', { name: 'Flow', exact: true }).selectOption('medium');
	await page.getByRole('checkbox', { name: 'Cramps' }).check();
	await page.getByRole('button', { name: 'Save', exact: true }).click();
	await expect(page.locator('button.day[aria-pressed="true"]')).toHaveAttribute('aria-label', /: Logged day$/);
	await expect(page.getByText('Medium · Cramps', { exact: true })).toBeVisible();

	const periods = page.getByRole('region', { name: 'Stored periods' });
	await expect(periods.getByText('No stored periods yet.')).toBeVisible();
	await periods.getByRole('button', { name: 'New period' }).click();
	await periods.getByRole('textbox', { name: 'First day', exact: true }).fill('2025-12-02');
	await periods.getByRole('textbox', { name: 'Last day', exact: true }).fill('2025-12-06');
	await periods.getByRole('button', { name: 'Save', exact: true }).click();
	await expect(periods.getByText(/2.+Dec.+2025.+6.+Dec.+2025|Dec 2, 2025.+Dec 6, 2025/)).toBeVisible();

	// The stored period marks its days without inventing daily values; the day after it stays unknown.
	const stored = await (await page.request.get(profile + '/cycle/history?from=2025-12-01&to=2025-12-31&as_of=2026-01-01')).json();
	expect(stored.entries).toEqual([]);
	expect(stored.coverage).toMatchObject({ logged: 0, in_period_only: 5, unknown: 26 });

	await page.setViewportSize({ width: 390, height: 844 });
	await expect(page.locator('body')).toHaveCSS('background-color', 'rgb(12, 20, 28)');
	expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(390);
});

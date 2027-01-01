// The Cycle page: a day picked with the keyboard is logged, a period known only by its first and last
// day is stored, and days with nothing recorded stay unknown instead of being filled in. The page fits
// a phone in the dark theme. Synthetic profile and values only.
import { Buffer } from 'node:buffer';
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

test('This month brings back the month of today with today as the calendar tab stop', async ({ page, profile }) => {
	void profile;
	await page.goto('/?lang=en');
	await page.getByRole('link', { name: 'Cycle', exact: true }).click();
	const calendar = page.locator('table.cal');
	await expect(calendar).toHaveAttribute('aria-busy', 'false');
	const month = await page.locator('#cy-month').textContent();
	await page.getByRole('button', { name: 'Previous month' }).click();
	await expect(page.locator('#cy-month')).not.toHaveText(month ?? '');
	await page.getByRole('button', { name: 'This month', exact: true }).click();
	await expect(page.locator('#cy-month')).toHaveText(month ?? '');
	const stop = calendar.locator('button[tabindex="0"]');
	await expect(stop).toHaveCount(1);
	await expect(stop).toHaveClass(/today/);
	await stop.focus();
	await expect(stop).toBeFocused();
});

/** What open emergency access does to the answer of `/api/me`: the profile is marked, and `own_scopes` stays what the own grant gives. */
async function emergency(page: Page, profile: string, missing?: string) {
	const seen = { answers: 0 };
	await page.route('**/api/me', async (route) => {
		const res = await route.fetch();
		const me = await res.json();
		for (const p of me.profiles) {
			if (profile !== '/api/profiles/' + p.slug) continue;
			p.break_glass = true;
			p.own_scopes = p.own_scopes.filter((s: string) => s !== missing);
			seen.answers++;
		}
		await route.fulfill({ response: res, json: me });
	});
	return seen;
}

test('the page stays while emergency access is open, for a person whose own access is enough', async ({ page, profile }) => {
	const seen = await emergency(page, profile);
	await page.goto('/?lang=en');
	await page.getByRole('link', { name: 'Cycle', exact: true }).click();
	await expect(page.locator('table.cal')).toHaveAttribute('aria-busy', 'false');
	await expect(page.getByRole('button', { name: 'Log this day' })).toBeVisible();
	expect(seen.answers).toBeGreaterThan(0);
});

test('emergency access does not open the page for a person whose own access is not enough', async ({ page, profile }) => {
	const seen = await emergency(page, profile, 'read:records');
	await page.goto('/?lang=en');
	await page.getByRole('link', { name: 'Cycle', exact: true }).click();
	await expect(page.getByText('This page needs access to records and to sensitive records of this profile, on the same grant.', { exact: true })).toBeVisible();
	await expect(page.locator('table.cal')).toHaveCount(0);
	expect(seen.answers).toBeGreaterThan(0);
});

// A file whose rows are long and differ from what is stored: a phone still fits the page, the
// conflict choices and the reason stay reachable, and every value shows on both sides.
test('a long import preview with conflicts fits a phone', async ({ page, profile }) => {
	await create(page, profile + '/cycle/intervals', {
		start_on: '2025-09-01', end_on: '2025-09-30', start_precision: 'month', end_precision: 'month', classification: 'reported'
	});
	await create(page, profile + '/cycle', { date: '2025-10-02', flow: 'light', pain: null, symptoms: [], note: 'Note A' });
	const long = 'Synthetic-note-without-spaces-'.repeat(30);
	const csv = ['record,date,flow,note,start,end,date_basis']
		.concat(['day,2025-10-02,light,Note B,,,'])
		.concat(['period,,,,2025-09-03,2025-09-07,recorded'])
		.concat(Array.from({ length: 40 }, (_, i) => `day,2025-11-${String(i % 28 + 1).padStart(2, '0')},medium,${long}${i},,,`).slice(0, 28))
		.join('\n');
	await page.setViewportSize({ width: 390, height: 844 });
	await page.goto('/?lang=en');
	await page.getByRole('link', { name: 'Cycle', exact: true }).click();
	const card = page.getByRole('region', { name: 'Import and download' });
	await card.locator('input[type=file]').setInputFiles({ name: 'synthetic-cycle.csv', mimeType: 'text/csv', buffer: Buffer.from(csv, 'utf8') });
	await expect(card.getByText('Note: Note B', { exact: true })).toBeVisible();
	await expect(card.getByText('Note: Note A', { exact: true })).toBeVisible();
	await expect(card.getByText(/September 2025/).first()).toBeVisible();

	const choice = card.getByRole('group', { name: /line 2/i });
	await choice.getByRole('radio', { name: "The file's values replace it" }).check();
	await card.getByRole('group', { name: /line 3/i }).getByRole('radio', { name: 'The stored record stays' }).check();
	const confirm = card.getByRole('button', { name: 'Import', exact: true });
	await expect(confirm).toBeDisabled();
	await card.getByRole('textbox', { name: 'Why the stored values are replaced' }).fill('Synthetic correction');
	await expect(confirm).toBeEnabled();
	await confirm.scrollIntoViewIfNeeded();
	await expect(confirm).toBeInViewport();
	expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(390);
	const box = await card.boundingBox();
	expect(box && box.x + box.width).toBeLessThanOrEqual(390);
});

test('another profile never keeps the previous profile\'s file', async ({ page, profile }) => {
	void profile;
	const other = 'cycle-' + crypto.randomUUID().slice(0, 8);
	await create(page, '/api/household/profiles', { slug: other, display_name: 'Robin Demo', role: 'guardian', relationship: 'other' });
	try {
		await page.goto('/?lang=en');
		await page.getByRole('link', { name: 'Cycle', exact: true }).click();
		const card = page.getByRole('region', { name: 'Import and download' });
		await card.locator('input[type=file]').setInputFiles({ name: 'synthetic-cycle.csv', mimeType: 'text/csv', buffer: Buffer.from('date,flow\n2025-10-02,light\n', 'utf8') });
		await expect(card.getByRole('button', { name: 'Import', exact: true })).toBeVisible();
		await page.getByRole('button', { name: 'Robin Demo', exact: true }).click();
		await expect(page.locator('.sub')).toHaveText('Robin Demo');
		await expect(card.getByText('synthetic-cycle.csv')).toHaveCount(0);
		await expect(card.getByRole('button', { name: 'Import', exact: true })).toHaveCount(0);
	} finally {
		const deleted = await page.request.delete('/api/profiles/' + other, { params: { confirm: other } });
		expect(deleted.ok(), await deleted.text()).toBe(true);
	}
});

test('the download keeps the name the server gives it: cycle.csv, or cycle.zip once it is split', async ({ page, profile }) => {
	await create(page, profile + '/cycle', { date: '2025-10-02', flow: 'light', pain: null, symptoms: [], note: null });
	await page.goto('/?lang=en');
	await page.getByRole('link', { name: 'Cycle', exact: true }).click();
	const card = page.getByRole('region', { name: 'Import and download' });
	const download = async () => {
		const [file] = await Promise.all([page.waitForEvent('download'), card.getByRole('link', { name: 'Download as CSV' }).click()]);
		return file.suggestedFilename();
	};
	expect(await download()).toBe('cycle.csv');

	// More bytes than one import file holds (1 MB): the server splits the export into a zip of parts.
	// Two files of 150 days with long notes stay small to import and add up to about 1.2 MB.
	const day = (i: number) => new Date(Date.UTC(2005, 0, 1) + i * 86_400_000).toISOString().slice(0, 10);
	const note = 'synthetic '.repeat(390);
	for (const first of [0, 150]) {
		const csv = ['date,flow,note'].concat(Array.from({ length: 150 }, (_, i) => `${day(first + i)},light,${note}`)).join('\n');
		const plan = await page.request.post(profile + '/cycle/import/preview', { data: { csv, filename: 'synthetic-days.csv' } });
		expect(plan.status(), await plan.text()).toBe(200);
		const { fingerprint } = await plan.json();
		await create(page, profile + '/cycle/import', { csv, filename: 'synthetic-days.csv', fingerprint });
	}
	expect(await download()).toBe('cycle.zip');
});

test('a non-UTF-8 file clears the previous preview and never submits damaged text', async ({ page, profile }) => {
	await page.goto('/?lang=en');
	await page.getByRole('link', { name: 'Cycle', exact: true }).click();
	const card = page.getByRole('region', { name: 'Import and download' });
	const input = card.locator('input[type=file]');
	const csv = '\uFEFFdate,flow,note\n2024-03-02,light,náuseas\n';
	const file = { name: 'cycle.csv', mimeType: 'text/csv' };
	const previews: string[] = [];
	page.on('request', (req) => {
		if (req.url().endsWith(profile + '/cycle/import/preview')) previews.push(req.postDataJSON().csv);
	});
	await input.setInputFiles({ ...file, buffer: Buffer.from(csv, 'utf8') });
	const confirm = card.getByRole('button', { name: 'Import', exact: true });
	await expect(confirm).toBeEnabled();
	await input.setInputFiles({ ...file, buffer: Buffer.from(csv.slice(1), 'latin1') });
	await expect(card.getByRole('alert')).toHaveText('The file is not UTF-8 text.');
	await expect(confirm).toHaveCount(0);
	expect(previews).toEqual([csv]);
	await input.setInputFiles({ ...file, buffer: Buffer.from(csv, 'utf8') });
	await expect(confirm).toBeEnabled();
	await expect(card.getByRole('alert')).toHaveCount(0);
});

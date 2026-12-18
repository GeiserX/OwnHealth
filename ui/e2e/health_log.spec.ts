import { expect, test as base, type Page } from '@playwright/test';

async function create(page: Page, url: string, data: Record<string, unknown>) {
	const response = await page.request.post(url, { data });
	expect(response.status(), await response.text()).toBe(201);
	return response.json();
}

async function assertDarkAndFits(page: Page) {
	await expect(page.locator('body')).toHaveCSS('background-color', 'rgb(12, 20, 28)');
	expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(page.viewportSize()!.width);
}

const test = base.extend<{ profile: string }>({
	profile: async ({ page }, use) => {
		const slug = 'health-log-' + crypto.randomUUID().slice(0, 8);
		await create(page, '/api/household/profiles', {
			slug, display_name: 'Noa Demo', role: 'guardian', relationship: 'other'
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

test('desktop: log half a dose and a skip, correct the amount, retract the skip', async ({ page, profile }, testInfo) => {
	const meds = profile + '/records/medication';
	const course = await create(page, meds, {
		kind: 'medication', name: 'Synthetic ibuprofen', strength: '400 mg', med_status: 'active', started: '2026-09-04'
	});
	const originalMeds = await (await page.request.get(meds + '?history=true')).json();
	await page.goto('/?lang=en');
	await page.getByRole('link', { name: 'Health log', exact: true }).click();
	await expect(page.getByRole('heading', { name: 'Health log', exact: true })).toBeVisible();

	const card = page.getByRole('region', { name: 'Doses', exact: true });
	const dialog = page.getByRole('dialog');
	const doses = card.getByRole('article', { name: 'Synthetic ibuprofen' });

	await card.getByRole('button', { name: 'Log a dose' }).click();
	await dialog.getByRole('combobox', { name: 'Medicine from your list' }).selectOption(course.id);
	await dialog.getByRole('combobox', { name: /What happened/ }).selectOption('taken');
	await dialog.getByLabel('Due at').fill('2026-09-05T08:00');
	await dialog.getByLabel('Taken at').fill('2026-09-05T08:20');
	await dialog.getByLabel('Amount').fill('0.5');
	await dialog.getByLabel('Unit', { exact: true }).fill('tablet');
	await dialog.getByRole('button', { name: 'Save', exact: true }).click();
	await expect(dialog).toBeHidden();
	await expect(doses).toHaveCount(1);
	await expect(doses.getByText('Taken', { exact: true })).toBeVisible();

	// The evening dose was skipped on purpose: it has a due time and no time taken.
	await card.getByRole('button', { name: 'Log a dose' }).click();
	await dialog.getByRole('combobox', { name: 'Medicine from your list' }).selectOption(course.id);
	await dialog.getByRole('combobox', { name: /What happened/ }).selectOption('skipped');
	await dialog.getByLabel('Due at').fill('2026-09-05T20:00');
	await dialog.getByLabel('Reason', { exact: true }).fill('Felt fine');
	await dialog.getByRole('button', { name: 'Save', exact: true }).click();
	await expect(dialog).toBeHidden();
	await expect(doses).toHaveCount(2);
	const skipped = doses.filter({ hasText: 'Skipped' });
	await expect(skipped.getByText('Felt fine')).toBeVisible();

	// A dose marked taken needs the time it was taken: the server names the field.
	await card.getByRole('button', { name: 'Log a dose' }).click();
	await dialog.getByLabel('Medicine', { exact: true }).fill('Synthetic paracetamol');
	await dialog.getByRole('combobox', { name: /What happened/ }).selectOption('taken');
	await dialog.getByLabel('Due at').fill('2026-09-05T12:00');
	await dialog.getByRole('button', { name: 'Save', exact: true }).click();
	await expect(dialog.getByRole('alert')).toHaveText('Missing or invalid value for “Taken at”.');
	await dialog.getByRole('button', { name: 'Cancel' }).click();
	await expect(dialog).toBeHidden();

	const taken = doses.filter({ hasText: '0.5' });
	await taken.getByRole('button', { name: 'Correct' }).click();
	await expect(dialog.getByLabel('Unit', { exact: true })).toHaveValue('tablet');
	await dialog.getByLabel('Amount').fill('1');
	await dialog.getByLabel('Reason for the change').fill('It was a whole tablet');
	const sent = page.waitForRequest((r) => r.url().endsWith('/correct') && r.method() === 'POST');
	await dialog.getByRole('button', { name: 'Save as new version' }).click();
	expect((await sent).postDataJSON()).toEqual({ dose: 1, correction_reason: 'It was a whole tablet' });
	await expect(dialog).toBeHidden();
	const current = doses.filter({ visible: true, hasText: 'Taken at' });
	await expect(current).toHaveCount(1);
	await expect(current.getByText('1', { exact: true })).toBeVisible();
	await assertDarkAndFits(page);
	await page.screenshot({ path: testInfo.outputPath('health-log-desktop-dark.png'), animations: 'disabled', fullPage: true });

	await skipped.getByRole('button', { name: 'Retract' }).click();
	await dialog.getByLabel('Reason for the change').fill('Logged twice');
	await dialog.getByRole('button', { name: 'Retract', exact: true }).click();
	await expect(dialog).toBeHidden();
	await card.getByText('Version history', { exact: true }).click();
	await expect(card.getByRole('article').filter({ hasText: 'Logged twice' }).getByText('Retracted', { exact: true })).toBeVisible();

	const items = (await (await page.request.get(profile + '/dose-events?history=true')).json()).items;
	expect(items.find((r: { status: string; dose_state: string }) => r.status === 'current' && r.dose_state === 'taken')).toMatchObject({
		course_id: course.id, medicine: 'Synthetic ibuprofen', dose: 1, unit: 'tablet', occurred_at: '2026-09-05T06:20:00Z'
	});
	expect(await (await page.request.get(meds + '?history=true')).json()).toEqual(originalMeds);
});

test.describe('phone', () => {
	test.use({ viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true });

	test('log a dose by name alone', async ({ page, profile }, testInfo) => {
		await page.goto('/health-log?lang=en');
		expect((await page.request.get(profile + '/dose-events')).ok()).toBe(true);
		const card = page.getByRole('region', { name: 'Doses', exact: true });
		const dialog = page.getByRole('dialog');
		await expect(card.getByText('No doses logged yet.')).toBeVisible();
		await card.getByRole('button', { name: 'Log a dose' }).click();
		await dialog.getByRole('button', { name: 'Save', exact: true }).click();
		await expect(dialog.getByRole('alert')).toHaveText('Fill in: What happened.');
		await dialog.getByLabel('Medicine', { exact: true }).fill('Synthetic vitamin D drops');
		await dialog.getByRole('combobox', { name: /What happened/ }).selectOption('unknown');
		await dialog.getByLabel('Due at').fill('2026-09-05T09:00');
		await dialog.getByRole('button', { name: 'Save', exact: true }).click();
		await expect(dialog).toBeHidden();
		const row = card.getByRole('article', { name: 'Synthetic vitamin D drops' });
		await expect(row.getByText('Not sure', { exact: true })).toBeVisible();
		await assertDarkAndFits(page);
		await page.screenshot({ path: testInfo.outputPath('health-log-phone-dark.png'), animations: 'disabled', fullPage: true });
	});
});

test('a caregiver logs a dose without seeing or sending a private course', async ({ browser, baseURL, page: owner, profile }, testInfo) => {
	const courseName = 'Synthetic private course';
	const course = await create(owner, profile + '/records/medication', {
		kind: 'medication', name: courseName, med_status: 'active', sensitivity: ['mental_health']
	});
	await create(owner, profile + '/dose-events', { course_id: course.id, dose_state: 'taken', occurred_at: '2026-09-05T08:00:00Z' });
	await create(owner, profile + '/pregnancy-episodes', { estimated_due_on: '2027-02-14', note: 'Synthetic private note' });
	const slug = profile.split('/').at(-1)!;
	const headers = { Origin: baseURL! };
	const invite = await owner.request.post('/api/household/invites', {
		headers, data: { display_name: `Pat Rivera ${slug}`, locale: 'en' }
	});
	expect(invite.status(), await invite.text()).toBe(201);
	const { user_id, code } = await invite.json();
	const grant = await owner.request.put('/api/grants', {
		headers, data: { user_id, profile: slug, role: 'caregiver', categories: ['read:records'] }
	});
	expect(grant.status(), await grant.text()).toBe(200);

	const context = await browser.newContext({ baseURL, colorScheme: 'dark', timezoneId: 'Europe/Madrid' });
	try {
		const enrolled = await context.request.post('/api/auth/enroll/password', {
			headers, data: { code, password: 'synthetic-pass-phrase-54' }
		});
		expect(enrolled.status(), await enrolled.text()).toBe(200);
		await context.addInitScript((slug) => localStorage.setItem('oh.profile', slug), slug);
		const page = await context.newPage();
		await page.goto('/health-log?lang=en');
		const card = page.getByRole('region', { name: 'Doses', exact: true });
		await expect(card.getByText('No doses logged yet.')).toBeVisible();
		// Pregnancies are always sensitive: the card says the access does not cover them, never "none".
		const pregnancies = page.getByRole('region', { name: 'Pregnancies', exact: true });
		await expect(pregnancies.getByText('Your access does not include sensitive records', { exact: false })).toBeVisible();
		await expect(pregnancies.getByRole('button', { name: 'Log a pregnancy' })).toHaveCount(0);
		await expect(pregnancies.getByText('No pregnancies logged yet.')).toHaveCount(0);
		expect(await page.content()).not.toContain('Synthetic private note');
		await card.getByRole('button', { name: 'Log a dose' }).click();
		const dialog = page.getByRole('dialog');
		const picker = dialog.getByRole('combobox', { name: 'Medicine from your list' });
		await expect(picker.getByRole('option')).toHaveCount(1);
		expect(await page.content()).not.toContain(course.id);
		expect(await page.content()).not.toContain(courseName);
		await dialog.getByLabel('Medicine', { exact: true }).fill('Synthetic paracetamol');
		await dialog.getByRole('combobox', { name: /What happened/ }).selectOption('taken');
		await dialog.getByLabel('Taken at').fill('2026-09-05T10:00');
		await dialog.getByRole('button', { name: 'Save', exact: true }).click();
		await expect(dialog).toBeHidden();
		const row = card.getByRole('article', { name: 'Synthetic paracetamol' });
		await row.getByRole('button', { name: 'Correct' }).click();
		await expect(dialog.getByRole('combobox', { name: 'Medicine from your list' })).toHaveCount(0);
		await expect(dialog.getByText('Only someone who can see every record can change a link.', { exact: false })).toBeVisible();
		await page.screenshot({ path: testInfo.outputPath('health-log-caregiver-dark.png'), animations: 'disabled', fullPage: true });
		expect(await page.content()).not.toContain(courseName);
	} finally {
		await context.close();
	}
});

test('desktop: log a pregnancy known by its month, then its end, with the label it always carries', async ({ page, profile }) => {
	await page.goto('/health-log?lang=en');
	const card = page.getByRole('region', { name: 'Pregnancies', exact: true });
	const dialog = page.getByRole('dialog');
	const entries = card.getByRole('article', { name: 'Pregnancy', exact: true });
	await expect(card.getByText('No pregnancies logged yet.')).toBeVisible();

	await card.getByRole('button', { name: 'Log a pregnancy' }).click();
	await dialog.getByLabel('Started on').fill('2026-03-17');
	await dialog.getByRole('combobox', { name: 'How exact the start date is' }).selectOption('month');
	await dialog.getByLabel('Estimated due date').fill('2026-12-05');
	await dialog.getByRole('combobox', { name: 'Dates based on' }).selectOption('lmp');
	// Only the month is known: the start is that month's first day, and the server names the field.
	await dialog.getByRole('button', { name: 'Save', exact: true }).click();
	await expect(dialog.getByRole('alert')).toHaveText('Missing or invalid value for “Started on”.');
	await dialog.getByLabel('Started on').fill('2026-03-01');
	await dialog.getByRole('button', { name: 'Save', exact: true }).click();
	await expect(dialog).toBeHidden();
	await expect(entries).toHaveCount(1);
	await expect(entries.getByText('Month only', { exact: true })).toBeVisible();
	await expect(entries.getByText('sensitive', { exact: true })).toBeVisible();

	await entries.getByRole('button', { name: 'Correct' }).click();
	await dialog.getByLabel('Ended on').fill('2026-11-30');
	await dialog.getByRole('combobox', { name: 'Outcome' }).selectOption('live_birth');
	await dialog.getByLabel('Reason for the change').fill('Born');
	const sent = page.waitForRequest((r) => r.url().endsWith('/correct') && r.method() === 'POST');
	await dialog.getByRole('button', { name: 'Save as new version' }).click();
	expect((await sent).postDataJSON()).toEqual({ ended_on: '2026-11-30', outcome: 'live_birth', correction_reason: 'Born' });
	await expect(dialog).toBeHidden();
	await expect(entries.filter({ visible: true }).getByText('Live birth', { exact: true })).toBeVisible();

	const items = (await (await page.request.get(profile + '/pregnancy-episodes?history=true')).json()).items;
	expect(items).toHaveLength(2);
	expect(items.find((r: { status: string }) => r.status === 'current')).toMatchObject({
		start_on: '2026-03-01', start_precision: 'month', estimated_due_on: '2026-12-05', ended_on: '2026-11-30',
		outcome: 'live_birth', dating_source: 'lmp', sensitivity: ['reproductive']
	});
	await assertDarkAndFits(page);
});

test('dose picker distinguishes versions, rejects a clock gap and shows a small amount', async ({ page, profile }) => {
	const path = profile + '/records/medication';
	const plan = { kind: 'medication', name: 'Synthetic tablets', strength: '1 mg', med_status: 'active', started: '2026-03-02' };
	const first = await create(page, path, { ...plan, dose_text: '1 tablet' });
	await create(page, path + '/' + first.id + '/correct', { ...plan, dose_text: '2 tablets', reason: 'Plan changed' });
	await page.goto('/health-log?lang=en');
	const card = page.getByRole('region', { name: 'Doses', exact: true });
	await card.getByRole('button', { name: 'Log a dose' }).click();
	const dialog = page.getByRole('dialog');
	const picker = dialog.getByRole('combobox', { name: 'Medicine from your list' });
	await expect(picker.locator('option').filter({ hasText: /1 tablet · 2026-03-02 · Replaced/ })).toHaveCount(1);
	await expect(picker.locator('option').filter({ hasText: /2 tablets · 2026-03-02 · Current/ })).toHaveCount(1);
	await picker.selectOption(first.id);
	await dialog.getByRole('combobox', { name: /What happened/ }).selectOption('taken');
	await dialog.getByLabel('Taken at').fill('2026-03-29T02:30');
	await dialog.getByLabel('Amount').fill('0.001');
	await dialog.getByLabel('Unit', { exact: true }).fill('mg');
	const save = dialog.getByRole('button', { name: 'Save', exact: true });
	await save.click();
	await expect(dialog.getByRole('alert')).toHaveText('This time does not exist on this date in your time zone.');
	await dialog.getByLabel('Taken at').fill('2026-03-29T01:30');
	await save.click();
	await expect(dialog).toBeHidden();
	await expect(card.getByText('0.001', { exact: true })).toBeVisible();
});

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
		const slug = 'care-plans-' + crypto.randomUUID().slice(0, 8);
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

test('desktop: add, revise, link and retract a supplement plan without changing its course', async ({ page, profile }, testInfo) => {
	const plans = profile + '/supplement-plans';
	const meds = profile + '/records/medication';
	const course = await create(page, meds, {
		kind: 'supplement', name: 'Synthetic omega-3 course', strength: '1000 mg', med_status: 'active', started: '2026-09-04'
	});
	const originalMeds = await (await page.request.get(meds + '?history=true')).json();
	await create(page, profile + '/appointments', {
		title: 'Synthetic clinic follow-up', starts_at: '2027-02-12T10:30:00+01:00',
		location: 'Demo North Clinic', prep: 'Previous demo results and questions'
	});
	await page.goto('/?lang=en');
	await page.getByRole('link', { name: 'Care plans', exact: true }).click();
	await expect(page.getByRole('heading', { name: 'Care plans', exact: true })).toBeVisible();

	const card = page.getByRole('region', { name: 'Supplement plans', exact: true });
	const title = 'Synthetic omega-3 plan';
	const row = card.getByRole('article', { name: title });
	const dialog = page.getByRole('dialog');
	await card.getByRole('button', { name: 'New supplement plan' }).click();
	await dialog.getByLabel('Supplement name').fill(title);
	await dialog.getByLabel('Dose', { exact: true }).fill('1000 mg');
	await dialog.getByLabel('Schedule', { exact: true }).fill('Once a day');
	await dialog.getByLabel('Reason', { exact: true }).fill('Demo personal decision');
	await dialog.getByLabel('Starts on', { exact: true }).fill('2026-09-04');
	await dialog.getByLabel('End date', { exact: true }).fill('2027-06-04');
	await dialog.getByRole('button', { name: 'Save', exact: true }).click();
	await expect(dialog).toBeHidden();
	await expect(row.getByText('Planned', { exact: true })).toBeVisible();

	await row.getByRole('button', { name: 'Correct' }).click();
	await dialog.getByRole('combobox', { name: 'Decision', exact: true }).selectOption('taking');
	await dialog.getByLabel('Reason for the change').fill('Demo decision updated');
	await dialog.getByRole('button', { name: 'Save as new version' }).click();
	await expect(row.getByText('Taking', { exact: true })).toBeVisible();

	await row.getByRole('button', { name: 'Correct' }).click();
	const coursePicker = dialog.getByRole('combobox', { name: 'Linked supplement course', exact: true });
	await expect(coursePicker.getByRole('option', { name: /Synthetic omega-3 course/ })).toHaveCount(1);
	await coursePicker.selectOption(course.id);
	await dialog.getByRole('button', { name: 'Save as new version' }).click();
	await expect(row.getByRole('link', { name: 'Synthetic omega-3 course 1000 mg' })).toHaveAttribute('href', '/drug-check');
	await assertDarkAndFits(page);
	await page.screenshot({ path: testInfo.outputPath('care-plans-desktop-dark.png'), animations: 'disabled', fullPage: true });

	await row.getByRole('button', { name: 'Retract' }).click();
	await dialog.getByLabel('Reason for the change').fill('Demo entry withdrawn');
	await dialog.getByRole('button', { name: 'Retract', exact: true }).click();
	await expect(dialog).toBeHidden();
	await expect(row.filter({ visible: true })).toHaveCount(0);
	await card.getByText('Version history', { exact: true }).click();
	const retracted = row.filter({ hasText: 'Demo entry withdrawn' });
	await expect(retracted.getByText('Retracted', { exact: true })).toBeVisible();
	await expect(retracted.getByRole('button')).toHaveCount(0);
	const versions = (await (await page.request.get(plans + '?history=true')).json()).items;
	expect(versions.find((entry: { name: string; status: string }) => entry.name === title && entry.status === 'retracted')).toMatchObject({
		decision: 'taking', course_id: course.id, starts_on: '2026-09-04', ends_on: '2027-06-04'
	});
	expect(await (await page.request.get(meds + '?history=true')).json()).toEqual(originalMeds);
});

test.describe('phone', () => {
	test.use({ viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true });

	test('add an appointment with preparation, then record completion separately', async ({ page, profile }, testInfo) => {
		const appointments = profile + '/appointments';
		const visit = await create(page, profile + '/records/visit', {
			period_start: '2027-02-11T23:30:00Z', reason_text: 'Synthetic completed visit', provider_name: 'Demo North Clinic'
		});
		await page.goto('/care-plans?lang=en');
		const title = 'Synthetic appointment';
		const planned = page.getByRole('region', { name: 'Planned appointments', exact: true });
		const completed = page.getByRole('region', { name: 'Completed appointments', exact: true });
		const dialog = page.getByRole('dialog');
		const prep = 'Demo test results and questions for the clinician.';
		await page.getByRole('button', { name: 'New appointment' }).click();
		await dialog.getByLabel('Appointment title').fill(title);
		await dialog.getByLabel('Starts at').fill('2027-02-12T10:30');
		await dialog.getByLabel('Clinician').fill('Dr. Demo');
		await dialog.getByLabel('Location').fill('Demo North Clinic');
		await dialog.getByLabel('Preparation').fill('a'.repeat(4001));
		await dialog.getByRole('button', { name: 'Save', exact: true }).click();
		await expect(dialog.getByRole('alert')).toHaveText('Up to 4000 characters.');
		await dialog.getByLabel('Preparation').fill(prep);
		await dialog.getByRole('button', { name: 'Save', exact: true }).click();

		const plannedRow = planned.getByRole('article', { name: title });
		await expect(plannedRow.getByText(prep)).toBeVisible();
		await expect(plannedRow.getByText(/10:30/)).toBeVisible();
		await expect(completed.getByRole('article')).toHaveCount(0);
		await assertDarkAndFits(page);
		await page.screenshot({ path: testInfo.outputPath('care-plans-phone-dark.png'), animations: 'disabled', fullPage: true });

		await plannedRow.getByRole('button', { name: 'Correct' }).click();
		await expect(dialog.getByLabel('Preparation')).toHaveValue(prep);
		await dialog.getByRole('combobox', { name: 'Status', exact: true }).selectOption('completed');
		const visits = dialog.getByRole('combobox', { name: 'Linked visit', exact: true });
		await expect(visits.getByRole('option', { name: 'Synthetic completed visit · 12 Feb 2027' })).toHaveCount(1);
		await visits.selectOption(visit.id);
		await dialog.getByRole('button', { name: 'Save as new version' }).click();
		const completedRow = completed.getByRole('article', { name: title });
		await expect(completedRow.getByRole('link', { name: 'Synthetic completed visit' })).toHaveAttribute('href', '/timeline');
		await expect(plannedRow).toHaveCount(0);

		await completedRow.getByRole('button', { name: 'Retract' }).click();
		await dialog.getByLabel('Reason for the change').fill('Demo duplicate appointment');
		await dialog.getByRole('button', { name: 'Retract', exact: true }).click();
		await expect(completedRow).toHaveCount(0);
		const versions = (await (await page.request.get(appointments + '?history=true')).json()).items;
		expect(versions.find((entry: { title: string; status: string }) => entry.title === title && entry.status === 'retracted')).toMatchObject({
			visit_id: visit.id, appointment_status: 'completed', starts_at: '2027-02-12T09:30:00Z', prep
		});
	});
});

test('a restricted caregiver corrects a plan without seeing or sending its hidden link', async ({ browser, baseURL, page: owner, profile }, testInfo) => {
	const plans = profile + '/supplement-plans';
	const courseName = 'Synthetic private supplement course';
	const course = await create(owner, profile + '/records/medication', {
		kind: 'supplement', name: courseName, sensitivity: ['mental_health']
	});
	const title = 'Synthetic caregiver supplement plan';
	const original = await create(owner, plans, { name: title, decision: 'planned', course_id: course.id });
	const slug = profile.split('/').at(-1)!;
	const headers = { Origin: baseURL! };
	const invite = await owner.request.post('/api/household/invites', {
		headers, data: { display_name: 'Pat Rivera', locale: 'en' }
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
		await page.goto('/care-plans?lang=en');
		const row = page.getByRole('article', { name: title });
		await expect(row).toBeVisible();
		expect(await page.content()).not.toContain(course.id);
		expect(await page.content()).not.toContain(courseName);

		await row.getByRole('button', { name: 'Correct' }).click();
		const dialog = page.getByRole('dialog');
		await expect(dialog.getByRole('combobox', { name: 'Linked supplement course' })).toHaveCount(0);
		await expect(dialog.getByText('Only someone who can see every record can change this link.', { exact: false })).toBeVisible();
		expect(await page.content()).not.toContain(course.id);
		expect(await page.content()).not.toContain(courseName);
		await dialog.getByRole('combobox', { name: 'Decision', exact: true }).selectOption('taking');
		await page.screenshot({ path: testInfo.outputPath('care-plans-caregiver-dark.png'), animations: 'disabled', fullPage: true });

		const sent = page.waitForRequest((request) => request.url().endsWith(`${plans}/${original.id}/correct`) && request.method() === 'POST');
		await dialog.getByRole('button', { name: 'Save as new version' }).click();
		const payload = (await sent).postDataJSON();
		expect(payload).not.toHaveProperty('course_id');
		expect(payload).not.toHaveProperty('keep_link');
		await expect(dialog).toBeHidden();
		await expect(row.getByText('Taking', { exact: true })).toBeVisible();
		await page.getByText('Version history', { exact: true }).click();
		await expect(row.getByText('Corrected', { exact: true })).toBeVisible();
		expect(await page.content()).not.toContain(course.id);
		expect(await page.content()).not.toContain(courseName);

		const response = await owner.request.get(plans);
		expect(response.ok(), await response.text()).toBe(true);
		expect((await response.json()).items).toEqual([
			expect.objectContaining({ supersedes: original.id, course_id: course.id, decision: 'taking' })
		]);
	} finally {
		await context.close();
	}
});

test('a care plan card shows a link-loading error and retries', async ({ page, profile }) => {
	const visit = await create(page, profile + '/records/visit', {
		period_start: '2027-02-12T10:30:00Z', reason_text: 'Synthetic follow-up visit'
	});
	await create(page, profile + '/appointments', {
		title: 'Synthetic linked appointment', starts_at: '2027-02-12T10:30:00Z',
		appointment_status: 'completed', visit_id: visit.id
	});
	let attempts = 0;
	await page.route(`**${profile}/records/visit?*`, (route) => ++attempts === 1
		? route.fulfill({ status: 503, json: { detail: { code: 'test_link_load', message: 'Demo visit list failed to load.' } } })
		: route.continue());

	await page.goto('/care-plans?lang=en');
	const card = page.getByRole('region', { name: 'Appointments', exact: true });
	await expect(card.getByRole('alert')).toHaveText('Demo visit list failed to load.');
	await expect(card.getByText('The linked record is unavailable.')).toHaveCount(0);
	await card.getByRole('button', { name: 'Retry', exact: true }).click();
	await expect(card.getByRole('link', { name: 'Synthetic follow-up visit' })).toBeVisible();
	await expect(card.getByRole('alert')).toHaveCount(0);
	expect(attempts).toBe(2);
});

// An appointment across the night clocks go back: in New York 05:45Z to 06:15Z on 7 November 2027
// shows as 01:45 to 01:15. It lasts 30 minutes, so a correction of its title alone must save, with
// the two times it had: the end's field takes no wall-clock minimum that would refuse it.
test.describe('across the end of summer time', () => {
	test.use({ timezoneId: 'America/New_York' });

	test('an appointment whose end shows before its start on the clock still saves a correction', async ({ page, profile }) => {
		const appointments = profile + '/appointments';
		const made = await create(page, appointments, {
			title: 'Synthetic night appointment', starts_at: '2027-11-07T05:45:00Z', ends_at: '2027-11-07T06:15:00Z'
		});
		await page.goto('/care-plans?lang=en');
		const planned = page.getByRole('region', { name: 'Planned appointments', exact: true });
		const dialog = page.getByRole('dialog');
		await planned.getByRole('article', { name: 'Synthetic night appointment' }).getByRole('button', { name: 'Correct' }).click();
		await expect(dialog.getByLabel('End date and time')).toHaveValue('2027-11-07T01:15');
		await dialog.getByLabel('Appointment title').fill('Synthetic night appointment, renamed');
		const sent = page.waitForRequest((r) => r.url().endsWith(`${appointments}/${made.id}/correct`) && r.method() === 'POST');
		await dialog.getByRole('button', { name: 'Save as new version' }).click();
		const payload = (await sent).postDataJSON();
		expect([Date.parse(payload.starts_at), Date.parse(payload.ends_at)]).toEqual([Date.parse('2027-11-07T05:45:00Z'), Date.parse('2027-11-07T06:15:00Z')]);
		await expect(dialog).toBeHidden();
		await expect(planned.getByRole('article', { name: 'Synthetic night appointment, renamed' })).toBeVisible();
	});
});

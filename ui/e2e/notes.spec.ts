import { expect, test as base, type Page } from '@playwright/test';

async function create(page: Page, url: string, data: Record<string, unknown>) {
	const response = await page.request.post(url, { data });
	expect(response.status(), await response.text()).toBe(201);
	return response.json();
}

const test = base.extend<{ profile: string }>({
	profile: async ({ page }, use) => {
		const slug = 'notes-' + crypto.randomUUID().slice(0, 8);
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

test('a retracted note stays readable and its text can be written again', async ({ page, profile }, testInfo) => {
	const body = 'Synthetic question about the knee';
	const note = await create(page, profile + '/notes', { kind: 'visit_prep', body });
	const retracted = await page.request.post(`${profile}/notes/${note.id}/retract`, { data: { reason: 'Synthetic mistake' } });
	expect(retracted.ok(), await retracted.text()).toBe(true);

	await page.goto('/notes?lang=en');
	await expect(page.getByRole('heading', { name: 'Other notes' })).toBeVisible();
	await expect(page.getByText('No notes yet.')).toBeVisible();
	await page.getByText('Retracted notes (1)').click();
	const row = page.getByRole('article', { name: 'Visit preparation' });
	await row.getByRole('button', { name: 'Open' }).click();
	await expect(row.getByText(body)).toBeVisible();
	await expect(row.getByText('Retracted: Synthetic mistake')).toBeVisible();
	await page.screenshot({ path: testInfo.outputPath('notes-retracted-dark.png'), animations: 'disabled', fullPage: true });

	await row.getByRole('button', { name: 'Write it again' }).click();
	const dialog = page.getByRole('dialog', { name: 'Write it again · Visit preparation' });
	await expect(dialog.getByRole('textbox', { name: 'Text' })).toHaveValue(body);
	await dialog.getByRole('button', { name: 'Save', exact: true }).click();
	await expect(dialog).toBeHidden();

	const listed = await (await page.request.get(profile + '/notes')).json();
	expect(listed.items).toEqual([expect.objectContaining({ kind: 'visit_prep', status: 'current', supersedes: null })]);
	expect(listed.items[0].id).not.toBe(note.id);
	const saved = await page.request.get(`${profile}/notes/${listed.items[0].id}`);
	expect(saved.ok(), await saved.text()).toBe(true);
	expect((await saved.json()).body).toBe(body);
	await expect(page.getByText('No notes yet.')).toBeHidden();
});

test('a caregiver without sensitive access is told why a first narrative cannot be started', async ({ browser, baseURL, page: owner, profile }, testInfo) => {
	const hidden = 'Synthetic private current state';
	const privateNote = await create(owner, profile + '/notes', { kind: 'current_state', body: hidden, sensitivity: ['mental_health'] });
	await create(owner, profile + '/notes', { kind: 'visit_prep', body: 'Synthetic questions for the clinic' });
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
		await page.goto('/notes?lang=en');
		const why = 'Starting this text needs access to sensitive notes, because an earlier version may hold sensitive text.';
		for (const name of ['Current state', 'Profile narrative']) {
			const card = page.getByRole('region', { name, exact: true });
			await expect(card.getByText(why)).toBeVisible();
			await expect(card.getByRole('button', { name: 'New text' })).toHaveCount(0);
		}
		// The current state the caregiver cannot see reads like no current state at all.
		await expect(page.getByText('No current state yet.', { exact: false })).toBeVisible();
		const content = await page.content();
		expect(content).not.toContain(hidden);
		expect(content).not.toContain(privateNote.id);
		// The new-note form offers no kind the caregiver could not save.
		await page.getByRole('button', { name: 'New note' }).click();
		const kinds = page.getByRole('dialog').getByRole('combobox', { name: 'Type' });
		await expect(kinds).toBeVisible();
		await expect(kinds.getByRole('option', { name: 'Note', exact: true })).toHaveCount(1);
		await expect(kinds.locator('option[value="current_state"], option[value="profile_narrative"]')).toHaveCount(0);
		await page.screenshot({ path: testInfo.outputPath('notes-caregiver-dark.png'), animations: 'disabled', fullPage: true });
		await page.getByRole('dialog').getByRole('button', { name: 'Cancel' }).click();

		// A note that shows no appointment may link one the caregiver cannot see: the form says why
		// it offers no appointment instead of one the server would refuse.
		await page.getByRole('article', { name: 'Visit preparation' }).getByRole('button', { name: 'Open' }).click();
		await page.getByRole('button', { name: 'Correct', exact: true }).click();
		const editor = page.getByRole('dialog', { name: 'Correct · Visit preparation' });
		await expect(editor.getByText('Linking an appointment to this note needs access to sensitive notes', { exact: false })).toBeVisible();
		await expect(editor.getByRole('combobox', { name: 'Appointment' })).toHaveCount(0);
	} finally {
		await context.close();
	}
});

test('an appointment filter from one profile is dropped on another profile', async ({ page, profile }) => {
	const appointment = await create(page, profile + '/appointments', {
		title: 'Synthetic knee review', starts_at: '2027-03-02T09:00:00+01:00'
	});
	await page.goto(`/notes?appointment=${appointment.id}&lang=en`);
	await expect(page.getByText('Notes for this appointment', { exact: false })).toBeVisible();
	await page.getByRole('button', { name: 'Alex Rivera', exact: true }).click();
	await expect(page.locator('.ph .sub')).toContainText('Alex Rivera');
	await expect(page).not.toHaveURL(/appointment=/);
	await expect(page.getByText('Notes for this appointment', { exact: false })).toHaveCount(0);
});

test('a failed lookup of citable records is shown and can be retried', async ({ page, profile }) => {
	expect(profile).toMatch(/notes-/);
	let failing = true;
	await page.route('**/records/procedure**', async (route) => {
		if (failing) await route.fulfill({ status: 503, json: { code: 'unavailable', message: 'Synthetic outage' } });
		else await route.continue();
	});
	await page.goto('/notes?lang=en');
	await expect(page.getByText('Could not load')).toBeVisible();
	failing = false;
	await page.getByRole('button', { name: 'Retry' }).click();
	await expect(page.getByText('Could not load')).toHaveCount(0);
});

test('an appointment that stops being available leaves the correction editable', async ({ page, profile }) => {
	const appointment = await create(page, profile + '/appointments', {
		title: 'Synthetic eye check', starts_at: '2027-04-06T11:00:00+02:00'
	});
	await create(page, profile + '/notes', { kind: 'visit_prep', body: 'Synthetic questions about the eyes' });
	await page.goto('/notes?lang=en');
	await page.getByRole('article', { name: 'Visit preparation' }).getByRole('button', { name: 'Open' }).click();
	await page.getByRole('button', { name: 'Correct', exact: true }).click();
	const dialog = page.getByRole('dialog', { name: 'Correct · Visit preparation' });
	await dialog.getByRole('combobox', { name: 'Appointment' }).selectOption(appointment.id);
	await dialog.getByLabel('Reason for the change').fill('Synthetic link');
	// Someone else retracts the appointment before this person saves.
	const retracted = await page.request.post(`${profile}/appointments/${appointment.id}/retract`, { data: { reason: 'Synthetic cancel' } });
	expect(retracted.ok(), await retracted.text()).toBe(true);
	const save = dialog.getByRole('button', { name: 'Save as new version' });
	await save.click();
	await expect(dialog.getByRole('alert')).toBeVisible();
	await expect(save).toBeEnabled();
	await dialog.getByRole('combobox', { name: 'Appointment' }).selectOption('');
	await save.click();
	await expect(dialog).toBeHidden();
	const listed = await (await page.request.get(profile + '/notes')).json();
	expect(listed.items).toEqual([expect.objectContaining({ kind: 'visit_prep', status: 'current', appointment_id: null })]);
});

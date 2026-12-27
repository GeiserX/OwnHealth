import { expect, test as base, type Page } from '@playwright/test';

async function create(page: Page, url: string, data: Record<string, unknown>) {
	const response = await page.request.post(url, { data });
	expect(response.status(), await response.text()).toBe(201);
	return response.json();
}

const test = base.extend<{ profile: string }>({
	profile: async ({ page }, use) => {
		const slug = 'questions-' + crypto.randomUUID().slice(0, 8);
		await create(page, '/api/household/profiles', {
			slug, display_name: 'Lucía Rivera', role: 'guardian', relationship: 'other'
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

test.use({ colorScheme: 'dark' });

for (const viewport of [{ width: 1280, height: 900 }, { width: 390, height: 844 }]) {
	test(`ticked questions show in the preview and print, at ${viewport.width} px`, async ({ page, profile }, testInfo) => {
		await page.setViewportSize(viewport);
		const appointment = await create(page, profile + '/appointments', {
			title: 'Synthetic review', starts_at: '2030-02-12T10:30:00+01:00', prep: '- [ ] Ask about ferritin?'
		});
		await create(page, profile + '/notes', {
			kind: 'visit_prep', title: 'Synthetic questions', appointment_id: appointment.id,
			body: '- Is 10⁹/L high?\n- A question that stays home?\n- ' + 'A long question '.repeat(20) + '?'
		});
		await create(page, profile + '/notes', { kind: 'visit_prep', body: 'A question for another day?' });

		await page.goto('/care-plans?lang=en');
		await page.getByRole('article', { name: 'Synthetic review' }).getByRole('link', { name: 'Questions for the visit' }).click();
		await expect(page.getByRole('checkbox')).toHaveCount(4);
		await expect(page.getByRole('group', { name: /Preparation: Synthetic review/ }).getByRole('checkbox', { name: 'Ask about ferritin?', exact: true })).toBeVisible();
		const preview = page.getByRole('button', { name: 'Preview the sheet' });
		const make = page.getByRole('button', { name: 'Make the PDF' });
		await expect(page.getByText('No question is selected.')).toBeVisible();
		await expect(preview).toBeDisabled();
		await expect(make).toBeDisabled();

		await page.getByRole('checkbox', { name: 'Is 10⁹/L high?' }).focus();
		await page.keyboard.press('Space');
		await page.getByRole('checkbox', { name: /^A long question/ }).check();
		await page.getByRole('checkbox', { name: 'Ask about ferritin?' }).check();
		await expect(page.getByText('Selected: 3')).toBeVisible();
		await preview.click();
		const sheet = page.getByRole('article', { name: 'Questions for the visit' });
		await expect(sheet.getByRole('listitem')).toHaveCount(3);
		await expect(sheet.getByRole('listitem').first()).toContainText('Ask about ferritin?');
		await expect(sheet.getByText('Is 10^9/L high?')).toBeVisible();
		await expect(sheet.getByText('A question that stays home?')).toHaveCount(0);
		expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(viewport.width);
		await page.screenshot({ path: testInfo.outputPath('visit-questions-dark.png'), animations: 'disabled', fullPage: true });

		// another language is another sheet: the preview goes, and nothing prints before a new one
		await page.getByRole('radio', { name: 'Español' }).check();
		await expect(sheet).toHaveCount(0);
		await expect(make).toBeDisabled();
		await preview.click();
		await expect(page.getByRole('article', { name: 'Preguntas para la consulta' })).toBeVisible();

		const printed = page.waitForRequest((r) => r.url().endsWith('/visit-questions.pdf'));
		await make.click();
		expect((await printed).postData()).not.toContain('long question');
		await expect(page.getByRole('link', { name: 'Download PDF' })).toHaveAttribute('download', /^ownhealth-visit-questions-.*-es-.*\.pdf$/);

		await page.getByRole('link', { name: 'All questions' }).click();
		await expect(page.getByRole('checkbox')).toHaveCount(5);
		await expect(page.getByRole('checkbox', { checked: true })).toHaveCount(0);
	});
}

test('a question withdrawn after it was ticked leaves the list and does not print', async ({ page, profile }) => {
	const note = await create(page, profile + '/notes', { kind: 'visit_prep', body: 'A question soon withdrawn?' });
	await create(page, profile + '/notes', { kind: 'visit_prep', body: 'A question that stays?' });
	await page.goto('/care-plans/questions?lang=en');
	for (const name of ['A question soon withdrawn?', 'A question that stays?']) await page.getByRole('checkbox', { name }).check();
	const retracted = await page.request.post(`${profile}/notes/${note.id}/retract`, { data: { reason: 'Synthetic mistake' } });
	expect(retracted.ok(), await retracted.text()).toBe(true);
	await page.getByRole('button', { name: 'Preview the sheet' }).click();
	await expect(page.getByRole('alert')).toHaveText('Some of these questions are no longer available. The list has been refreshed.');
	await expect(page.getByRole('checkbox')).toHaveCount(1);
	await expect(page.getByRole('checkbox', { name: 'A question that stays?' })).toBeChecked();
	await page.getByRole('button', { name: 'Preview the sheet' }).click();
	await expect(page.getByRole('article').getByRole('listitem')).toHaveCount(1);
});

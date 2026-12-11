// A feature this install has off (GET /api/me `features`): the controls it turns off say why to a
// screen reader and on hover, by pointing at the note that says it is off; and the watched folder's
// form still saves an existing folder source, so a manager can rename it or turn it off. The e2e
// server runs imaging on, so these checks turn a feature off in the /api/me answer the page reads.
import { expect, test, type Page } from '@playwright/test';

/** The page reads /api/me with these features turned off. */
async function turnOff(page: Page, off: string[]) {
	await page.route('**/api/me', async (route) => {
		const response = await route.fetch();
		const me = await response.json();
		for (const f of off) me.features = { ...me.features, [f]: { on: false, settings: me.features?.[f]?.settings ?? [] } };
		await route.fulfill({ response, json: me });
	});
}

function collectPageErrors(page: Page): string[] {
	const errors: string[] = [];
	page.on('pageerror', (e) => errors.push(e.message));
	return errors;
}

test('the imaging import buttons say imaging is off, to a screen reader and on hover', async ({ page }) => {
	const errors = collectPageErrors(page);
	await turnOff(page, ['imaging']);
	await page.goto('/imaging?lang=en');
	const note = page.locator('#feat-off-imaging');
	await expect(note).toContainText('Medical imaging is off on this server.');
	for (const name of ['Import DICOM folder / CD', 'Import a zip']) {
		const button = page.getByRole('button', { name, exact: true });
		await expect(button).toBeDisabled();
		await expect(button).toHaveAttribute('aria-describedby', 'feat-off-imaging');
		await expect(button).toHaveAttribute('title', 'Medical imaging is off on this server.');
		await expect(button).toHaveAccessibleDescription(/Medical imaging is off on this server\./);
	}
	expect(errors).toEqual([]);
});

test('a new watched folder is held back while the folder is off, and an existing one still saves', async ({ page }) => {
	const errors = collectPageErrors(page);
	await turnOff(page, ['inbox_folder']);
	await page.goto('/inbox?lang=en');

	// a new folder source: the note, and the Add button that points at it
	await page.getByRole('button', { name: 'Add source', exact: true }).first().click();
	const form = page.locator('form.sf');
	await form.getByRole('radio', { name: 'Watched folder', exact: true }).click();
	await expect(form.locator('#feat-off-inbox_folder')).toContainText('The watched folder is off on this server.');
	const add = form.getByRole('button', { name: 'Add source', exact: true });
	await expect(add).toBeDisabled();
	await expect(add).toHaveAccessibleDescription(/The watched folder is off on this server\./);
	await form.getByRole('button', { name: 'Cancel', exact: true }).click();
	await expect(form).toHaveCount(0);

	// the demo household's scanner folder: the form says the folder is off, and Save still works
	const card = page.locator('article.srccard', { hasText: 'Escáner del salón' });
	await card.getByRole('button', { name: 'Edit', exact: true }).click();
	const edit = page.locator('form.sf');
	await expect(edit.locator('#feat-off-inbox_folder')).toBeVisible();
	const save = edit.getByRole('button', { name: 'Save', exact: true });
	await expect(save).toBeEnabled();
	await expect(save).not.toHaveAttribute('aria-describedby', /.+/);
	const patched = page.waitForResponse((r) => r.request().method() === 'PATCH' && /\/api\/inboxes\/[^/]+$/.test(r.url()));
	await save.click();
	expect((await patched).status()).toBe(200);
	await expect(edit).toHaveCount(0);
	expect(errors).toEqual([]);
});

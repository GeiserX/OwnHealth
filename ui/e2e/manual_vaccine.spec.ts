// A vaccine entered by hand with its dose number (Cronología > Registros > Vacuna > Añadir a mano).
// The dose is a number input, and Svelte binds a number to it, not text: the form must read it as a
// number when it saves, and again when a correction changes it. A dose number starts at 1. The
// Records list names the dose, so two doses of one vaccine read apart.
import { expect, test } from '@playwright/test';

test('a vaccine with a dose number saves by hand, and a correction changes the dose', async ({ page }) => {
	const errors: string[] = [];
	page.on('pageerror', (e) => errors.push(e.message));
	const vaccine = `Tétanos e2e ${Date.now()}`;
	await page.goto('/timeline?lang=es');
	await expect(page.locator('html')).toHaveAttribute('lang', 'es');
	const card = page.locator('.card').filter({ has: page.getByRole('heading', { name: /^Registros/ }) });
	await card.getByRole('group', { name: 'Qué añadir' }).getByRole('button', { name: 'Vacuna', exact: true }).click();
	await card.getByRole('button', { name: 'Añadir a mano' }).click();

	const dialog = page.getByRole('dialog');
	const add = dialog.getByRole('form', { name: 'Añadir a mano' });
	await add.getByLabel('Vacuna', { exact: true }).fill(vaccine);
	await add.getByLabel('Fecha', { exact: true }).fill('2024-05-02');
	// a dose number starts at 1 (FHIR positiveInt): 0 and 100 keep the form open, the browser says why
	const dose = add.getByLabel('N.º de dosis');
	for (const bad of ['0', '100']) {
		await dose.fill(bad);
		await add.getByRole('button', { name: 'Guardar', exact: true }).click();
		await expect(add).toBeVisible();
		expect(await dose.evaluate((el: HTMLInputElement) => el.validity.valid)).toBe(false);
	}
	await dose.fill('1');
	await add.getByRole('button', { name: 'Guardar', exact: true }).click();
	// saved: the dialog closes and the record is in the list, with no error shown
	await expect(dialog).toBeHidden();
	const row = card.locator('div', { has: page.getByText(vaccine, { exact: true }) }).filter({ has: page.getByRole('button', { name: 'Corregir' }) }).last();
	await expect(row).toContainText('2024-05-02');
	await expect(row).toContainText('N.º de dosis 1');

	// The correction form pre-fills the dose as text; changing it binds a number again.
	await row.getByRole('button', { name: 'Corregir' }).click();
	const fix = dialog.getByRole('form', { name: 'Corregir' });
	await expect(fix.getByLabel('N.º de dosis')).toHaveValue('1');
	await fix.getByLabel('N.º de dosis').fill('2');
	await fix.getByLabel('Motivo del cambio').fill('Segunda dosis');
	// The list keeps the superseded row on screen until the reload renders; a Corregir click before
	// that opens the old version (dose 1). Mark the row and wait until the list has dropped it.
	await row.evaluate((el) => el.setAttribute('data-e2e-old', ''));
	await fix.getByRole('button', { name: 'Guardar como versión nueva' }).click();
	await expect(dialog).toBeHidden();
	await expect(card.locator('[data-e2e-old]')).toHaveCount(0);
	await expect(row).toContainText('N.º de dosis 2');
	await row.getByRole('button', { name: 'Corregir' }).click();
	await expect(fix.getByLabel('N.º de dosis')).toHaveValue('2');
	await expect(page.getByRole('alert')).toHaveCount(0);
	expect(errors).toEqual([]);
});

// A dose outside 1 to 99 can already be stored (saved before the form had bounds, or imported as it
// came): a correction that leaves that dose as it is must still save. Alex's records.
test('a correction that keeps a stored dose outside 1 to 99 saves', async ({ page }) => {
	const vaccine = `Gripe e2e ${Date.now()}`;
	await page.addInitScript(() => localStorage.setItem('oh.profile', 'alex'));
	const made = await page.request.post('/api/profiles/alex/records/immunization', { data: { vaccine, occurred: '2023-10-01', dose_number: 0 } });
	expect(made.ok()).toBe(true);
	await page.goto('/timeline?lang=es');
	const card = page.locator('.card').filter({ has: page.getByRole('heading', { name: /^Registros/ }) });
	await card.getByRole('group', { name: 'Qué añadir' }).getByRole('button', { name: 'Vacuna', exact: true }).click();
	const row = card.locator('div', { has: page.getByText(vaccine, { exact: true }) }).filter({ has: page.getByRole('button', { name: 'Corregir' }) }).last();
	await row.getByRole('button', { name: 'Corregir' }).click();
	const dialog = page.getByRole('dialog');
	const fix = dialog.getByRole('form', { name: 'Corregir' });
	const dose = fix.getByLabel('N.º de dosis');
	await expect(dose).toHaveValue('0');
	await fix.getByLabel('Fecha', { exact: true }).fill('2023-10-02');
	await fix.getByLabel('Motivo del cambio').fill('Fecha mal puesta');
	await row.evaluate((el) => el.setAttribute('data-e2e-old', ''));
	await fix.getByRole('button', { name: 'Guardar como versión nueva' }).click();
	await expect(dialog).toBeHidden();
	await expect(card.locator('[data-e2e-old]')).toHaveCount(0);
	await expect(row).toContainText('2023-10-02');
	// a dose the person types in a correction is still held to 1 to 99. On a slow device the dialog's
	// first frame can come after the person has gone to a field: hold the page's frames until the dose
	// has the focus, then let them run. The focus stays on the dose, so what is typed lands there.
	await page.evaluate(() => {
		const w = window as unknown as { heldFrames: FrameRequestCallback[]; realFrame: typeof requestAnimationFrame };
		w.heldFrames = [];
		w.realFrame = window.requestAnimationFrame;
		window.requestAnimationFrame = (cb) => w.heldFrames.push(cb);
	});
	await row.getByRole('button', { name: 'Corregir' }).click();
	await dose.click();
	await page.evaluate(() => {
		const w = window as unknown as { heldFrames: FrameRequestCallback[]; realFrame: typeof requestAnimationFrame };
		window.requestAnimationFrame = w.realFrame;
		for (const cb of w.heldFrames.splice(0)) cb(performance.now());
	});
	await expect(dose).toBeFocused();
	await page.keyboard.press('ControlOrMeta+A');
	await page.keyboard.type('100');
	await expect(dose).toHaveValue('100');
	await fix.getByLabel('Motivo del cambio').fill('Dosis');
	await fix.getByRole('button', { name: 'Guardar como versión nueva' }).click();
	await expect(fix).toBeVisible();
	expect(await dose.evaluate((el: HTMLInputElement) => el.validity.valid)).toBe(false);
});

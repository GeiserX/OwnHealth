import { selectForSession } from './selection';
// A vaccine entered by hand with its dose number (Cronología > Registros > Vacuna > Añadir a mano).
// The dose is a number input, and Svelte binds a number to it, not text: the form must read it as a
// number when it saves, and again when a correction changes it. A dose number starts at 1. The
// Records list names the dose, so two doses of one vaccine read apart.
import { expect, test } from '@playwright/test';
import { execFileSync } from 'node:child_process';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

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

// A dose outside 1 to 99 can already be stored: saved before migration 1660 added the rule, or imported
// as it came. The API refuses such a dose now, so the check seeds that row in the database the way it
// was left before the rule (psql, as the other legacy checks do). The app shows no dose for it; a
// correction drops the impossible number or replaces it, and the stored version stays in the history.
// Withdrawing it works too. Alex's records.
const sql = (q: string) =>
	execFileSync('docker', ['exec', 'ownhealth-testpg', 'psql', '-U', 'postgres', '-d', process.env.OWNHEALTH_E2E_DB!, '-v', 'ON_ERROR_STOP=1', '-qAtc', q], { encoding: 'utf8' }).trim();
// the rule exactly as the migration adds it: NOT VALID, so rows saved before it stay as they are
const doseRule = readFileSync(fileURLToPath(new URL('../../migrations/1660_immunization_dose_number.sql', import.meta.url)), 'utf8');

/** A hand-entered vaccine with dose 0, stored as a server before migration 1660 stored it. Its id. */
function legacyVaccine(vaccine: string, tag: string): string {
	return sql(`begin;
		alter table immunization drop constraint immunization_dose_number_range;
		with source as (
			insert into src (id, profile_id, kind, actor_kind)
			select 'src_e2e_legacy_dose_${tag}', id, 'manual', 'user' from profile where slug = 'alex'
			returning id, profile_id
		)
		insert into immunization (profile_id, vaccine, occurred, dose_number, src_id, fhir)
		select profile_id, '${vaccine}', '2023-10-01', 0, id, '{}' from source returning id;
		${doseRule}
		commit;`);
}

test('a vaccine stored with a dose outside 1 to 99 stays correctable and withdrawable', async ({ page }) => {
	const stamp = Date.now();
	const api = '/api/profiles/alex/records/immunization';
	await selectForSession(page, 'alex');
	// a new record is held to 1 to 99, whatever sends it
	for (const bad of [0, 100]) {
		const refused = await page.request.post(api, { data: { vaccine: `Rechazada e2e ${stamp}`, occurred: '2023-10-01', dose_number: bad } });
		expect(refused.status(), `dose ${bad}`).toBe(422);
		expect(await refused.text()).toContain('dose_number');
	}

	const vaccine = `Gripe e2e ${stamp}`;
	const old = legacyVaccine(vaccine, `fix_${stamp}`);
	const withdrawn = `Gripe retirada e2e ${stamp}`;
	const gone = legacyVaccine(withdrawn, `retract_${stamp}`);
	// the impossible number is not shown as a dose
	const stored = await (await page.request.get(`${api}/${old}`)).json();
	expect(stored.detail.dose_number).toBeNull();
	expect(stored.detail.dose_number_invalid).toBe(true);

	await page.goto('/timeline?lang=es');
	const card = page.locator('.card').filter({ has: page.getByRole('heading', { name: /^Registros/ }) });
	await card.getByRole('group', { name: 'Qué añadir' }).getByRole('button', { name: 'Vacuna', exact: true }).click();
	const row = card.locator('div', { has: page.getByText(vaccine, { exact: true }) }).filter({ has: page.getByRole('button', { name: 'Corregir' }) }).last();
	await expect(row).not.toContainText('N.º de dosis');
	await row.getByRole('button', { name: 'Corregir' }).click();
	const dialog = page.getByRole('dialog');
	const fix = dialog.getByRole('form', { name: 'Corregir' });
	const dose = fix.getByLabel('N.º de dosis');
	await expect(dose).toHaveValue('');
	await fix.getByLabel('Fecha', { exact: true }).fill('2023-10-02');
	await fix.getByLabel('Motivo del cambio').fill('Fecha mal puesta');
	await row.evaluate((el) => el.setAttribute('data-e2e-old', ''));
	await fix.getByRole('button', { name: 'Guardar como versión nueva' }).click();
	await expect(dialog).toBeHidden();
	await expect(card.locator('[data-e2e-old]')).toHaveCount(0);
	await expect(row).toContainText('2023-10-02');
	await expect(row).not.toContainText('N.º de dosis');
	// the stored version stays in the history as it was; the new one carries no dose
	expect(sql(`select status || '|' || dose_number from immunization where id = '${old}'`)).toBe('superseded|0');
	expect(sql(`select coalesce(dose_number::text, 'none') from immunization where supersedes = '${old}' and status = 'current'`)).toBe('none');

	// a dose the person types in a correction is held to 1 to 99: the browser stops the save
	await row.getByRole('button', { name: 'Corregir' }).click();
	await dose.fill('100');
	await fix.getByLabel('Motivo del cambio').fill('Dosis');
	expect(await dose.evaluate((el: HTMLInputElement) => el.validity.valid)).toBe(false);
	await fix.getByRole('button', { name: 'Guardar como versión nueva' }).click();
	await expect(fix).toBeVisible();
	expect(await dose.evaluate((el: HTMLInputElement) => el.validity.valid)).toBe(false);
	// and a dose in range saves
	await dose.fill('3');
	await row.evaluate((el) => el.setAttribute('data-e2e-old', ''));
	await fix.getByRole('button', { name: 'Guardar como versión nueva' }).click();
	await expect(dialog).toBeHidden();
	await expect(card.locator('[data-e2e-old]')).toHaveCount(0);
	await expect(row).toContainText('N.º de dosis 3');

	// the other stored row is withdrawn as it is, with its reason
	const other = card.locator('div', { has: page.getByText(withdrawn, { exact: true }) }).filter({ has: page.getByRole('button', { name: 'Retirar' }) }).last();
	await other.getByRole('button', { name: 'Retirar' }).click();
	const retract = card.locator('form').filter({ has: page.getByRole('textbox', { name: 'Motivo del cambio' }) });
	await retract.getByRole('textbox', { name: 'Motivo del cambio' }).fill('Registro duplicado');
	await retract.getByRole('button', { name: 'Retirar' }).click();
	await expect(card.getByText(withdrawn, { exact: true })).toHaveCount(0);
	expect(sql(`select status || '|' || dose_number from immunization where id = '${gone}'`)).toBe('retracted|0');
	await expect(page.getByRole('alert')).toHaveCount(0);
});

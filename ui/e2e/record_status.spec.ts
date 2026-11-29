// A diagnosis or an allergy typed by hand says whether it is over and whether a doctor confirmed it: a
// diagnosis resolved on a day nobody knows, one only suspected and then confirmed and resolved on Correct, plus a
// suspected allergy and a confirmed allergy with its severity and reaction. The list, the timeline and the drug check say the same words the form
// chose, and a suspicion is set apart from a confirmed record. Lucía Rivera's records, in Spanish.
import { expect, test, type Page } from '@playwright/test';

type Rec = { id: string; status: string; detail: Record<string, string | null> };

async function records(page: Page, kind: string, history = false): Promise<Rec[]> {
	const res = await page.request.get(`/api/profiles/lucia/records/${kind}${history ? '?history=true' : ''}`);
	expect(res.ok()).toBe(true);
	return ((await res.json()) as { items: Rec[] }).items;
}

test.beforeEach(async ({ page }) => {
	await page.addInitScript(() => localStorage.setItem('oh.profile', 'lucia'));
});

test('a diagnosis can be resolved with no date and marked as suspected, and an allergy says how sure and how severe', async ({ page }) => {
	await page.goto('/timeline?lang=es');
	const card = page.locator('.card', { has: page.getByRole('heading', { name: 'Registros' }) });
	const dialog = page.getByRole('dialog');
	const pressed = (group: string, name: string) => dialog.getByRole('group', { name: group }).getByRole('button', { name, exact: true });

	// a diagnosis that is over, with no day it ended: the form says the date may stay empty
	await card.getByRole('button', { name: 'Añadir a mano' }).click();
	await dialog.getByRole('group', { name: 'Qué añadir' }).getByRole('button', { name: 'Diagnóstico' }).click();
	await dialog.getByLabel('Diagnóstico').fill('Bronquitis sintética');
	await dialog.getByLabel('Inicio', { exact: true }).fill('2019-02-01');
	await expect(pressed('Estado', 'Activo')).toHaveAttribute('aria-pressed', 'true');
	await expect(pressed('Certeza', 'Confirmado por un médico')).toHaveAttribute('aria-pressed', 'true');
	await pressed('Estado', 'Resuelto').click();
	await expect(dialog.getByText('Déjala vacía si no la sabes.')).toBeVisible();
	await dialog.getByRole('button', { name: 'Guardar', exact: true }).click();
	await expect(dialog).toBeHidden();
	const row = (name: string) => card.locator('div', { has: page.locator('b', { hasText: name }) }).first();
	await expect(row('Bronquitis sintética')).toContainText('resuelto, fecha desconocida');
	let saved = (await records(page, 'condition')).find((r) => r.detail.text === 'Bronquitis sintética')!;
	expect([saved.detail.clinical_status, saved.detail.abatement, saved.detail.verification_status]).toEqual(['resolved', null, 'confirmed']);
	await expect(page.locator('.ev', { hasText: 'Bronquitis sintética' })).toContainText('confirmado por un médico · resuelto, fecha desconocida');

	// a suspected diagnosis is marked apart in the list and on the timeline
	await card.getByRole('button', { name: 'Añadir a mano' }).click();
	await dialog.getByLabel('Diagnóstico').fill('Asma sintética');
	await dialog.getByLabel('Inicio', { exact: true }).fill('2021-05-03');
	await pressed('Certeza', 'Sospecha, sin confirmar').click();
	await dialog.getByRole('button', { name: 'Guardar', exact: true }).click();
	await expect(dialog).toBeHidden();
	await expect(row('Asma sintética').locator('.chip')).toHaveText('sospecha, sin confirmar');
	await expect(row('Bronquitis sintética').locator('.chip')).toHaveCount(0);
	await expect(page.locator('.ev', { hasText: 'Asma sintética' })).toContainText('sospecha, sin confirmar');

	// Correct opens on the stored choices; the condition was confirmed and has since resolved
	await row('Asma sintética').getByRole('button', { name: 'Corregir' }).click();
	await expect(pressed('Certeza', 'Sospecha, sin confirmar')).toHaveAttribute('aria-pressed', 'true');
	await expect(pressed('Estado', 'Activo')).toHaveAttribute('aria-pressed', 'true');
	await pressed('Certeza', 'Confirmado por un médico').click();
	await pressed('Estado', 'Resuelto').click();
	await dialog.getByLabel('Motivo del cambio').fill('Informe de neumología');
	await dialog.getByRole('button', { name: 'Guardar como versión nueva' }).click();
	await expect(dialog).toBeHidden();
	await expect(row('Asma sintética').locator('.chip')).toHaveCount(0);
	await expect(row('Asma sintética')).toContainText('resuelto, fecha desconocida');
	saved = (await records(page, 'condition')).find((r) => r.detail.text === 'Asma sintética')!;
	expect([saved.detail.clinical_status, saved.detail.abatement, saved.detail.verification_status]).toEqual(['resolved', null, 'confirmed']);
	expect((await records(page, 'condition', true)).filter((r) => r.detail.text === 'Asma sintética').map((r) => r.detail.verification_status).sort()).toEqual(['confirmed', 'provisional']);

	// an allergy nobody confirmed, with its severity; pressing the severity again leaves it unsaid
	await card.getByRole('button', { name: 'Alergia', exact: true }).click();
	await card.getByRole('button', { name: 'Añadir a mano' }).click();
	await dialog.getByLabel('Sustancia').fill('Látex sintético');
	await expect(pressed('Certeza', 'Confirmada por un médico')).toHaveAttribute('aria-pressed', 'true');
	await pressed('Certeza', 'Sospecha, sin confirmar').click();
	await pressed('Gravedad', 'Alta').click();
	await expect(pressed('Gravedad', 'Alta')).toHaveAttribute('aria-pressed', 'true');
	await pressed('Gravedad', 'Alta').click();
	await expect(dialog.getByRole('group', { name: 'Gravedad' }).locator('button[aria-pressed="true"]')).toHaveCount(0);
	await pressed('Gravedad', 'Alta').click();
	await dialog.getByRole('button', { name: 'Guardar', exact: true }).click();
	await expect(dialog).toBeHidden();
	await expect(row('Látex sintético')).toContainText('gravedad alta');
	await expect(row('Látex sintético').locator('.chip')).toHaveText('sospecha, sin confirmar');
	const latex = (await records(page, 'allergy')).find((r) => r.detail.substance === 'Látex sintético')!;
	expect([latex.detail.verification_status, latex.detail.criticality]).toEqual(['unconfirmed', 'high']);

	// a confirmed allergy gives the reader its criticality, reaction and certainty
	await card.getByRole('button', { name: 'Añadir a mano' }).click();
	await dialog.getByLabel('Sustancia').fill('Penicilina sintética');
	await dialog.getByLabel('Reacción').fill('urticaria');
	await pressed('Gravedad', 'Alta').click();
	await dialog.getByRole('button', { name: 'Guardar', exact: true }).click();
	await expect(dialog).toBeHidden();
	const penicillin = row('Penicilina sintética');
	await expect(penicillin).toContainText('urticaria');
	await expect(penicillin).toContainText('gravedad alta');
	await expect(penicillin).toContainText('confirmada');
	await expect(penicillin.locator('.chip')).toHaveCount(0);

	// a drug check lists it as a suspicion too
	await page.goto('/drug-check?lang=es&drug=clopidogrel');
	const allergies = page.locator('section', { has: page.getByRole('heading', { name: 'Alergias e intolerancias' }) });
	await expect(allergies.locator('div', { hasText: 'Látex sintético' }).locator('.chip')).toHaveText('sospecha, sin confirmar');
});

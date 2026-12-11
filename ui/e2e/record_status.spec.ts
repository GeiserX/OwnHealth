// A diagnosis or an allergy typed by hand says whether it is over and whether a doctor confirmed it: a
// diagnosis resolved on a day nobody knows, one only suspected and then confirmed and resolved on Correct, plus a
// suspected allergy and a confirmed allergy with its severity and reaction. The list, the timeline and the drug check say the same words the form
// chose, and a suspicion is set apart from a confirmed record. Lucía Rivera's records, in Spanish.
import { execFileSync } from 'node:child_process';
import { expect, test, type Page } from '@playwright/test';

type Rec = { id: string; status: string; detail: Record<string, unknown> };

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
	await expect(pressed('Certeza', 'Seguro, sin informe médico')).toHaveAttribute('aria-pressed', 'true');
	await pressed('Certeza', 'Confirmado por un médico').click();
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
	await expect(pressed('Certeza', 'Segura, sin informe médico')).toHaveAttribute('aria-pressed', 'true');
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

test.describe('record status on a narrow screen', () => {
	test.use({ viewport: { width: 390, height: 844 }, colorScheme: 'dark' });

	for (const [lang, words] of Object.entries({
		en: { records: 'Records', condition: 'Condition', allergy: 'Allergy', certainty: 'Certainty', confirmed: "Sure, without a doctor's report", doctor: 'Confirmed by a doctor', inactive: 'inactive', remission: 'in remission', end: 'Ended on', correct: 'Correct', status: 'Status', active: 'Active', reason: 'Reason for the change', save: 'Save as new version' },
		es: { records: 'Registros', condition: 'Diagnóstico', allergy: 'Alergia', certainty: 'Certeza', confirmed: 'Segura, sin informe médico', doctor: 'Confirmada por un médico', inactive: 'inactivo', remission: 'en remisión', end: 'Finalizó el', correct: 'Corregir', status: 'Estado', active: 'Activo', reason: 'Motivo del cambio', save: 'Guardar como versión nueva' }
	})) {
		test(`${lang}: a dated diagnosis keeps its status in Records and Timeline`, async ({ page }) => {
			for (const status of ['inactive', 'remission'] as const) {
				const res = await page.request.post('/api/profiles/lucia/records/condition', {
					data: { text: `Synthetic ${lang} ${status === 'inactive' ? 'sprain' : 'eczema'}`, clinical_status: status, onset: '2021-11-09', abatement: '2022-05-07' }
				});
				expect(res.ok()).toBe(true);
			}
			await page.goto(`/timeline?lang=${lang}`);
			const card = page.locator('.card', { has: page.getByRole('heading', { name: words.records }) });
			await card.getByRole('button', { name: words.condition, exact: true }).click();
			const row = (title: string) => card.locator('.p2row').filter({ hasText: title });
			for (const status of ['inactive', 'remission'] as const) {
				const title = `Synthetic ${lang} ${status === 'inactive' ? 'sprain' : 'eczema'}`;
				const event = page.locator('.ev', { hasText: title });
				await expect.soft(row(title)).toContainText(words[status]);
				await expect.soft(row(title)).toContainText(words.end);
				await expect.soft(event).toContainText(words[status]);
				await expect.soft(event).toContainText(words.end.toLocaleLowerCase(lang));
			}
		});
		test(`${lang}: choosing Active clears a past diagnosis's end date`, async ({ page }) => {
			const title = `Synthetic ${lang} rhinitis`;
			const res = await page.request.post('/api/profiles/lucia/records/condition', {
				data: { text: title, clinical_status: 'resolved', onset: '2021-11-09', abatement: '2022-05-07' }
			});
			expect(res.ok()).toBe(true);
			await page.goto(`/timeline?lang=${lang}`);
			const card = page.locator('.card', { has: page.getByRole('heading', { name: words.records }) });
			await card.getByRole('button', { name: words.condition, exact: true }).click();
			await card.locator('.p2row').filter({ hasText: title }).getByRole('button', { name: words.correct }).click();
			const dialog = page.getByRole('dialog');
			await expect(dialog.locator('input[type=date][max]')).toHaveValue('2022-05-07');
			await dialog.getByRole('group', { name: words.status }).getByRole('button', { name: words.active, exact: true }).click();
			await expect.soft(dialog.locator('input[type=date][max]:visible')).toHaveCount(0);
			await dialog.getByLabel(words.reason).fill('Synthetic correction');
			await dialog.getByRole('button', { name: words.save }).click();
			await expect(dialog).toBeHidden();
			const saved = (await records(page, 'condition')).find((r) => r.detail.text === title);
			expect([saved?.detail.clinical_status, saved?.detail.abatement]).toEqual(['active', null]);
		});

		test(`${lang}: Correct preserves an unchanged future diagnosis end date`, async ({ page }) => {
			const title = `${lang} Synthetic future end`;
			const future = '2099-01-01';
			const res = await page.request.post('/api/profiles/lucia/records/condition', {
				data: { text: title, clinical_status: 'resolved', onset: '2021-11-09', abatement: future }
			});
			expect(res.ok()).toBe(true);
			await page.goto(`/timeline?lang=${lang}`);
			const card = page.locator('.card', { has: page.getByRole('heading', { name: words.records }) });
			await card.getByRole('button', { name: words.condition, exact: true }).click();
			await card.locator('.p2row').filter({ hasText: title }).getByRole('button', { name: words.correct }).click();
			const dialog = page.getByRole('dialog');
			const end = dialog.getByLabel(words.end, { exact: true });
			await expect(end).toHaveValue(future);
			await dialog.getByLabel(words.reason).fill('Synthetic correction');
			await end.fill('2098-01-01');
			expect(await end.evaluate((input: HTMLInputElement) => input.validity.rangeOverflow)).toBe(true);
			await end.fill(future);
			expect.soft(await end.evaluate((input: HTMLInputElement) => input.validity.rangeOverflow)).toBe(false);
			await dialog.getByRole('button', { name: words.save }).click();
			await expect(dialog).toBeHidden({ timeout: 3000 });
			const saved = (await records(page, 'condition')).find((r) => r.detail.text === title);
			expect(saved?.detail.abatement).toBe(future);
			expect(saved?.id).not.toBe(((await res.json()) as Rec).id);
		});

		for (const [kind, field, before, after] of [
			['condition', 'text', 'asthma', 'type 2 diabetes'],
			['allergy', 'substance', 'penicillin', 'latex']
		] as const) {
			test(`${lang}: Correct clears a doctor attestation when changing ${before} to ${after}`, async ({ page }) => {
				// names of this run only, so a repeat never finds the rows an earlier run left
				const tag = `${Date.now().toString(36)}${test.info().repeatEachIndex}`;
				const original = `Synthetic ${lang} ${before} ${tag}`;
				const replacement = `Synthetic ${lang} ${after} ${tag}`;
				const url = `/api/profiles/lucia/records/${kind}`;
				const res = await page.request.post(url, {
					data: { [field]: original, verification_status: 'confirmed', doctor_confirmed: true }
				});
				expect(res.ok()).toBe(true);
				// each reload of the list takes a moment, as on a slow server: a Correct right after a save
				// must open the version the save made, never the one it replaced
				await page.route(new RegExp(`${url}$`), async (route) => {
					if (route.request().method() === 'GET') await new Promise((r) => setTimeout(r, 1000));
					await route.continue();
				});
				await page.goto(`/timeline?lang=${lang}`);
				const card = page.locator('.card', { has: page.getByRole('heading', { name: words.records }) });
				await card.getByRole('button', { name: words[kind], exact: true }).click();
				const correct = (title: string) =>
					card.locator('.p2row').filter({ hasText: title }).getByRole('button', { name: words.correct });
				const dialog = page.getByRole('dialog');
				const name = dialog.getByLabel(
					kind === 'condition' ? words.condition : lang === 'es' ? 'Sustancia' : 'Substance',
					{ exact: true }
				);
				const doctor = dialog.getByRole('group', { name: words.certainty }).getByRole('button', {
					name: kind === 'condition' && lang === 'es' ? 'Confirmado por un médico' : words.doctor,
					exact: true
				});
				const save = async () => {
					await dialog.getByLabel(words.reason).fill('Synthetic correction');
					const response = page.waitForResponse((r) => r.url().includes(`${url}/`) && r.url().endsWith('/correct'));
					// the card closes the dialog first and reloads its list after: wait for the reload, or
					// the next Correct can land on the row this save just replaced
					const reload = page.waitForResponse((r) => r.request().method() === 'GET' && new URL(r.url()).pathname === url);
					await dialog.getByRole('button', { name: words.save }).click();
					const saved = await response;
					expect(saved.ok()).toBe(true);
					await expect(dialog).toBeHidden();
					await reload;
					return saved.request().postDataJSON();
				};

				await correct(original).click();
				await expect(doctor).toHaveAttribute('aria-pressed', 'true');
				expect((await save()).doctor_confirmed).toBe(true);

				await correct(original).click();
				await name.fill(replacement);
				await expect.soft(doctor).toHaveAttribute('aria-pressed', 'false', { timeout: 3000 });
				expect((await save()).doctor_confirmed).toBe(false);
				const saved = (await records(page, kind)).find((r) => r.detail[field] === replacement);
				expect(saved?.detail.verification_status).toBe('confirmed');
				expect(saved?.detail.doctor_confirmed).toBeUndefined();

				await correct(replacement).click();
				await name.fill(original);
				await doctor.click();
				expect((await save()).doctor_confirmed).toBe(true);
				const attested = (await records(page, kind)).find((r) => r.detail[field] === original);
				expect(attested?.detail.doctor_confirmed).toBe(true);
			});
		}

		test(`${lang}: Correct keeps a legacy doctor-confirmed code without attesting`, async ({ page }) => {
			const title = `${lang} Synthetic legacy allergy`;
			// Current creates validate the verification code. Seed a manual record accepted in 1.0.1.
			execFileSync('docker', ['exec', 'ownhealth-testpg', 'psql', '-U', 'postgres', '-d', process.env.OWNHEALTH_E2E_DB!, '-v', 'ON_ERROR_STOP=1', '-qc',
				`with source as (
					insert into src (id, profile_id, kind, actor_kind)
					select 'src_legacy_allergy_${lang}', id, 'manual', 'user' from profile where slug = 'lucia'
					returning id, profile_id
				)
				insert into allergy (profile_id, substance, verification_status, src_id, fhir)
				select profile_id, '${title}', 'doctor-confirmed', id, '{}' from source`
			], { encoding: 'utf8' });

			await page.goto(`/timeline?lang=${lang}`);
			const card = page.locator('.card', { has: page.getByRole('heading', { name: words.records }) });
			await card.getByRole('button', { name: words.allergy, exact: true }).click();
			const row = card.locator('.p2row').filter({ hasText: title });
			await row.getByRole('button', { name: words.correct }).click();
			const dialog = page.getByRole('dialog');
			const certainty = dialog.getByRole('group', { name: words.certainty });
			await expect.soft(certainty.locator('button[aria-pressed="true"]')).toHaveCount(0, { timeout: 3000 });
			await dialog.getByLabel(words.reason).fill('Synthetic correction');
			await dialog.getByRole('button', { name: words.save }).click();
			await expect(dialog).toBeHidden();
			let saved = (await records(page, 'allergy')).find((r) => r.detail.substance === title);
			expect([saved?.detail.verification_status, saved?.detail.doctor_confirmed ?? null]).toEqual(['doctor-confirmed', null]);

			await row.getByRole('button', { name: words.correct }).click();
			await certainty.getByRole('button', { name: words.confirmed, exact: true }).click();
			await dialog.getByLabel(words.reason).fill('Synthetic confirmation update');
			await dialog.getByRole('button', { name: words.save }).click();
			await expect(dialog).toBeHidden();
			saved = (await records(page, 'allergy')).find((r) => r.detail.substance === title);
			expect([saved?.detail.verification_status, saved?.detail.doctor_confirmed ?? null]).toEqual(['confirmed', null]);
		});

		test(`${lang}: Correct keeps an older allergy's default confirmation generic`, async ({ page }) => {
			const title = `Synthetic ${lang} pollen`;
			const res = await page.request.post('/api/profiles/lucia/records/allergy', { data: { substance: title } });
			expect(res.ok()).toBe(true);
			await page.goto(`/timeline?lang=${lang}`);
			const card = page.locator('.card', { has: page.getByRole('heading', { name: words.records }) });
			await card.getByRole('button', { name: words.allergy, exact: true }).click();
			await card.locator('.p2row').filter({ hasText: title }).getByRole('button', { name: words.correct }).click();
			const dialog = page.getByRole('dialog');
			const certainty = dialog.getByRole('group', { name: words.certainty });
			const option = (name: string) => certainty.getByRole('button', { name, exact: true });
			await expect.soft(option(words.doctor)).toHaveAttribute('aria-pressed', 'false');
			await expect(option(words.confirmed)).toHaveAttribute('aria-pressed', 'true');
			await option(words.doctor).click();
			await dialog.getByLabel(words.reason).fill('Synthetic allergy report');
			await dialog.getByRole('button', { name: words.save }).click();
			await expect(dialog).toBeHidden();
			const updated = card.locator('.p2row').filter({ hasText: title }).filter({ hasText: words.doctor });
			await updated.getByRole('button', { name: words.correct }).click();
			await expect(option(words.doctor)).toHaveAttribute('aria-pressed', 'true');
		});
	}
});

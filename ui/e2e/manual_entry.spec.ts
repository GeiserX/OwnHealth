// Records typed by hand, as a person enters them: a medicine with no known start, a medicine no longer
// taken with no known end (on the timeline too), a procedure from the timeline, and a record form on the
// timeline that is wide enough to read and keeps what was typed when the person switches kind or saves
// another kind. Lucía Rivera's records (the demo has no medicine for her, and no other check reads them).
import { expect, test, type Locator, type Page } from '@playwright/test';
import { execFileSync } from 'node:child_process';

type Med = { id: string; status: string; supersedes: string | null; detail: { name: string; started: string | null; stopped: string | null; med_status: string } };

async function meds(page: Page, history = false): Promise<Med[]> {
	const res = await page.request.get(`/api/profiles/lucia/records/medication${history ? '?history=true' : ''}`);
	expect(res.ok()).toBe(true);
	return ((await res.json()) as { items: Med[] }).items;
}

/** How many lines the text of each field label takes. */
const labelLines = (form: Locator) =>
	form.locator('label').evaluateAll((ls) =>
		ls.map((l) => {
			const text = [...l.childNodes].find((n) => n.nodeType === Node.TEXT_NODE && n.textContent!.trim());
			if (!text) return [l.textContent ?? '', 0] as const;
			const range = document.createRange();
			range.selectNodeContents(text);
			return [text.textContent!.trim(), new Set([...range.getClientRects()].map((r) => Math.round(r.top))).size] as const;
		})
	);

test.beforeEach(async ({ page }) => {
	await page.addInitScript(() => localStorage.setItem('oh.profile', 'lucia'));
});

test('a medicine saves with no start, and stops without an end date, keeping the earlier version', async ({ page }) => {
	await page.goto('/drug-check?lang=es');
	const current = page.locator('section[aria-labelledby="med-current"]');
	const history = page.locator('section[aria-labelledby="med-history"]');
	await current.getByRole('button', { name: 'Añadir a mano' }).click();
	const add = current.getByRole('form', { name: 'Añadir a mano' });
	await add.getByRole('button', { name: 'Suplemento' }).click();
	await add.getByLabel('Medicamento o suplemento').fill('Magnesio sintético');
	await expect(add.getByLabel('Desde')).toHaveValue('');
	await expect(add.getByText('Déjalo vacío si no lo sabes.')).toBeVisible();
	await add.getByRole('button', { name: 'Guardar', exact: true }).click();

	const row = current.locator('.medrow', { hasText: 'Magnesio sintético' });
	await expect(row).toContainText('inicio desconocido');
	let saved = (await meds(page)).find((m) => m.detail.name === 'Magnesio sintético')!;
	expect([saved.detail.started, saved.detail.med_status]).toEqual([null, 'active']);

	// "No longer taken" on the current row (said of the medicine, since the profile may be someone else's):
	// the end date starts at today and the reason is filled in; cleared, the end stays unknown
	await row.getByRole('button', { name: 'Ya no se toma' }).click();
	const stop = row.getByRole('form', { name: 'Ya no se toma' });
	await expect(stop.getByLabel('Fecha de fin')).toHaveValue(/^\d{4}-\d{2}-\d{2}$/);
	await stop.getByLabel('Fecha de fin').fill('');
	await expect(stop.getByLabel('Motivo del cambio')).toHaveValue('Ya no se toma');
	await stop.getByRole('button', { name: 'Guardar como versión nueva' }).click();
	await expect(current.locator('.medrow', { hasText: 'Magnesio sintético' })).toHaveCount(0);

	const group = history.locator('.medrow', { hasText: 'Magnesio sintético' });
	await expect(group.locator('.pill')).toHaveText('Terminado');
	await expect(group.locator('li').first()).toContainText('inicio desconocido → fin desconocido');
	await expect(group.locator('li').nth(1)).toContainText('Corregido');
	saved = (await meds(page)).find((m) => m.detail.name === 'Magnesio sintético')!;
	expect([saved.detail.stopped, saved.detail.med_status]).toEqual([null, 'stopped']);
	expect((await meds(page, true)).filter((m) => m.detail.name === 'Magnesio sintético').map((m) => m.status).sort()).toEqual(['current', 'superseded']);

	// a new medicine can be entered as no longer taken, with no dates at all
	await current.getByRole('button', { name: 'Añadir a mano' }).click();
	await add.getByLabel('Medicamento o suplemento').fill('Hierro sintético');
	await add.getByLabel('Ya no se toma').check();
	await expect(add.getByText('Déjala vacía si no la sabes.')).toBeVisible();
	await add.getByLabel('Hasta').fill('');
	await add.getByRole('button', { name: 'Guardar', exact: true }).click();
	await expect(history.locator('.medrow', { hasText: 'Hierro sintético' }).locator('li')).toContainText('inicio desconocido → fin desconocido');
	await expect(current.locator('.medrow', { hasText: 'Hierro sintético' })).toHaveCount(0);
	const iron = (await meds(page)).find((m) => m.detail.name === 'Hierro sintético')!;
	expect([iron.detail.started, iron.detail.stopped, iron.detail.med_status]).toEqual([null, null, 'stopped']);

	// checked and unchecked again, the box takes back the end date it filled in: the medicine is still taken
	await current.getByRole('button', { name: 'Añadir a mano' }).click();
	await add.getByLabel('Medicamento o suplemento').fill('Cobre sintético');
	await add.getByLabel('Ya no se toma').check();
	await expect(add.getByLabel('Hasta')).toHaveValue(/^\d{4}-\d{2}-\d{2}$/);
	await add.getByLabel('Ya no se toma').uncheck();
	await expect(add.getByLabel('Hasta')).toHaveValue('');
	await add.getByRole('button', { name: 'Guardar', exact: true }).click();
	await expect(current.locator('.medrow', { hasText: 'Cobre sintético' })).toHaveCount(1);
	const copper = (await meds(page)).find((m) => m.detail.name === 'Cobre sintético')!;
	expect([copper.detail.stopped, copper.detail.med_status]).toEqual([null, 'active']);

	// an end before the start is refused on the end; moving only the start earlier lets it save
	await current.getByRole('button', { name: 'Añadir a mano' }).click();
	await add.getByLabel('Medicamento o suplemento').fill('Selenio sintético');
	await add.getByLabel('Desde').fill('2020-02-01');
	await add.getByLabel('Ya no se toma').check();
	await add.getByLabel('Hasta').fill('2020-01-01');
	await add.getByRole('button', { name: 'Guardar', exact: true }).click();
	await expect(add.getByLabel('Hasta')).toHaveAttribute('aria-invalid', 'true');
	expect((await meds(page)).some((m) => m.detail.name === 'Selenio sintético')).toBe(false);
	await add.getByLabel('Desde').fill('2019-01-01');
	await add.getByRole('button', { name: 'Guardar', exact: true }).click();
	await expect.poll(async () => {
		const m = (await meds(page)).find((x) => x.detail.name === 'Selenio sintético');
		return m && [m.detail.started, m.detail.stopped];
	}).toEqual(['2019-01-01', '2020-01-01']);

	// with a known start and no end date, the timeline shows its start and an unknown end, never one day
	await current.getByRole('button', { name: 'Añadir a mano' }).click();
	await add.getByLabel('Medicamento o suplemento').fill('Zinc sintético');
	await add.getByLabel('Desde').fill('2024-03-01');
	await add.getByLabel('Ya no se toma').check();
	await add.getByLabel('Hasta').fill('');
	await add.getByRole('button', { name: 'Guardar', exact: true }).click();
	await expect(history.locator('.medrow', { hasText: 'Zinc sintético' }).locator('li')).toContainText('2024-03-01 → fin desconocido');
	await page.goto('/timeline?lang=es');
	const course = page.getByRole('button', { name: 'Zinc sintético: 2024-03-01 – fin desconocido' });
	await expect(course).toBeVisible();
	await course.click();
	const tip = page.locator('.ltip');
	await expect(tip).toContainText('2024-03-01 – fin desconocido');
	await expect(tip).not.toContainText('en curso');
});

for (const lang of ['es', 'en'] as const) {
	test(`the timeline's record form is wide enough for one-line labels, in every kind (${lang})`, async ({ page }) => {
		await page.setViewportSize({ width: 1920, height: 1080 });
		await page.goto(`/timeline?lang=${lang}`);
		const card = page.locator('.card', { has: page.getByRole('heading', { name: lang === 'es' ? 'Registros' : 'Records' }) });
		await card.getByRole('button', { name: lang === 'es' ? 'Añadir a mano' : 'Add by hand' }).click();
		const dialog = page.getByRole('dialog');
		await expect(dialog).toBeVisible();
		expect((await dialog.boundingBox())!.width).toBeGreaterThan(700);
		const kinds = dialog.getByRole('group', { name: lang === 'es' ? 'Qué añadir' : 'What to add' }).getByRole('button');
		await expect(kinds).toHaveText(lang === 'es' ? ['Medicación', 'Diagnóstico', 'Alergia', 'Vacuna', 'Visita médica', 'Procedimiento'] : ['Medication', 'Condition', 'Allergy', 'Vaccine', 'Visit', 'Procedure']);
		for (let i = 0; i < 6; i++) {
			await kinds.nth(i).click();
			for (const [text, lines] of await labelLines(dialog.getByRole('form'))) expect(lines, `${text} takes one line`).toBe(1);
		}
		// control: squeezed to 60 px, the medicine's labels do wrap, so the count above can fail
		await kinds.nth(0).click();
		await dialog.getByRole('form').locator('label').evaluateAll((ls) => ls.forEach((l) => ((l as HTMLElement).style.width = '60px')));
		expect(Math.max(...(await labelLines(dialog.getByRole('form'))).map(([, n]) => n))).toBeGreaterThan(1);
	});
}

test('switching kind on the timeline keeps what was typed, and a procedure saves from there', async ({ page }) => {
	await page.goto('/timeline?lang=es');
	const card = page.locator('.card', { has: page.getByRole('heading', { name: 'Registros' }) });
	await card.getByRole('button', { name: 'Añadir a mano' }).click();
	const dialog = page.getByRole('dialog');
	const kinds = dialog.getByRole('group', { name: 'Qué añadir' });
	await dialog.getByLabel('Medicamento o suplemento').fill('Vitamina D sintética');
	await kinds.getByRole('button', { name: 'Diagnóstico' }).click();
	await dialog.getByLabel('Diagnóstico').fill('Migraña sintética');
	await kinds.getByRole('button', { name: 'Medicación' }).click();
	await expect(dialog.getByLabel('Medicamento o suplemento')).toHaveValue('Vitamina D sintética');
	await kinds.getByRole('button', { name: 'Diagnóstico' }).click();
	await expect(dialog.getByLabel('Diagnóstico')).toHaveValue('Migraña sintética');

	await kinds.getByRole('button', { name: 'Procedimiento' }).click();
	await dialog.getByLabel('Qué se hizo').fill('Apendicectomía sintética');
	await dialog.getByLabel('Fecha').fill('2019-05-04');
	// while the save is on its way the kind cannot change, so the answer is filed under the kind sent
	let release = () => {};
	const held = new Promise<void>((r) => (release = r));
	await page.route('**/api/profiles/lucia/records/procedure', async (route) => {
		await held;
		await route.continue();
	});
	await dialog.getByRole('button', { name: 'Guardar', exact: true }).click();
	await expect(kinds.getByRole('button', { name: 'Diagnóstico' })).toBeDisabled();
	release();
	// the list turns to procedures, and the timeline places it on its day
	await expect(card.getByRole('button', { name: 'Procedimiento' })).toHaveAttribute('aria-pressed', 'true');
	await expect(card).toContainText('Apendicectomía sintética');
	await expect(card).toContainText('2019-05-04');
	await expect(page.locator('.ev', { hasText: 'Apendicectomía sintética' })).toContainText('05-04');
	// the other kinds still hold what was typed: the dialog stays open on the first of them, never drops it
	await expect(dialog).toBeVisible();
	await expect(dialog.getByText('Guardado.')).toBeVisible();
	await expect(kinds.getByRole('button', { name: 'Medicación' })).toHaveAttribute('aria-pressed', 'true');
	await expect(dialog.getByLabel('Medicamento o suplemento')).toHaveValue('Vitamina D sintética');
	await dialog.getByRole('button', { name: 'Guardar', exact: true }).click();
	await expect(kinds.getByRole('button', { name: 'Diagnóstico' })).toHaveAttribute('aria-pressed', 'true');
	await expect(dialog.getByLabel('Diagnóstico')).toHaveValue('Migraña sintética');
	await expect(card).toContainText('Vitamina D sintética');
	// with no draft left, the last save closes it
	await dialog.getByRole('button', { name: 'Guardar', exact: true }).click();
	await expect(dialog).toBeHidden();
	await expect(card.getByRole('button', { name: 'Diagnóstico' })).toHaveAttribute('aria-pressed', 'true');
	await expect(card).toContainText('Migraña sintética');
});

test('a saved value never comes back as a draft: the form stays on the kind still to save', async ({ page }) => {
	await page.goto('/biomarkers?lang=es');
	await page.getByRole('button', { name: 'Añadir un valor' }).click();
	const form = page.getByRole('form', { name: 'Añadir a mano' });
	const kinds = form.getByRole('group', { name: 'Qué añadir' });
	// a smoking answer is chosen but not saved; then a value on a past day is typed and saved
	await kinds.getByRole('button', { name: 'Tabaquismo' }).click();
	await form.getByRole('button', { name: 'Nunca ha fumado' }).click();
	await kinds.getByRole('button', { name: 'Valor' }).click();
	await form.getByLabel('Nombre tal como aparece').fill('Glucosa sintética');
	await form.getByLabel('Valor', { exact: true }).fill('91');
	await form.getByLabel('Fecha').fill('2025-02-03');
	await form.getByRole('button', { name: 'Guardar', exact: true }).click();
	await expect(kinds.getByRole('button', { name: 'Tabaquismo' })).toHaveAttribute('aria-pressed', 'true');
	await expect(form.getByRole('button', { name: 'Nunca ha fumado' })).toHaveAttribute('aria-pressed', 'true');
	// saving it leaves nothing pending: the value saved before does not come back with its day
	const save = form.getByRole('button', { name: 'Guardar', exact: true });
	const done = page.waitForResponse((r) => r.url().includes('/manual-observations') && r.request().method() === 'POST');
	await save.click();
	await done;
	await expect(save).toBeEnabled();
	await expect(kinds.getByRole('button', { name: 'Tabaquismo' })).toHaveAttribute('aria-pressed', 'true');
	await expect(kinds.getByRole('button', { name: 'Valor' })).toHaveAttribute('aria-pressed', 'false');
});

test('saving a custom-dated value first leaves no draft when smoking is saved later', async ({ page }) => {
	await page.goto('/biomarkers?lang=es');
	await page.getByRole('button', { name: 'Añadir un valor' }).click();
	const form = page.getByRole('form', { name: 'Añadir a mano' });
	const kinds = form.getByRole('group', { name: 'Qué añadir' });
	const value = kinds.getByRole('button', { name: 'Valor' });
	const smoking = kinds.getByRole('button', { name: 'Tabaquismo' });
	const save = form.getByRole('button', { name: 'Guardar', exact: true });
	const post = (r: import('@playwright/test').Response) => r.url().includes('/manual-observations') && r.request().method() === 'POST';

	await form.getByLabel('Nombre tal como aparece').fill('Lactato sintético');
	await form.getByLabel('Valor', { exact: true }).fill('2');
	await form.getByLabel('Fecha').fill('2025-02-03');
	let done = page.waitForResponse(post);
	await save.click();
	expect((await done).ok()).toBe(true);
	await expect(form.getByLabel('Nombre tal como aparece')).toHaveValue('');
	await expect(form.getByLabel('Fecha')).toHaveValue('2025-02-03');

	await smoking.click();
	await form.getByRole('button', { name: 'Nunca ha fumado' }).click();
	done = page.waitForResponse(post);
	await save.click();
	expect((await done).ok()).toBe(true);
	await expect(save).toBeEnabled();
	await expect(smoking).toHaveAttribute('aria-pressed', 'true');
	await expect(value).toHaveAttribute('aria-pressed', 'false');
});

test('two same-day courses with unknown ends have separate readable names below the chart', async ({ page }) => {
	await page.setViewportSize({ width: 1920, height: 1080 });
	const observation = await page.request.post('/api/profiles/lucia/manual-observations', {
		data: { name: 'LDL cholesterol', loinc: '13457-7', unit: 'mg/dL', value: '100', effective_at: '2024-01-04T12:00:00Z' }
	});
	expect(observation.ok()).toBe(true);
	const names = ['Synthetic course A', 'Synthetic course B'];
	for (const name of names) {
		const med = await page.request.post('/api/profiles/lucia/records/medication', {
			data: { name, started: '2025-12-01', med_status: 'stopped' }
		});
		expect(med.ok()).toBe(true);
	}

	await page.goto('/biomarkers?code=ldl_c&lang=en');
	const labels = names.map((name) => `${name} · end date unknown`);
	const fallback = page.getByText(/^Events: /);
	for (const label of labels) {
		await expect(page.locator('svg circle title').filter({ hasText: label })).toHaveCount(1);
	}
	await expect(fallback).toBeVisible();
	for (const label of labels) {
		await expect(fallback).toContainText(label);
		await expect(page.locator('svg text:visible').filter({ hasText: label })).toHaveCount(0);
	}
});

for (const lang of ['en', 'es'] as const) {
	test('a 64-character same-day medication name wraps in Events at 390 px (' + lang + ')', async ({ page }) => {
		await page.setViewportSize({ width: 390, height: 844 });
		await page.clock.setFixedTime(new Date('2026-11-29T12:00:00Z'));
		const observation = await page.request.post('/api/profiles/lucia/manual-observations', {
			data: { name: 'LDL cholesterol', loinc: '13457-7', unit: 'mg/dL', value: '102', effective_at: '2024-01-04T12:00:00Z' }
		});
		expect(observation.ok()).toBe(true);
		const name = 'W'.repeat(64);
		const date = '2025-06-18';
		await page.route('**/api/profiles/lucia/trend?**', async (route) => {
			const response = await route.fetch();
			if (!response.ok()) {
				await route.fulfill({ response });
				return;
			}
			const annotations = [{ date, end: date, label: name, src: 'synthetic-long-medication-' + lang }];
			await route.fulfill({ response, json: { ...(await response.json()), annotations } });
		});

		await page.goto('/biomarkers?code=ldl_c&lang=' + lang);
		const fallback = page.getByText(lang === 'es' ? /^Eventos: / : /^Events: /);
		await expect(fallback).toBeVisible();
		await expect(fallback).toContainText(name);
		// The app view is the scroll container; the root stays 390 px even when this text overflows it.
		expect(await page.locator('.view').evaluate((el) => el.scrollWidth)).toBeLessThanOrEqual(390);
		expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(390);
	});
}


for (const lang of ['en', 'es'] as const) {
	test('medication strengths stay inside their column at 390 px (' + lang + ')', async ({ page }) => {
		await page.setViewportSize({ width: 390, height: 844 });
		const fixtures = [
			['Synthetic long strength ' + lang, 'W'.repeat(64)],
			['Synthetic short strength ' + lang, '400 mg']
		] as const;
		for (const [name, strength] of fixtures) {
			const created = await page.request.post('/api/profiles/lucia/records/medication', {
				data: { name, strength, started: '2025-01-01' }
			});
			expect(created.ok()).toBe(true);
		}
		await page.goto('/drug-check?lang=' + lang);
		const current = page.locator('section[aria-labelledby="med-current"]');
		for (const [name] of fixtures) await expect(current.getByText(name, { exact: true })).toBeVisible();

		const boxes = await current.evaluate(
			(section, names) =>
				names.map((name) => {
					const row = [...section.querySelectorAll<HTMLElement>('.medrow')].find((el) => el.querySelector('b')?.textContent === name)!;
					const strength = row.querySelector<HTMLElement>('.str')!.getBoundingClientRect();
					const column = row.querySelector<HTMLElement>('.p2row > div')!.getBoundingClientRect();
					const overlaps = [...row.querySelectorAll<HTMLElement>('.acts button')].some((button) => {
						const action = button.getBoundingClientRect();
						return strength.left < action.right && strength.right > action.left && strength.top < action.bottom && strength.bottom > action.top;
					});
					return {
						name,
						inside: strength.left >= column.left - 1 && strength.right <= column.right + 1,
						overlaps,
						strength: { left: strength.left, right: strength.right },
						column: { left: column.left, right: column.right }
					};
				}),
			fixtures.map(([name]) => name)
		);
		for (const box of boxes) {
			expect(box.inside, JSON.stringify(box)).toBe(true);
			expect(box.overlaps, JSON.stringify(box)).toBe(false);
		}
		expect(await page.locator('.view').evaluate((el) => el.scrollWidth)).toBeLessThanOrEqual(390);
		expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(390);
	});
}

test('on a phone the record dialog fits the screen', async ({ page }) => {
	await page.setViewportSize({ width: 390, height: 844 });
	await page.goto('/timeline?lang=es');
	const card = page.locator('.card', { has: page.getByRole('heading', { name: 'Registros' }) });
	await card.getByRole('button', { name: 'Añadir a mano' }).click();
	const box = (await page.getByRole('dialog').boundingBox())!;
	expect(box.x).toBeGreaterThanOrEqual(0);
	expect(box.x + box.width).toBeLessThanOrEqual(390);
	await page.keyboard.press('Escape');
	await expect(page.getByRole('dialog')).toBeHidden();
});


for (const lang of ['en', 'es'] as const) {
	test('a value date edited during a pending save stays in the draft (' + lang + ')', async ({ page }) => {
		await page.setViewportSize({ width: 390, height: 844 });
		await page.goto('/biomarkers?lang=' + lang);
		const es = lang === 'es';
		await page.getByRole('button', { name: es ? 'Añadir un valor' : 'Add a value' }).click();
		const form = page.getByRole('form', { name: es ? 'Añadir a mano' : 'Add by hand' });
		const kinds = form.getByRole('group', { name: es ? 'Qué añadir' : 'What to add' });
		const name = form.getByLabel(es ? 'Nombre tal como aparece' : 'Name as printed');
		const value = form.getByLabel(es ? 'Valor' : 'Value', { exact: true });
		const date = form.getByLabel(es ? 'Fecha' : 'Date');
		const save = form.getByRole('button', { name: es ? 'Guardar' : 'Save', exact: true });
		await name.fill('Synthetic pending result ' + lang);
		await value.fill('2');
		await date.fill('2025-02-03');

		const endpoint = '**/api/profiles/lucia/manual-observations';
		let release = () => {};
		const held = new Promise<void>((resolve) => (release = resolve));
		await page.route(endpoint, async (route) => {
			await held;
			await route.continue();
		});
		const sent = page.waitForRequest(endpoint);
		const done = page.waitForResponse(endpoint);
		try {
			await save.click();
			expect((await sent).postDataJSON()).toMatchObject({ effective_at: '2025-02-03' });
			await expect(save).toBeDisabled();
			await date.fill('2025-02-04');
		} finally {
			release();
		}

		expect((await done).ok()).toBe(true);
		await expect(save).toBeEnabled();
		await expect(date).toHaveValue('2025-02-04');
		await expect(name).toHaveValue('');
		await expect(value).toHaveValue('');
		await kinds.getByRole('button', { name: es ? 'Tabaquismo' : 'Smoking status' }).click();
		await kinds.getByRole('button', { name: es ? 'Valor' : 'Value' }).click();
		await expect(date).toHaveValue('2025-02-04');
	});
}

/** The names of Lucía's records of one kind, as stored. */
async function storedNames(page: Page, kind: string, field: string): Promise<string[]> {
	const res = await page.request.get(`/api/profiles/lucia/records/${kind}`);
	expect(res.ok()).toBe(true);
	return ((await res.json()) as { items: { detail: Record<string, unknown> }[] }).items.map((r) => String(r.detail[field]));
}

/** Holds the next POST to `kind` until the returned release is called. */
async function holdPost(page: Page, kind: string) {
	let release = () => {};
	const held = new Promise<void>((resolve) => (release = resolve));
	const url = `/api/profiles/lucia/records/${kind}`;
	await page.route('**' + url, async (route) => {
		if (route.request().method() === 'POST') await held;
		await route.continue();
	});
	const done = page.waitForResponse((r) => r.url().endsWith(url) && r.request().method() === 'POST');
	return { release, done };
}

// Each new-record kind with its own fresh baseline: medication has none, a diagnosis and an allergy start
// with choices already set. A late edit must survive the reset on top of that baseline.
for (const [button, kind, label, field, word] of [
	['Medicación', 'medication', 'Medicamento o suplemento', 'name', 'Medicine'],
	['Diagnóstico', 'condition', 'Diagnóstico', 'text', 'Condition'],
	['Alergia', 'allergy', 'Sustancia', 'substance', 'Allergen'],
	['Vacuna', 'immunization', 'Vacuna', 'vaccine', 'Vaccine'],
	['Visita médica', 'visit', 'Motivo', 'reason_text', 'Visit'],
	['Procedimiento', 'procedure', 'Qué se hizo', 'text', 'Procedure']
] as const) {
	test(`a new ${kind} typed while the save is on its way stays in the form`, async ({ page }) => {
		await page.goto('/timeline?lang=es');
		const card = page.locator('.card', { has: page.getByRole('heading', { name: 'Registros' }) });
		const open = card.getByRole('button', { name: 'Añadir a mano' });
		const dialog = page.getByRole('dialog');
		const kinds = dialog.getByRole('group', { name: 'Qué añadir' });
		const name = dialog.getByLabel(label, { exact: true });
		const save = dialog.getByRole('button', { name: 'Guardar', exact: true });
		const pick = async () => {
			await kinds.getByRole('button', { name: button }).click();
			if (kind === 'visit') await dialog.getByLabel('Día', { exact: true }).fill('2025-02-04');
		};

		// control: with nothing typed during the save, the form resets and the dialog closes
		await open.click();
		await pick();
		await name.fill(`Synthetic ${word} Control`);
		let done = page.waitForResponse((r) => r.url().endsWith(`/api/profiles/lucia/records/${kind}`) && r.request().method() === 'POST');
		await save.click();
		expect((await done).ok()).toBe(true);
		await expect(dialog).toBeHidden();

		await open.click();
		await pick();
		await name.fill(`Synthetic ${word} One`);
		const hold = await holdPost(page, kind);
		try {
			await save.click();
			await expect(save).toBeDisabled();
			if (kind === 'medication') {
				const type = dialog.getByRole('group', { name: 'Tipo' });
				await expect(type.getByRole('button', { name: 'Medicamento', exact: true })).toBeDisabled();
				await expect(type.getByRole('button', { name: 'Suplemento', exact: true })).toBeDisabled();
				await expect(dialog.getByRole('checkbox', { name: 'Ya no se toma' })).toBeDisabled();
			}
			await name.fill(`Synthetic ${word} Two`);
		} finally {
			hold.release();
		}
		expect((await hold.done).ok()).toBe(true);
		await expect(save).toBeEnabled();
		// the late edit is kept as a new draft of the same kind, and the first record is stored as sent
		await expect(dialog).toBeVisible();
		await expect(kinds.getByRole('button', { name: button })).toHaveAttribute('aria-pressed', 'true');
		await expect(name).toHaveValue(`Synthetic ${word} Two`);
		const names = await storedNames(page, kind, field);
		expect(names).toContain(`Synthetic ${word} One`);
		expect(names).toContain(`Synthetic ${word} Control`);
		expect(names).not.toContain(`Synthetic ${word} Two`);
	});
}

test('an edit to only the dose stays open as a new draft', async ({ page }) => {
	await page.goto('/timeline?lang=es');
	const card = page.locator('.card', { has: page.getByRole('heading', { name: 'Registros' }) });
	await card.getByRole('button', { name: 'Añadir a mano' }).click();
	const dialog = page.getByRole('dialog');
	await dialog.getByRole('group', { name: 'Qué añadir' }).getByRole('button', { name: 'Medicación' }).click();
	const name = dialog.getByLabel('Medicamento o suplemento', { exact: true });
	const dose = dialog.getByLabel('Dosis', { exact: true });
	const save = dialog.getByRole('button', { name: 'Guardar', exact: true });
	await name.fill('Synthetic Dose Entry');
	await dose.fill('1 mL');
	const hold = await holdPost(page, 'medication');
	try {
		await save.click();
		await expect(save).toBeDisabled();
		await dose.fill('2 mL');
	} finally {
		hold.release();
	}
	const saved = await hold.done;
	expect(saved.ok()).toBe(true);
	expect((await saved.json()).detail.dose_text).toBe('1 mL');
	await expect(save).toBeEnabled();
	await expect(name).toHaveValue('');
	await expect(dose).toHaveValue('2 mL');
});

for (const [button, kind, label, field, word] of [
	['Medicación', 'medication', 'Medicamento o suplemento', 'name', 'Medicine'],
	['Vacuna', 'immunization', 'Vacuna', 'vaccine', 'Vaccine']
] as const) {
	test(`scan review keeps a ${kind} entry typed during a pending save`, async ({ page }) => {
		const db = process.env.OWNHEALTH_E2E_DB ?? '';
		const sql = (statement: string) => execFileSync('docker', [
			'exec', 'ownhealth-testpg', 'psql', '-U', 'postgres', '-d', db, '-qAtc', statement
		], { encoding: 'utf8' }).trim();
		const item = sql("insert into review_item (household_id, profile_id, kind, payload, reasons) select household_id, id, 'pending_document', '{}', array['synthetic'] from profile where slug = 'lucia' returning id");
		expect(item).toMatch(/^[0-9a-f-]{36}$/);
		try {
			await page.goto('/import-review?lang=es');
			await page.locator(`tr[data-row="${item}"]`).getByRole('button', { name: 'Introducir valores' }).click();
			const form = page.getByRole('form', { name: 'Añadir a mano' });
			await form.getByRole('group', { name: 'Qué añadir' }).getByRole('button', { name: button }).click();
			const name = form.getByLabel(label, { exact: true });
			const save = form.getByRole('button', { name: 'Guardar', exact: true });
			await name.fill(`Synthetic Scan ${word} One`);
			const hold = await holdPost(page, kind);
			try {
				await save.click();
				await expect(save).toBeDisabled();
				await name.fill(`Synthetic Scan ${word} Two`);
			} finally {
				hold.release();
			}
			expect((await hold.done).ok()).toBe(true);
			await expect(save).toBeEnabled();
			await expect(name).toHaveValue(`Synthetic Scan ${word} Two`);
			const names = await storedNames(page, kind, field);
			expect(names).toContain(`Synthetic Scan ${word} One`);
			expect(names).not.toContain(`Synthetic Scan ${word} Two`);
		} finally {
			sql("delete from review_item where id = '" + item + "'");
		}
	});
}

test('scan review counts a linked observation once', async ({ page }) => {
	const db = process.env.OWNHEALTH_E2E_DB ?? '';
	const sql = (statement: string) => execFileSync('docker', [
		'exec', 'ownhealth-testpg', 'psql', '-U', 'postgres', '-d', db, '-qAtc', statement
	], { encoding: 'utf8' }).trim();
	const item = sql("insert into review_item (household_id, profile_id, kind, payload, reasons) select household_id, id, 'pending_document', '{}', array['synthetic'] from profile where slug = 'lucia' returning id");
	expect(item).toMatch(/^[0-9a-f-]{36}$/);
	try {
		await page.goto('/import-review?lang=es');
		await page.locator(`tr[data-row="${item}"]`).getByRole('button', { name: 'Introducir valores' }).click();
		const form = page.getByRole('form', { name: 'Añadir a mano' });
		const save = form.getByRole('button', { name: 'Guardar', exact: true });
		const enterReading = async () => {
			await form.getByLabel('Nombre tal como aparece').fill('Marcador sintético de revisión');
			await form.getByLabel('Valor', { exact: true }).fill('96');
			await form.getByLabel('Fecha').fill('2025-02-04');
			await form.getByLabel('Hora').fill('08:30');
			const done = page.waitForResponse((r) => r.url().includes('/manual-observations') && r.request().method() === 'POST');
			await save.click();
			const response = await done;
			await expect(form.getByLabel('Hora')).toHaveValue('');
			return response;
		};

		const first = await enterReading();
		expect(first.ok()).toBe(true);
		const { id } = await first.json();
		await expect(page.getByText('1 valor guardado', { exact: true })).toBeVisible();

		const repeat = await enterReading();
		expect(repeat.status()).toBe(200);
		expect(await repeat.json()).toMatchObject({ id, linked: true });
		await expect(page.getByText('1 valor guardado', { exact: true })).toBeVisible();
	} finally {
		sql("delete from review_item where id = '" + item + "'");
	}
});

test('on the medications screen a name typed while the save is on its way stays in the open form', async ({ page }) => {
	await page.goto('/drug-check?lang=es');
	const current = page.locator('section[aria-labelledby="med-current"]');
	const form = current.getByRole('form', { name: 'Añadir a mano' });
	const name = form.getByLabel('Medicamento o suplemento');
	const save = form.getByRole('button', { name: 'Guardar', exact: true });

	await current.getByRole('button', { name: 'Añadir a mano' }).click();
	await name.fill('Synthetic Screen Medicine One');
	const hold = await holdPost(page, 'medication');
	try {
		await save.click();
		await expect(save).toBeDisabled();
		await name.fill('Synthetic Screen Medicine Two');
	} finally {
		hold.release();
	}
	expect((await hold.done).ok()).toBe(true);
	await expect(save).toBeEnabled();
	await expect(form).toBeVisible();
	await expect(name).toHaveValue('Synthetic Screen Medicine Two');
	await expect(current.locator('.medrow', { hasText: 'Synthetic Screen Medicine One' })).toHaveCount(1);
	await page.unroute('**/api/profiles/lucia/records/medication');

	// control: saving the kept draft with nothing typed after it closes the form as before
	await save.click();
	await expect(form).toBeHidden();
	await expect(current.locator('.medrow', { hasText: 'Synthetic Screen Medicine Two' })).toHaveCount(1);
});

for (const [lang, width] of [['en', 390], ['es', 390], ['en', 1920]] as const) {
	test('wide event labels that collide move below the chart (' + lang + ', ' + width + ' px)', async ({ page }) => {
		await page.setViewportSize({ width, height: width === 390 ? 844 : 1080 });
		await page.clock.setFixedTime(new Date('2026-11-29T12:00:00Z'));
		const observation = await page.request.post('/api/profiles/lucia/manual-observations', {
			data: { name: 'LDL cholesterol', loinc: '13457-7', unit: 'mg/dL', value: '101', effective_at: '2024-01-04T12:00:00Z' }
		});
		expect(observation.ok()).toBe(true);
		// Fix the annotations so labels from other tests cannot collide with this pair.
		const labels = ['Synthetic A', 'WWWWWWWWWW', 'Event B'];
		const dates = ['2025-03-01', width === 390 ? '2026-03-01' : '2025-06-18', '2026-11-01'];
		await page.route('**/api/profiles/lucia/trend?**', async (route) => {
			const response = await route.fetch();
			if (!response.ok()) {
				await route.fulfill({ response });
				return;
			}
			const annotations = dates.map((date, i) => ({ date, end: date, label: labels[i], src: 'synthetic-event-' + i }));
			await route.fulfill({ response, json: { ...(await response.json()), annotations } });
		});
		await page.goto('/biomarkers?code=ldl_c&lang=' + lang);
		const fallback = page.getByText(lang === 'es' ? /^Eventos: / : /^Events: /);
		const chartText = page.locator('svg text:visible');

		for (const label of labels) {
			await expect(page.locator('svg circle title').filter({ hasText: label })).toHaveCount(1);
		}
		await expect(fallback).toBeVisible();
		for (const label of labels.slice(0, 2)) {
			await expect(fallback).toContainText(label);
			await expect(chartText.filter({ hasText: label })).toHaveCount(0);
		}
		await expect(chartText.filter({ hasText: labels[2] })).toBeVisible();
	});
}

test('correcting a medication in the Spanish Timeline keeps its on-hold status on a phone', async ({ page }) => {
	await page.setViewportSize({ width: 390, height: 844 });
	const before = 'Curso en pausa sintético';
	const after = 'Curso en pausa corregido';
	const end = '2025-02-03';
	const created = await page.request.post('/api/profiles/lucia/records/medication', {
		data: { name: before, started: '2025-01-01', stopped: end, med_status: 'on_hold' }
	});
	expect(created.ok()).toBe(true);
	const original = (await created.json()) as Med;
	await page.goto('/timeline?lang=es');
	const card = page.locator('.card', { has: page.getByRole('heading', { name: 'Registros' }) });
	await card.locator('.p2row', { hasText: before }).getByRole('button', { name: 'Corregir' }).click();

	const dialog = page.getByRole('dialog');
	await expect(dialog.getByLabel('Hasta')).toHaveValue(end);
	await expect(dialog.getByLabel('Ya no se toma')).not.toBeChecked();
	await dialog.getByLabel('Medicamento o suplemento').fill(after);
	await dialog.getByLabel('Motivo del cambio').fill('Corrección del nombre');
	await dialog.getByRole('button', { name: 'Guardar como versión nueva' }).click();
	await expect(dialog).toBeHidden();
	await expect(card.getByText(after, { exact: true })).toBeVisible();

	const versions = await meds(page, true);
	expect(versions.find((med) => med.detail.name === after)).toMatchObject({
		status: 'current', supersedes: original.id, detail: { stopped: end, med_status: 'on_hold' }
	});
	expect(versions.find((med) => med.id === original.id)).toMatchObject({
		status: 'superseded', detail: { name: before, stopped: end, med_status: 'on_hold' }
	});
});

// A diagnosis stored before ends were checked can be active with an end before its start. Correcting
// it must leave a way out: the end stays editable, and clearing it saves the correction.
for (const [action, replacement] of [['cleared', ''], ['corrected', '2020-03-01']] as const) {
	test(`a stored active diagnosis with an end before its start can have that end ${action}`, async ({ page }) => {
		const before = `Rinitis sintética invertida ${action}`;
		const after = `Rinitis sintética corregida ${action}`;
		const created = await page.request.post('/api/profiles/lucia/records/condition', {
			data: { text: before, clinical_status: 'active', onset: '2020-02-01' }
		});
		expect(created.ok()).toBe(true);
		const original = (await created.json()) as { id: string };
		// the row as an older release stored it: the record rules refuse it now, so it is planted with psql
		const db = process.env.OWNHEALTH_E2E_DB ?? '';
		execFileSync('docker', [
			'exec', 'ownhealth-testpg', 'psql', '-v', 'ON_ERROR_STOP=1', '-U', 'postgres', '-d', db, '-qAtc',
			`set session_replication_role = replica; update condition set abatement = '2019-01-01' where id = '${original.id}'`
		], { encoding: 'utf8' });
		await page.goto('/timeline?lang=es');
		const card = page.locator('.card', { has: page.getByRole('heading', { name: 'Registros' }) });
		await card.getByRole('group', { name: 'Qué añadir' }).getByRole('button', { name: 'Diagnóstico' }).click();
		await card.locator('.p2row', { hasText: before }).getByRole('button', { name: 'Corregir' }).click();

		const dialog = page.getByRole('dialog');
		const end = dialog.getByLabel('Finalizó el');
		await expect(end).toHaveValue('2019-01-01');
		await expect(end).toBeEditable();
		await dialog.getByLabel('Diagnóstico').fill(after);
		await dialog.getByLabel('Motivo del cambio').fill('Corrección del nombre');
		// kept as it is, the end is refused on the field, in the page's language
		await dialog.getByRole('button', { name: 'Guardar como versión nueva' }).click();
		await expect(dialog.locator('.fv-tip')).toHaveText('Usa una fecha a partir del 2020-02-01.');
		await expect(end).toHaveAttribute('aria-invalid', 'true');
		await expect(dialog).toBeVisible();
		await end.fill(replacement);
		await dialog.getByRole('button', { name: 'Guardar como versión nueva' }).click();
		await expect(dialog).toBeHidden();
		await expect(card.getByText(after, { exact: true })).toBeVisible();
		const res = await page.request.get('/api/profiles/lucia/records/condition');
		const current = ((await res.json()) as { items: { supersedes: string | null; detail: { text: string; onset: string | null; abatement: string | null } }[] }).items;
		expect(current.find((c) => c.detail.text === after)).toMatchObject({ supersedes: original.id, detail: { onset: '2020-02-01', abatement: replacement || null } });
	});
}

// A lab value is corrected or withdrawn from its biomarker table. A correction keeps the time of day
// the value was drawn (the form names only the day), and a withdrawal needs a reason that says something.
test('a lab value corrected from its table keeps its draw time, and a reason of spaces withdraws nothing', async ({ page }) => {
	const db = process.env.OWNHEALTH_E2E_DB ?? '';
	const sql = (statement: string) => execFileSync('docker', [
		'exec', 'ownhealth-testpg', 'psql', '-v', 'ON_ERROR_STOP=1', '-U', 'postgres', '-d', db, '-qAtc', statement
	], { encoding: 'utf8' }).trim();
	const created = await page.request.post('/api/profiles/lucia/manual-observations', {
		data: { name: 'Glucose', loinc: '2345-7', unit: 'mg/dL', value: '105', effective_at: '2025-03-04T08:00:00+01:00' }
	});
	expect(created.ok()).toBe(true);
	const first = (await created.json()) as { id: string; alias_group: string };
	await page.goto(`/biomarkers?code=${encodeURIComponent(first.alias_group)}&lang=es`);
	const row = page.locator('tr', { hasText: '2025-03-04' });
	await row.getByRole('button', { name: 'Corregir' }).click();
	const form = page.locator('form.p2row');
	await expect(form.getByLabel('Valor')).toHaveValue('105');
	await form.getByLabel('Valor').fill('95');
	// a correction's reason of spaces says nothing either: asked for, and nothing is saved
	await form.getByRole('textbox', { name: 'Motivo del cambio' }).fill('   ');
	await form.getByRole('button', { name: 'Guardar como versión nueva' }).click();
	await expect(form.getByRole('alert')).toHaveText('Hace falta un motivo para corregir este valor.');
	expect(sql(`select count(*) from observation where supersedes = '${first.id}'`)).toBe('0');
	await form.getByRole('textbox', { name: 'Motivo del cambio' }).fill('Error al teclear');
	await form.getByRole('button', { name: 'Guardar como versión nueva' }).click();
	await expect(page.getByRole('status').filter({ hasText: 'Corregido.' })).toBeVisible();
	// the corrected value keeps 08:00 in Madrid, not the day alone
	expect(sql(`select effective_precision || ' ' || to_char(effective_at at time zone 'UTC', 'YYYY-MM-DD"T"HH24:MI') from observation where supersedes = '${first.id}'`)).toBe('exact 2025-03-04T07:00');

	// the row is withdrawn once the table shows the new version: before the reload it is still the one replaced
	await expect(page.locator('tr', { hasText: '2025-03-04' }).locator('td').nth(1)).toContainText('95');
	await page.locator('tr', { hasText: '2025-03-04' }).getByRole('button', { name: 'Retirar' }).click();
	await form.getByRole('textbox', { name: 'Motivo del cambio' }).fill('   ');
	await form.getByRole('button', { name: 'Retirar' }).click();
	await expect(form.getByRole('alert')).toHaveText('Hace falta un motivo para retirar este registro.');
	expect(sql(`select status from observation where supersedes = '${first.id}'`)).toBe('current');
	await form.getByRole('textbox', { name: 'Motivo del cambio' }).fill('Muestra equivocada');
	await form.getByRole('button', { name: 'Retirar' }).click();
	// that was the marker's last value: once the reload leaves no table, the confirmation still shows
	await expect(page.getByText('No hay valores para este biomarcador.')).toBeVisible();
	await expect(page.getByRole('status').filter({ hasText: 'Retirado.' })).toBeVisible();
	expect(sql(`select status from observation where supersedes = '${first.id}'`)).toBe('retracted');
});

// The value was replaced by another session while its form was open: nothing is saved over the newer
// version, and the page says so and shows that version instead of the server's own words.
test('a lab value changed elsewhere while its form is open is not saved over, and the page shows the new version', async ({ page }) => {
	const add = async (data: Record<string, string>) => {
		const res = await page.request.post('/api/profiles/lucia/manual-observations', {
			data: { name: 'Glucose', loinc: '2345-7', unit: 'mg/dL', effective_at: '2025-03-08T08:00:00+01:00', ...data }
		});
		expect(res.ok()).toBe(true);
		return (await res.json()) as { id: string; alias_group: string };
	};
	const first = await add({ value: '111' });
	await page.goto(`/biomarkers?code=${encodeURIComponent(first.alias_group)}&lang=es`);
	const row = page.locator('tr', { hasText: '2025-03-08' });
	const form = page.locator('form.p2row');
	const changed = page.getByRole('status').filter({ hasText: 'Este valor se ha cambiado o retirado mientras tanto' });

	await row.getByRole('button', { name: 'Corregir' }).click();
	await expect(form.getByLabel('Valor')).toHaveValue('111');
	await form.getByLabel('Valor').fill('112');
	await form.getByRole('textbox', { name: 'Motivo del cambio' }).fill('Error al teclear');
	const second = await add({ value: '113', corrects: first.id, reason: 'Otra sesión' });
	await form.getByRole('button', { name: 'Guardar como versión nueva' }).click();
	await expect(changed).toBeVisible();
	await expect(form).toHaveCount(0);
	await expect(row).toHaveCount(1);
	await expect(row.locator('td').nth(1)).toContainText('113');

	await row.getByRole('button', { name: 'Retirar' }).click();
	await expect(changed).toHaveCount(0);
	await form.getByRole('textbox', { name: 'Motivo del cambio' }).fill('Muestra equivocada');
	await add({ value: '114', corrects: second.id, reason: 'Otra sesión' });
	await form.getByRole('button', { name: 'Retirar' }).click();
	await expect(changed).toBeVisible();
	await expect(form).toHaveCount(0);
	await expect(row).toHaveCount(1);
	await expect(row.locator('td').nth(1)).toContainText('114');
});

test('a unit-only lab correction keeps the numeric result and comparator from a grouped report', async ({ page }) => {
	const db = process.env.OWNHEALTH_E2E_DB ?? '';
	const sql = (statement: string) => execFileSync('docker', [
		'exec', 'ownhealth-testpg', 'psql', '-v', 'ON_ERROR_STOP=1', '-U', 'postgres', '-d', db, '-qAtc', statement
	], { encoding: 'utf8' }).trim();
	const created = await page.request.post('/api/profiles/lucia/manual-observations', {
		data: { name: 'Leukocytes', loinc: '6690-2', unit: '/mL', value: '<5000', effective_at: '2025-03-06' }
	});
	expect(created.ok()).toBe(true);
	const { id, alias_group } = await created.json();
	// An English report keeps the grouping comma alongside the parsed number.
	sql(`set session_replication_role = replica; update observation set printed_value = '<5,000' where id = '${id}'`);
	await page.goto(`/biomarkers?code=${encodeURIComponent(alias_group)}&lang=es`);
	await page.locator('tr', { hasText: '2025-03-06' }).getByRole('button', { name: 'Corregir' }).click();
	const form = page.locator('form.p2row');
	await form.getByLabel('Unidad').fill('/uL');
	await form.getByRole('textbox', { name: 'Motivo del cambio' }).fill('Unidad corregida');
	await form.getByRole('button', { name: 'Guardar como versión nueva' }).click();
	await expect(page.getByRole('status').filter({ hasText: 'Corregido.' })).toBeVisible();
	expect(sql(`select value_cmp, value_num::int, printed_unit from observation where supersedes = '${id}'`)).toBe('<|5000|/uL');
});

test.describe('lab saves in flight', () => {
	// The page route must see the request even when the share target worker would claim the tab.
	test.use({ serviceWorkers: 'block' });
	const endpoint = '**/api/profiles/lucia/manual-observations';

	async function submitAndHold(page: Page, form: Locator) {
		let release = () => {};
		const held = new Promise<void>((r) => (release = r));
		await page.route(endpoint, async (route) => {
			await held;
			await route.continue();
		}, { times: 1 });
		const sent = page.waitForRequest(endpoint);
		await form.getByRole('button', { name: 'Guardar como versión nueva' }).click();
		await sent;
		return release;
	}

	// A save answers only the editor it came from: an editor cancelled while its save was on the way
	// leaves the newer editor open with what is typed in it. The confirmation belongs to the profile it
	// was made on: the same marker on another profile (the picker keeps ?code) opens without it.
	test('a late lab correction leaves a newer editor open, and its confirmation stays on its profile', async ({ page }) => {
		const add = async (slug: string, value: string, at: string) => {
			const res = await page.request.post(`/api/profiles/${slug}/manual-observations`, {
				data: { name: 'Glucose', loinc: '2345-7', unit: 'mg/dL', value, effective_at: at }
			});
			expect(res.ok()).toBe(true);
			return (await res.json()) as { id: string; alias_group: string };
		};
		const first = await add('lucia', '101', '2025-05-01T08:00:00+02:00');
		await add('lucia', '102', '2025-05-02T08:00:00+02:00');
		await add('alex', '99', '2025-05-03T08:00:00+02:00');
		await page.goto(`/biomarkers?code=${encodeURIComponent(first.alias_group)}&lang=es`);
		const form = page.locator('form.p2row');
		await page.locator('tr', { hasText: '2025-05-01' }).getByRole('button', { name: 'Corregir' }).click();
		await expect(form.getByLabel('Valor')).toHaveValue('101');
		await form.getByLabel('Valor').fill('100');
		await form.getByRole('textbox', { name: 'Motivo del cambio' }).fill('Error al teclear');
		const release = await submitAndHold(page, form);
		await form.getByRole('button', { name: 'Cancelar' }).click();
		await page.locator('tr', { hasText: '2025-05-02' }).getByRole('button', { name: 'Corregir' }).click();
		await expect(form.getByLabel('Valor')).toHaveValue('102');
		await form.getByLabel('Valor').fill('103');
		release();
		await expect(page.getByRole('status').filter({ hasText: 'Corregido.' })).toBeVisible();
		// the first correction is in the table, and the editor of the second is still open with 103
		await expect(page.locator('tr', { hasText: '2025-05-01' }).locator('td').nth(1)).toContainText('100');
		await expect(form.getByLabel('Valor')).toHaveValue('103');

		await page.getByRole('button', { name: 'Alex Rivera', exact: true }).click();
		await expect(page.locator('tr', { hasText: '2025-05-03' })).toBeVisible();
		expect(new URL(page.url()).searchParams.get('code')).toBe(first.alias_group);
		await expect(page.getByRole('status').filter({ hasText: 'Corregido.' })).toHaveCount(0);
	});

	// The refusal of a cancelled correction arrives after a newer one was saved: the newer confirmation stays.
	test('a late refusal of a cancelled correction does not replace the confirmation of a newer one', async ({ page }) => {
		const created = await page.request.post('/api/profiles/lucia/manual-observations', {
			data: { name: 'Glucose', loinc: '2345-7', unit: 'mg/dL', value: '106', effective_at: '2025-05-05T08:00:00+02:00' }
		});
		expect(created.ok()).toBe(true);
		const { alias_group } = await created.json();
		await page.goto(`/biomarkers?code=${encodeURIComponent(alias_group)}&lang=es`);
		const row = page.locator('tr', { hasText: '2025-05-05' });
		const form = page.locator('form.p2row');
		const type = async (value: string) => {
			await row.getByRole('button', { name: 'Corregir' }).click();
			await expect(form.getByLabel('Valor')).toHaveValue('106');
			await form.getByLabel('Valor').fill(value);
			await form.getByRole('textbox', { name: 'Motivo del cambio' }).fill('Error al teclear');
		};
		await type('107');
		const release = await submitAndHold(page, form);
		await form.getByRole('button', { name: 'Cancelar' }).click();
		await type('108');
		await form.getByRole('button', { name: 'Guardar como versión nueva' }).click();
		await expect(page.getByRole('status').filter({ hasText: 'Corregido.' })).toBeVisible();
		await expect(row.locator('td').nth(1)).toContainText('108');
		const refused = page.waitForResponse((r) => r.url().includes('/lucia/manual-observations') && r.status() === 409);
		// the refusal still loads the values again
		const reloaded = page.waitForResponse('**/api/profiles/lucia/trend?*');
		release();
		await refused;
		await (await reloaded).finished();
		await expect(page.getByRole('status').filter({ hasText: 'Corregido.' })).toBeVisible();
		await expect(page.getByRole('status').filter({ hasText: 'mientras tanto' })).toHaveCount(0);
		await expect(row.locator('td').nth(1)).toContainText('108');
	});

	test('a correction answered after switching profiles keeps its confirmation on the original profile', async ({ page }) => {
		const created = await page.request.post('/api/profiles/lucia/manual-observations', {
			data: { name: 'Glucose', loinc: '2345-7', unit: 'mg/dL', value: '104', effective_at: '2025-05-04T08:00:00+02:00' }
		});
		expect(created.ok()).toBe(true);
		const { alias_group } = await created.json();
		await page.goto(`/biomarkers?code=${encodeURIComponent(alias_group)}&lang=es`);
		await page.locator('tr', { hasText: '2025-05-04' }).getByRole('button', { name: 'Corregir' }).click();
		const form = page.locator('form.p2row');
		await expect(form.getByLabel('Valor')).toHaveValue('104');
		await form.getByLabel('Valor').fill('105');
		await form.getByRole('textbox', { name: 'Motivo del cambio' }).fill('Error al teclear');
		const release = await submitAndHold(page, form);
		const loaded = page.waitForResponse('**/api/profiles/alex/trend?*');
		await page.getByRole('button', { name: 'Alex Rivera', exact: true }).click();
		await (await loaded).finished();
		const saved = page.waitForResponse(endpoint);
		release();
		const response = await saved;
		expect(response.ok()).toBe(true);
		await response.finished();
		await page.waitForLoadState('networkidle');
		await expect(page.getByRole('status').filter({ hasText: 'Corregido.' })).toHaveCount(0);
	});
});

// The drug check on the medicines screen asks again after each change to the medicines, so a medicine
// just added or stopped shows there at once, without a reload.
test('the drug check asks again when a medicine is added or stopped', async ({ page }) => {
	const checks: string[] = [];
	page.on('request', (r) => {
		// only the card's own check: the page also asks for other drugs while it loads
		if (r.url().includes('/api/') && r.url().includes('/drug-check') && r.url().includes('drug=clopidogrel')) checks.push(r.url());
	});
	await page.goto('/drug-check?lang=es');
	await page.getByRole('textbox', { name: 'Nombre del fármaco, por ejemplo clopidogrel' }).fill('clopidogrel');
	await page.getByRole('textbox', { name: 'Nombre del fármaco, por ejemplo clopidogrel' }).press('Enter');
	await expect(page.getByRole('heading', { name: 'Consultar un fármaco' })).toBeVisible();
	await expect.poll(() => checks.length).toBeGreaterThan(0);
	await page.waitForLoadState('networkidle');
	let before = checks.length;
	const current = page.locator('section[aria-labelledby="med-current"]');
	await current.getByRole('button', { name: 'Añadir a mano' }).click();
	const add = current.getByRole('form', { name: 'Añadir a mano' });
	await add.getByLabel('Medicamento o suplemento').fill('Omeprazol sintético');
	await add.getByRole('button', { name: 'Guardar', exact: true }).click();
	const row = current.locator('.medrow', { hasText: 'Omeprazol sintético' });
	await expect(row).toBeVisible();
	await expect.poll(() => checks.length).toBeGreaterThan(before);
	await page.waitForLoadState('networkidle');
	before = checks.length;
	await row.getByRole('button', { name: 'Ya no se toma' }).click();
	await row.getByRole('form', { name: 'Ya no se toma' }).getByRole('button', { name: 'Guardar como versión nueva' }).click();
	await expect(row).toHaveCount(0);
	await expect.poll(() => checks.length).toBeGreaterThan(before);
});

test('a manual observation sends an exact timestamp when Time is filled and a date-only value when left empty', async ({ page }) => {
	await page.goto('/biomarkers?lang=es');
	await page.getByRole('button', { name: 'Añadir un valor' }).click();
	const form = page.getByRole('form', { name: 'Añadir a mano' });
	const save = form.getByRole('button', { name: 'Guardar', exact: true });
	const isManual = (r: import('@playwright/test').Response) => r.url().includes('/manual-observations') && r.request().method() === 'POST';

	// Timed reading: fill Date and Time -> sends RFC 3339 with offset, then resets Time while keeping Date.
	await form.getByLabel('Nombre tal como aparece').fill('Glucosa sintética horaria');
	await form.getByLabel('Valor', { exact: true }).fill('96');
	await form.getByLabel('Fecha').fill('2025-02-04');
	await form.getByLabel('Hora').fill('08:30');
	let done = page.waitForResponse(isManual);
	await save.click();
	const timedRes = await done;
	expect(timedRes.ok()).toBe(true);
	const timedPayload = timedRes.request().postDataJSON() as { effective_at: string };
	expect(timedPayload.effective_at).toMatch(/^2025-02-04T08:30:00[+-]\d{2}:\d{2}$/);
	await expect(form.getByLabel('Fecha')).toHaveValue('2025-02-04');
	await expect(form.getByLabel('Hora')).toHaveValue('');

	// Date-only reading: leave Time blank -> sends plain YYYY-MM-DD.
	await form.getByLabel('Nombre tal como aparece').fill('Glucosa sintética diaria');
	await form.getByLabel('Valor', { exact: true }).fill('93');
	done = page.waitForResponse(isManual);
	await save.click();
	const datedRes = await done;
	expect(datedRes.ok()).toBe(true);
	const datedPayload = datedRes.request().postDataJSON() as { effective_at: string };
	expect(datedPayload.effective_at).toBe('2025-02-04');
});


test('manual observation accepts comparator with range, qualitative text, and titre, and renders them without plotting text as 0', async ({ page }) => {
	await page.goto('/biomarkers?lang=es');
	await page.getByRole('button', { name: 'Añadir un valor' }).click();
	const form = page.getByRole('form', { name: 'Añadir a mano' });
	const save = form.getByRole('button', { name: 'Guardar', exact: true });
	const isManual = (r: import('@playwright/test').Response) => r.url().includes('/manual-observations') && r.request().method() === 'POST';

	const cmpGroup = form.getByRole('group', { name: 'Comparador' });

	// 1. Typing and changing a comparator, plus a one-sided range.
	await expect(form.getByLabel('Nombre tal como aparece')).toBeFocused();
	await form.getByLabel('Nombre tal como aparece').fill('Factor reumatoide sintético');
	await cmpGroup.getByRole('button', { name: '>', exact: true }).click();
	await form.getByLabel('Valor', { exact: true }).fill('<10');
	await cmpGroup.getByRole('button', { name: '<', exact: true }).click();
	await expect(cmpGroup.getByRole('button', { name: '<', exact: true })).toHaveAttribute('aria-pressed', 'true');
	await expect(form.getByLabel('Valor', { exact: true })).toHaveValue('10');
	await expect(form.getByLabel('Valor', { exact: true })).toHaveJSProperty('validity.valid', true);
	await form.getByLabel('Unidad').fill('UI/mL');
	await form.getByLabel('Fecha').fill('2025-03-01');
	// Decimal-comma bound order error sits under the field with aria-invalid + aria-describedby
	await form.getByLabel('Mín. ref.').fill('2,5');
	await form.getByLabel('Máx. ref.').fill('1,5');
	await expect(form.getByLabel('Mín. ref.')).toHaveAttribute('aria-invalid', 'true');
	const lowErrId = await form.getByLabel('Mín. ref.').getAttribute('aria-describedby');
	expect(lowErrId).toBeTruthy();
	await expect(form.locator(`#${lowErrId}`)).toBeVisible();
	await form.getByLabel('Mín. ref.').fill('');
	await form.getByLabel('Máx. ref.').fill('14');
	let done = page.waitForResponse(isManual);
	await save.click();
	expect((await done).ok()).toBe(true);

	// 2. Qualitative "Negativo" with text reference range "Negativo" -> N, unit disabled and omitted
	await form.getByLabel('Nombre tal como aparece').fill('ANA sintético cualitativo');
	await form.getByLabel('Valor', { exact: true }).fill('Negativo');
	await expect(form.getByLabel('Unidad')).toBeDisabled();
	await form.getByLabel('Rango en texto').fill('Negativo');
	await form.getByLabel('Fecha').fill('2025-03-02');
	done = page.waitForResponse(isManual);
	await save.click();
	expect((await done).ok()).toBe(true);

	// 3. Titre "1/160" with text range "<1/80" -> abnormal flag A
	await form.getByLabel('Nombre tal como aparece').fill('ANA sintético título');
	await form.getByLabel('Valor', { exact: true }).fill('1/160');
	await expect(form.getByLabel('Unidad')).toBeDisabled();
	await form.getByLabel('Rango en texto').fill('<1/80');
	await form.getByLabel('Fecha').fill('2025-03-03');
	done = page.waitForResponse(isManual);
	await save.click();
	expect((await done).ok()).toBe(true);

	// 4. Exact decimal in es account with count unit: "1,234" in 10*3/uL with ref high 2 -> 1.234, flag N (not 1234 H)
	await form.getByLabel('Nombre tal como aparece').fill('Leucocitos');
	await form.getByLabel('Valor', { exact: true }).fill('1,234');
	await form.getByLabel('Unidad').fill('10*3/uL');
	await form.getByLabel('Máx. ref.').fill('2');
	await form.getByLabel('Fecha').fill('2025-03-04');
	done = page.waitForResponse(isManual);
	await save.click();
	const leucoSaved = await done;
	expect(leucoSaved.ok()).toBe(true);
	const { id: leucoId } = (await leucoSaved.json()) as { id: string };

	// Verify Biomarkers list asserts the status/flag cell itself (td.nth(2)), not whole-row substring
	const rfRow = page.locator('table.bml tbody tr', { hasText: 'Factor reumatoide sintético' });
	await expect(rfRow.locator('td').nth(1)).toContainText('<10');
	await expect(rfRow.locator('td').nth(2)).toHaveText('En rango (marca del laboratorio)');

	const anaQualRow = page.locator('table.bml tbody tr', { hasText: 'ANA sintético cualitativo' });
	await expect(anaQualRow.locator('td').nth(1)).toHaveText('Negativo');
	await expect(anaQualRow.locator('td').nth(2)).toHaveText('En rango (marca del laboratorio)');

	const anaTitreRow = page.locator('table.bml tbody tr', { hasText: 'ANA sintético título' });
	await expect(anaTitreRow.locator('td').nth(1)).toHaveText('1/160');
	await expect(anaTitreRow.locator('td').nth(2)).toHaveText('Anormal (marca del laboratorio)');

	// Verify stored qualitative units and the printed and numeric forms of the decimal.
	const obsApi = await page.request.get('/api/profiles/lucia/observations?limit=500');
	expect(obsApi.ok()).toBe(true);
	const obsItems = (await obsApi.json()).items as Array<{
		id: string;
		value: number | null;
		unit: string | null;
		interpretation: string | null;
		printed: { name: string; value: string; unit: string | null };
	}>;
	const qualItem = obsItems.find((i) => i.printed.name === 'ANA sintético cualitativo');
	expect(qualItem).toBeDefined();
	expect(qualItem!.printed.unit).toBeNull();
	expect(qualItem!.unit).toBeNull();
	expect(obsItems.find((i) => i.id === leucoId)).toMatchObject({
		printed: { name: 'Leucocitos', value: '1,234' },
		value: 1.234,
		interpretation: 'N'
	});

	// Add an earlier measurement so treating the current bound as a measurement would show a change.
	await form.getByLabel('Nombre tal como aparece').fill('Factor reumatoide sintético');
	await form.getByLabel('Valor', { exact: true }).fill('5');
	await form.getByLabel('Unidad').fill('UI/mL');
	await form.getByLabel('Fecha').fill('2025-02-01');
	done = page.waitForResponse(isManual);
	await save.click();
	expect((await done).ok()).toBe(true);

	// Open trend view for "<10" -> shows <10, range ≤ 14, and in-range status chip in the status cell
	await rfRow.getByRole('link').click();
	await expect(page.locator('.kv .big')).toHaveText('<10');
	await expect(page.locator('table tbody tr').first()).toContainText('≤ 14');
	await expect(page.locator('table tbody tr').first().locator('td').nth(6)).toHaveText('En rango');
	const changeCard = page.locator('.card', { has: page.getByRole('heading', { name: '¿Es real el último cambio?' }) });
	await expect(changeCard).toBeVisible();
	await expect(changeCard.getByText('Cambio', { exact: true })).toHaveCount(0);

	// Open trend view for "Negativo" -> shows Negativo as text, NO numeric svg chart plotted as 0
	await page.locator('a.btn[href="/biomarkers"]').click();
	await page.locator('table.bml tbody tr', { hasText: 'ANA sintético cualitativo' }).getByRole('link').click();
	await expect(page.locator('.kv .big')).toHaveText('Negativo');
	await expect(page.locator('main svg[role="group"]')).toHaveCount(0);
	await expect(page.locator('table tbody tr').first()).toContainText('Negativo');
	await expect(page.locator('table tbody tr').first().locator('td').nth(6)).toHaveText('En rango (marca del laboratorio)');

	// Open trend view for titre "1/160" -> shows 1/160, range <1/80, the abnormal lab flag in words, NO numeric svg chart
	await page.locator('a.btn[href="/biomarkers"]').click();
	await page.locator('table.bml tbody tr', { hasText: 'ANA sintético título' }).getByRole('link').click();
	await expect(page.locator('.kv .big')).toHaveText('1/160');
	await expect(page.locator('main svg[role="group"]')).toHaveCount(0);
	await expect(page.locator('table tbody tr').first()).toContainText('<1/80');
	await expect(page.locator('table tbody tr').first().locator('td').nth(6)).toHaveText('Anormal (marca del laboratorio)');
});

test('the comparator controls follow a labelled titre', async ({ page }) => {
	await page.goto('/biomarkers?lang=es');
	await page.getByRole('button', { name: 'Añadir un valor' }).click();
	const form = page.getByRole('form', { name: 'Añadir a mano' });
	const value = form.getByLabel('Valor', { exact: true });
	const cmp = (name: string) => form.getByRole('group', { name: 'Comparador' })
		.getByRole('button', { name, exact: true });
	await expect(value).toHaveAttribute('maxlength', '100');
	await value.fill('Negativo (<1/80)');
	await expect(cmp('<')).toHaveAttribute('aria-pressed', 'true');
	await cmp('>').click();
	await expect(value).toHaveValue('Negativo (>1/80)');
	await expect(cmp('>')).toHaveAttribute('aria-pressed', 'true');
	await cmp('=').click();
	await expect(value).toHaveValue('Negativo (1/80)');
	await expect(cmp('=')).toHaveAttribute('aria-pressed', 'true');
	await value.fill('80');
	await cmp('>').click();
	await value.fill('Negativo (1/80)');
	await expect(cmp('=')).toHaveAttribute('aria-pressed', 'true');
	await expect(form.getByLabel('Unidad')).toBeDisabled();
	await value.fill('80');
	await cmp('>').click();
	await value.fill('=1/80');
	await expect(cmp('=')).toHaveAttribute('aria-pressed', 'true');
	await cmp('<').click();
	await expect(value).toHaveValue('1/80');
	// editing a bare titre keeps the comparator the person chose
	await value.fill('1/160');
	await expect(cmp('<')).toHaveAttribute('aria-pressed', 'true');
	await value.fill('Negativo');
	await expect(cmp('=')).toHaveAttribute('aria-pressed', 'true');
	await expect(cmp('>')).toBeDisabled();
	await expect(form.getByLabel('Unidad')).toBeDisabled();

	await value.fill('Negativo (<1/80)');
	await cmp('>').click();
	await form.getByLabel('Nombre tal como aparece').fill('Anticuerpo sintético con etiqueta');
	await form.getByLabel('Rango en texto').fill('Negativo');
	await form.getByLabel('Fecha').fill('2025-03-06');
	const done = page.waitForResponse((r) => r.url().includes('/manual-observations') && r.request().method() === 'POST');
	await form.getByRole('button', { name: 'Guardar', exact: true }).click();
	const response = await done;
	expect(response.ok()).toBe(true);
	expect(response.request().postDataJSON()).toMatchObject({ value: 'Negativo (>1/80)', value_cmp: '>' });
});

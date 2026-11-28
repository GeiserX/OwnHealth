// Who a profile is, as lab reports print it (PUT /api/profiles/{p}/identity): the first-run setup form and
// the Add relative form say under the name that reports are matched by the name and the birth date; a
// sister or brother is a relationship of its own; the form starts each new relative at the default
// relationship again; and Settings corrects a managed profile's name and birth date, keeps its slug and
// says that documents already imported are not checked again. In both languages.
import { expect, test, type Page } from '@playwright/test';

const CASES = [
	{
		lang: 'es',
		add: 'Añadir familiar',
		save: 'Añadir perfil',
		name: 'Nombre',
		rel: 'Parentesco',
		hintSelf: 'Como aparece en tus informes de laboratorio (nombre y apellidos), y la fecha de nacimiento como en tu documento de identidad: los informes se asocian por ambos.',
		hintRel: 'Como aparece en sus informes de laboratorio (nombre y apellidos), y la fecha de nacimiento como en su documento de identidad: los informes se asocian por ambos.',
		sibling: 'Hermana o hermano',
		siblingCard: 'hermana o hermano',
		child: 'Hija o hijo',
		edit: 'Editar',
		birth: 'Fecha de nacimiento',
		saveId: 'Guardar',
		saved: 'Guardado. Los documentos ya importados no se vuelven a comprobar.',
		slug: (s: string) => `El nombre corto ${s} no cambia.`,
		yourName: 'Tu nombre'
	},
	{
		lang: 'en',
		add: 'Add relative',
		save: 'Add profile',
		name: 'Name',
		rel: 'Relationship',
		hintSelf: 'As on your lab reports (first name and surnames), and the birth date as on your ID: reports are matched by both.',
		hintRel: 'As on their lab reports (first name and surnames), and the birth date as on their ID: reports are matched by both.',
		sibling: 'Sibling',
		siblingCard: 'sibling',
		child: 'Child',
		edit: 'Edit',
		birth: 'Birth date',
		saveId: 'Save',
		saved: 'Saved. Documents already imported are not checked again.',
		slug: (s: string) => `The short name ${s} stays the same.`,
		yourName: 'Your name'
	}
] as const;

const relativeForm = (page: Page, c: (typeof CASES)[number]) => page.getByRole('form', { name: new RegExp(c.add) });

async function addRelative(page: Page, c: (typeof CASES)[number], name: string, relationship: string) {
	await page.getByRole('button', { name: c.add, exact: true }).click();
	const form = relativeForm(page, c);
	await form.getByRole('textbox', { name: c.name, exact: true }).fill(name);
	await form.getByRole('combobox', { name: c.rel }).selectOption(relationship);
	await form.getByRole('button', { name: c.save, exact: true }).click();
	await expect(form).toBeHidden();
}

for (const c of CASES) {
	test(`the Add relative form explains the name, offers a sister or brother and starts over, in ${c.lang}`, async ({ page }) => {
		const errors: string[] = [];
		page.on('pageerror', (e) => errors.push(e.message));
		const stamp = Date.now().toString(36);
		await page.goto(`/family?lang=${c.lang}`);
		await page.getByRole('button', { name: c.add, exact: true }).click();
		const form = relativeForm(page, c);
		const name = form.getByRole('textbox', { name: c.name, exact: true });
		await expect(form.getByText(c.hintRel, { exact: true })).toBeVisible();
		await expect(name).toHaveAccessibleDescription(c.hintRel);
		// the relationship list names a sister or brother
		await expect(form.getByRole('combobox', { name: c.rel }).getByRole('option', { name: c.sibling, exact: true })).toHaveCount(1);
		await form.getByRole('button', { name: /Cancelar|Cancel/ }).click();

		// a parent first: the next relative starts at the default relationship again
		await addRelative(page, c, `Rosa${stamp} Ortega`, 'parent');
		await page.getByRole('button', { name: c.add, exact: true }).click();
		await expect(relativeForm(page, c).getByRole('combobox', { name: c.rel })).toHaveValue('child');
		await expect(relativeForm(page, c).getByRole('textbox', { name: c.name, exact: true })).toHaveValue('');
		await relativeForm(page, c).getByRole('button', { name: /Cancelar|Cancel/ }).click();

		// a sister: her card says so, and the server keeps the relationship
		const sister = `Marta${stamp} Rivera`;
		await addRelative(page, c, sister, 'sibling');
		await expect(page.getByRole('button', { name: new RegExp(`^\\S+ ${sister}`) })).toContainText(c.siblingCard);
		const me = await (await page.request.get('/api/me')).json();
		const made = me.profiles.find((p: { display_name: string }) => p.display_name === sister);
		expect(made?.relationship).toBe('sibling');
		expect(errors).toEqual([]);
	});

	test(`Settings corrects a relative's name and birth date and keeps the slug, in ${c.lang}`, async ({ page, baseURL }) => {
		const errors: string[] = [];
		page.on('pageerror', (e) => errors.push(e.message));
		const stamp = Date.now().toString(36);
		const typo = `Pablo${stamp} Rivra`;
		const fixed = `Pablo${stamp} Rivera Ortega`;
		const r = await page.request.post('/api/household/profiles', {
			headers: { Origin: baseURL! },
			data: { display_name: typo, role: 'guardian', relationship: 'sibling', birth_date: '1984-03-02', sex_at_birth: 'male', country: 'ES' }
		});
		expect(r.status(), await r.text()).toBe(201);
		const { slug } = await r.json();
		// another profile is the active one, so the Import & review link has to switch to the corrected one
		const o = await page.request.post('/api/household/profiles', {
			headers: { Origin: baseURL! },
			data: { display_name: `Carmen${stamp} Ortega`, role: 'guardian', relationship: 'parent' }
		});
		expect(o.status(), await o.text()).toBe(201);
		const other = (await o.json()).slug;
		await page.addInitScript((s) => localStorage.setItem('oh.profile', s), other);

		await page.goto(`/settings?lang=${c.lang}`);
		const card = page.locator('section.card').filter({ has: page.getByRole('heading', { name: typo }) });
		await expect(card).toContainText('1984-03-02');
		await card.getByRole('button', { name: `${c.edit} · ${typo}` }).click();
		const form = card.getByRole('form');
		const name = form.getByRole('textbox', { name: c.name, exact: true });
		await expect(name).toBeFocused();
		await expect(name).toHaveValue(typo);
		await expect(name).toHaveAccessibleDescription(c.hintRel);
		await expect(form).toContainText(c.slug(slug));
		await expect(form).toContainText(c.saved.split('. ').slice(1).join('. '));
		await name.fill(fixed);
		await form.getByLabel(c.birth).fill('1984-02-03');
		await form.getByRole('button', { name: c.saveId, exact: true }).click();

		const done = page.locator('section.card').filter({ has: page.getByRole('heading', { name: fixed }) });
		await expect(done.getByRole('status')).toContainText(c.saved);
		await expect(done.getByRole('status')).toBeFocused();
		await expect(done).toContainText('1984-02-03');
		const me = await (await page.request.get('/api/me')).json();
		const p = me.profiles.find((x: { slug: string }) => x.slug === slug);
		expect(p?.display_name).toBe(fixed);
		const audit = await (await page.request.get(`/api/audit?profile=${slug}&limit=20`)).json();
		expect(audit.items.some((e: { action: string }) => e.action === 'profile_change')).toBe(true);
		// the link to Import & review opens the corrected profile's queue, not the active one's
		await done.getByRole('status').getByRole('link').click();
		await expect(page).toHaveURL(/\/import-review/);
		expect(await page.evaluate(() => localStorage.getItem('oh.profile'))).toBe(slug);
		expect(errors).toEqual([]);
	});

	test(`the first-run setup form explains the name, in ${c.lang}`, async ({ page }) => {
		await page.route('**/api/auth/state', (route) =>
			route.fulfill({ json: { setup_needed: true, passkeys_possible: true, password_allowed: false, oidc: { enabled: false, label: null }, user: null, auth_kind: null } })
		);
		await page.goto(`/login?lang=${c.lang}`);
		const name = page.getByRole('textbox', { name: c.yourName, exact: true });
		await expect(name).toBeVisible();
		await expect(name).toHaveAccessibleDescription(c.hintSelf);
	});
}

// Who a profile is, as lab reports print it (PUT /api/profiles/{p}/identity): the first-run setup form and
// the Add relative form say under the name that reports are matched by the name and the birth date; a
// sister or brother is a relationship of its own; the form starts each new relative at the default
// relationship again; and Settings corrects a managed profile's name and birth date, keeps its slug and
// says that documents already imported are not checked again. The edit form shows its own problems next to
// Save (no name, a name another profile has, a minor's birth date that would lift the minor rule), and a
// save that changes nothing shows no note. A child of age who has not taken over her profile keeps an
// adult's birth date, and the form says why. In both languages.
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
		yourName: 'Tu nombre',
		nameNeeded: 'Hace falta un nombre.',
		sameName: 'Otro perfil tiene este nombre.',
		minor: 'Cuando un perfil tiene datos genómicos o comparte datos con la familia, la fecha de nacimiento de un menor no se puede cambiar',
		ofAge: 'Esta persona ya es mayor de edad, así que el acceso de los tutores termina cuando se haga cargo de este perfil',
		link: 'Importar y revisar'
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
		yourName: 'Your name',
		nameNeeded: 'A name is needed.',
		sameName: 'Another profile has this name.',
		minor: "Once a profile has genome data or family sharing, a minor's birth date cannot be changed",
		ofAge: 'This person is of age, so guardian access ends when they take over this profile',
		link: 'Import & review'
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

// Every profile a test adds is deleted after it. Left in place, they piled up (about 80 after a few
// repeats), and the Settings and Home pages grew too slow to answer under load. The run uses one
// worker, so a profile that was not there before the test is one this test added.
const householdSlugs = async (page: Page) =>
	((await (await page.request.get('/api/household')).json()) as { profiles: { slug: string }[] }).profiles.map((p) => p.slug);
let existing = new Set<string>();
test.beforeEach(async ({ page }) => {
	existing = new Set(await householdSlugs(page));
});
test.afterEach(async ({ page }) => {
	for (const slug of await householdSlugs(page)) {
		if (existing.has(slug)) continue;
		const res = await page.request.delete(`/api/profiles/${slug}`, { params: { confirm: slug } });
		expect(res.ok(), await res.text()).toBe(true);
	}
});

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
		await expect(done.getByRole('status').getByRole('link')).toHaveText(c.link);
		await done.getByRole('status').getByRole('link').click();
		await expect(page).toHaveURL(/\/import-review/);
		expect(await page.evaluate(() => localStorage.getItem('oh.profile'))).toBe(slug);
		expect(errors).toEqual([]);
	});

	test(`the edit form keeps its problems next to Save and a save that changes nothing says nothing, in ${c.lang}`, async ({ page, baseURL }) => {
		const errors: string[] = [];
		page.on('pageerror', (e) => errors.push(e.message));
		const stamp = Date.now().toString(36);
		const kid = `Nora${stamp} Rivera`;
		const r = await page.request.post('/api/household/profiles', {
			headers: { Origin: baseURL! },
			data: { display_name: kid, role: 'guardian', relationship: 'child', birth_date: '2018-04-09', sex_at_birth: 'female', country: 'ES' }
		});
		expect(r.status(), await r.text()).toBe(201);
		const { slug } = await r.json();
		const sends: string[] = [];
		page.on('request', (q) => {
			if (q.method() === 'PUT' && q.url().endsWith(`/profiles/${slug}/identity`)) sends.push(q.postData() ?? '');
		});
		await page.goto(`/settings?lang=${c.lang}`);
		const card = page.locator('section.card').filter({ has: page.getByRole('heading', { name: kid }) });
		const edit = card.getByRole('button', { name: `${c.edit} · ${kid}` });
		await edit.click();
		const form = card.getByRole('form');
		const name = form.getByRole('textbox', { name: c.name, exact: true });
		const save = form.getByRole('button', { name: c.saveId, exact: true });

		// a name of spaces only: the form says so next to Save and sends nothing
		await name.fill('   ');
		await save.click();
		const alert = form.getByRole('alert');
		await expect(alert).toHaveText(c.nameNeeded);
		const [a, b] = [await alert.boundingBox(), await save.boundingBox()];
		expect(a && b && b.y - (a.y + a.height)).toBeLessThan(40);
		expect(sends).toEqual([]);

		// the name of another profile is pointed out
		const other = (await (await page.request.get('/api/me')).json()).profiles.find((x: { slug: string }) => x.slug !== slug);
		await name.fill(other.display_name);
		await expect(form.getByText(c.sameName)).toBeVisible();
		await expect(name).toHaveAccessibleDescription(new RegExp(c.sameName.replace('.', '\\.')));

		// the same values again: the form closes with no note and the focus back on Edit
		await name.fill(kid);
		await save.click();
		await expect(form).toBeHidden();
		await expect(card.getByRole('status')).toHaveCount(0);
		await expect(edit).toBeFocused();
		const audit = await (await page.request.get(`/api/audit?profile=${slug}&limit=20`)).json();
		expect(audit.items.some((e: { action: string }) => e.action === 'profile_change')).toBe(false);

		// without genome data, a minor's birth date can be corrected earlier
		await edit.click();
		const noraForm = card.getByRole('form');
		await noraForm.getByLabel(c.birth).fill('2018-04-08');
		await noraForm.getByRole('button', { name: c.saveId, exact: true }).click();
		await expect(card.getByRole('status')).toContainText(c.saved);
		await expect(card).toContainText('2018-04-08');

		// with genome data (demo Lucía), a minor's birth date is frozen both ways and cannot be cleared
		const luciaSends: string[] = [];
		page.on('request', (q) => {
			if (q.method() === 'PUT' && q.url().endsWith('/profiles/lucia/identity')) luciaSends.push(q.postData() ?? '');
		});
		const luciaCard = page.locator('section.card').filter({ has: page.getByRole('heading', { name: 'Lucía Rivera' }) });
		await luciaCard.getByRole('button', { name: `${c.edit} · Lucía Rivera` }).click();
		const luciaForm = luciaCard.getByRole('form');
		const luciaSave = luciaForm.getByRole('button', { name: c.saveId, exact: true });
		for (const [i, birth] of ['', '2017-06-20', '2017-06-30'].entries()) {
			await luciaForm.getByLabel(c.birth).fill(birth);
			await luciaSave.click();
			await expect.poll(() => luciaSends.length).toBe(i + 1);
			await expect(luciaForm.getByRole('alert')).toContainText(c.minor);
		}
		await luciaForm.getByRole('button', { name: /Cancelar|Cancel/ }).click();
		const hh = await (await page.request.get('/api/household')).json();
		expect(hh.profiles.find((x: { slug: string }) => x.slug === 'lucia')?.birth_date).toBe('2017-06-21');

		// with genome data (demo Alex), an adult's birth date cannot be cleared or set to a minor's age
		const alexSends: string[] = [];
		page.on('request', (q) => {
			if (q.method() === 'PUT' && q.url().endsWith('/profiles/alex/identity')) alexSends.push(q.postData() ?? '');
		});
		const alexCard = page.locator('section.card').filter({ has: page.getByRole('heading', { name: 'Alex Rivera' }) });
		await alexCard.getByRole('button', { name: `${c.edit} · Alex Rivera` }).click();
		const alexForm = alexCard.getByRole('form');
		const alexSave = alexForm.getByRole('button', { name: c.saveId, exact: true });
		for (const [i, birth] of ['2019-05-14', ''].entries()) {
			await alexForm.getByLabel(c.birth).fill(birth);
			await alexSave.click();
			await expect.poll(() => alexSends.length).toBe(i + 1);
			await expect(alexForm.getByRole('alert')).toContainText(c.minor);
		}
		const hh2 = await (await page.request.get('/api/household')).json();
		expect(hh2.profiles.find((x: { slug: string }) => x.slug === 'alex')?.birth_date).toBe('1979-05-14');
		expect(errors).toEqual([]);
	});

	test(`a child of age keeps an adult's birth date until she takes over her profile, in ${c.lang}`, async ({ page, baseURL }) => {
		const errors: string[] = [];
		page.on('pageerror', (e) => errors.push(e.message));
		const stamp = Date.now().toString(36);
		const grown = `Iria${stamp} Rivera`;
		const r = await page.request.post('/api/household/profiles', {
			headers: { Origin: baseURL! },
			data: { display_name: grown, role: 'guardian', relationship: 'child', birth_date: '2000-04-09', sex_at_birth: 'female', country: 'ES' }
		});
		expect(r.status(), await r.text()).toBe(201);
		const { slug } = await r.json();
		const sends: string[] = [];
		page.on('request', (q) => {
			if (q.method() === 'PUT' && q.url().endsWith(`/profiles/${slug}/identity`)) sends.push(q.postData() ?? '');
		});
		await page.goto(`/settings?lang=${c.lang}`);
		const card = page.locator('section.card').filter({ has: page.getByRole('heading', { name: grown }) });
		await card.getByRole('button', { name: `${c.edit} · ${grown}` }).click();
		const form = card.getByRole('form');
		// clearing her birth date, or giving her a minor's, would keep her guardians once she takes it over
		for (const [i, birth] of ['', '2018-04-09'].entries()) {
			await form.getByLabel(c.birth).fill(birth);
			await form.getByRole('button', { name: c.saveId, exact: true }).click();
			await expect.poll(() => sends.length).toBe(i + 1);
			await expect(form.getByRole('alert')).toContainText(c.ofAge);
		}
		const hh = await (await page.request.get('/api/household')).json();
		expect(hh.profiles.find((x: { slug: string }) => x.slug === slug)?.birth_date).toBe('2000-04-09');
		expect(errors).toEqual([]);
	});

	test(`Edit opens again only once the corrected values are back, in ${c.lang}`, async ({ page, baseURL }) => {
		const stamp = Date.now().toString(36);
		const who = `Iker${stamp} Rivera`;
		const r = await page.request.post('/api/household/profiles', {
			headers: { Origin: baseURL! },
			data: { display_name: who, role: 'guardian', relationship: 'sibling', birth_date: '1990-01-05', sex_at_birth: 'male', country: 'ES' }
		});
		expect(r.status(), await r.text()).toBe(201);
		// the household reload after the save is held until the test lets it go
		let release = () => {};
		const held = new Promise<void>((done) => (release = done));
		let hold = false;
		await page.route('**/api/household', async (route) => {
			if (hold && route.request().method() === 'GET') await held;
			await route.continue();
		});
		await page.goto(`/settings?lang=${c.lang}`);
		const card = page.locator('section.card').filter({ has: page.getByRole('heading', { name: who }) });
		const edit = card.getByRole('button', { name: `${c.edit} · ${who}` });
		await edit.click();
		const form = card.getByRole('form');
		await form.getByLabel(c.birth).fill('1990-05-01');
		hold = true;
		await form.getByRole('button', { name: c.saveId, exact: true }).click();
		await expect(card.getByRole('status')).toContainText(c.saved);
		// the card still shows the old birth date: Edit would open the form with it
		await expect(edit).toBeDisabled();
		release();
		await expect(card).toContainText('1990-05-01');
		await expect(edit).toBeEnabled();
	});

	test(`Edit stays disabled while /api/me is still reloading after a save, in ${c.lang}`, async ({ page, baseURL }) => {
		const stamp = Date.now().toString(36);
		const who = `Nerea${stamp} Rivera`;
		const r = await page.request.post('/api/household/profiles', {
			headers: { Origin: baseURL! },
			data: { display_name: who, role: 'guardian', relationship: 'sibling', birth_date: '1991-02-06', sex_at_birth: 'female', country: 'ES' }
		});
		expect(r.status(), await r.text()).toBe(201);
		let releaseMe = () => {};
		const meHeld = new Promise<void>((done) => (releaseMe = done));
		let markMeStarted = () => {};
		const meStarted = new Promise<void>((done) => (markMeStarted = done));
		let holdMe = false;
		await page.route('**/api/me', async (route) => {
			if (holdMe && route.request().method() === 'GET') {
				markMeStarted();
				await meHeld;
			}
			await route.continue();
		});
		await page.goto(`/settings?lang=${c.lang}`);
		const card = page.locator('section.card').filter({ has: page.getByRole('heading', { name: who }) });
		const edit = card.getByRole('button', { name: `${c.edit} · ${who}` });
		await edit.click();
		const form = card.getByRole('form');
		await form.getByLabel(c.birth).fill('1991-06-02');
		holdMe = true;
		await form.getByRole('button', { name: c.saveId, exact: true }).click();
		await expect(card.getByRole('status')).toContainText(c.saved);
		// /api/household finishes first while /api/me is still held: Edit must stay disabled so a second save cannot overlap
		await expect(card).toContainText('1991-06-02');
		await meStarted;
		await expect(edit).toBeDisabled();
		releaseMe();
		await expect(edit).toBeEnabled();
	});

	test(`the name hint on Add relative stays under the name on a narrow screen, in ${c.lang}`, async ({ page }) => {
		await page.setViewportSize({ width: 390, height: 844 });
		await page.goto(`/family?lang=${c.lang}`);
		await page.getByRole('button', { name: c.add, exact: true }).click();
		const form = relativeForm(page, c);
		const hint = form.getByText(c.hintRel, { exact: true });
		await expect(hint).toBeVisible();
		// both boxes read in one layout: two separate reads let a page shift between them skew the result
		const at = await form.getByRole('textbox', { name: c.name, exact: true }).evaluate((name, h) => {
			const [n, b] = [name.getBoundingClientRect(), (h as Element).getBoundingClientRect()];
			return { top: b.top - n.top, below: b.top - n.bottom, left: b.left - n.left };
		}, await hint.elementHandle());
		// right under the name field, not under the selects that wrap below it
		expect(at.top).toBeGreaterThan(0);
		expect(at.below).toBeLessThan(16);
		expect(Math.abs(at.left)).toBeLessThan(4);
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

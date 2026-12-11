// The family-history drawer on the Family screen: it asks the sex at birth only when the relationship
// does not say it (a cousin, a sibling), sends the sex the relationship says (a grandfather is male),
// and gives every condition a detail box, required where the kind means nothing without it (which
// cancer, which gene). The detail then shows in the list and on the patterns card. Synthetic data: the
// demo's Alex Rivera, with relatives added here and removed at the end.
import { expect, test, type Page } from '@playwright/test';

const CASES = [
	{
		lang: 'en',
		add: 'Add to family history',
		rel: 'Relationship',
		sex: 'Sex at birth',
		condAdd: 'Add condition',
		save: 'Save',
		list: 'Family members',
		optional: 'Detail (optional)',
		cancer: 'Which cancer (for example, lung)',
		gene: 'Which gene or variant (for example, BRCA2)',
		lung: 'lung',
		nameOnly: ' Cancer ',
		nameOnlyError: "The detail repeats the condition's name; it needs to say which cancer, gene or condition.",
		cousin: 'Paternal cousin · cancer (other site): lung',
		grandfather: 'Paternal grandfather · known hereditary gene variant: BRCA2',
		pattern: 'Paternal grandfather · gene variant (BRCA2)',
		remove: 'Remove from family history',
		removeOk: 'Remove'
	},
	{
		lang: 'es',
		add: 'Añadir al historial',
		rel: 'Parentesco',
		sex: 'Sexo al nacer',
		condAdd: 'Añadir enfermedad',
		save: 'Guardar',
		list: 'Familiares',
		optional: 'Detalle (opcional)',
		cancer: 'Qué cáncer (por ejemplo, pulmón)',
		gene: 'Qué gen o variante (por ejemplo, BRCA2)',
		lung: 'pulmón',
		nameOnly: 'cáncer (otra localización)',
		nameOnlyError: 'El detalle repite el nombre de la enfermedad; tiene que decir qué cáncer, gen o enfermedad.',
		cousin: 'Primo o prima por parte de padre · cáncer (otra localización): pulmón',
		grandfather: 'Abuelo paterno · variante genética hereditaria conocida: BRCA2',
		pattern: 'Abuelo paterno · variante gen. (BRCA2)',
		remove: 'Quitar del historial familiar',
		removeOk: 'Quitar'
	}
] as const;

type Case = (typeof CASES)[number];

/** The body of the next family-history POST the page sends. */
function nextAdd(page: Page) {
	return page.waitForRequest((r) => r.method() === 'POST' && /\/api\/profiles\/alex\/family$/.test(r.url())).then((r) => r.postDataJSON());
}

async function removeRelative(page: Page, c: Case, line: string) {
	await page.getByRole('list', { name: c.list }).getByRole('button', { name: line }).click();
	const form = page.locator('form.drawer');
	await form.getByRole('button', { name: c.remove }).click();
	await form.getByRole('button', { name: c.removeOk, exact: true }).click();
	await expect(page.getByRole('list', { name: c.list }).getByText(line)).toHaveCount(0);
}

for (const c of CASES) {
	test(`the drawer asks the sex only when the relationship does not say it, and records which condition, in ${c.lang}`, async ({ page }) => {
		const errors: string[] = [];
		page.on('pageerror', (e) => errors.push(e.message));
		await page.goto(`/family?lang=${c.lang}`);
		await page.locator('.mcard', { hasText: 'Alex Rivera' }).click();
		await page.getByRole('button', { name: c.add, exact: true }).click();
		const form = page.locator('form.drawer');
		const rel = form.getByLabel(c.rel);
		const sex = form.getByLabel(c.sex);
		// a new relative starts as a father: the relationship says the sex, so nothing asks it
		await expect(rel).toHaveValue('FTH');
		await expect(sex).toHaveCount(0);
		// a sibling can be either: the question shows; a sister says it again; back to sibling, unanswered
		await rel.selectOption('SIB');
		await expect(sex).toHaveValue('');
		await sex.selectOption('female');
		await rel.selectOption('SIS');
		await expect(sex).toHaveCount(0);
		await rel.selectOption('SIB');
		await expect(sex).toHaveValue('');

		// a cousin with a cancer at another site: the detail box is optional until the kind needs it
		await rel.selectOption('PCOUSN');
		await sex.selectOption('female');
		await form.getByRole('button', { name: c.condAdd }).click();
		const detail = form.locator('.cond input.detail');
		await expect(detail).toHaveAttribute('placeholder', c.optional);
		expect(await detail.evaluate((e: HTMLInputElement) => e.required)).toBe(false);
		await form.locator('.cond select').selectOption('cancer_other');
		await expect(detail).toHaveAttribute('placeholder', c.cancer);
		expect(await detail.evaluate((e: HTMLInputElement) => e.required)).toBe(true);
		// at desktop widths the onset, approximate and remove controls wrap as one: the ✕ never sits alone
		// on a line of its own, just above the next row
		for (const width of [1280, 1440]) {
			await page.setViewportSize({ width, height: 900 });
			// each control's vertical middle, read in one frame (a resize may scroll the page between reads):
			// controls on one line share it
			const [onset, approx, remove] = await form
				.locator('.cond')
				.first()
				.evaluate((row) =>
					['label.inline', 'label.check', 'button'].map((sel) => {
						const b = row.querySelector(sel)!.getBoundingClientRect();
						return b.top + b.height / 2;
					})
				);
			expect(Math.abs(remove - approx), `${width}px ✕ beside approximate`).toBeLessThan(6);
			expect(Math.abs(approx - onset), `${width}px approximate beside onset`).toBeLessThan(6);
		}
		await page.setViewportSize({ width: 1280, height: 720 });
		// the browser holds the form until the detail is there
		let sent = 0;
		const count = (r: { method(): string; url(): string }) => {
			if (r.method() === 'POST' && r.url().endsWith('/api/profiles/alex/family')) sent++;
		};
		page.on('request', count);
		await form.getByRole('button', { name: c.save, exact: true }).click();
		expect(await detail.evaluate((e: HTMLInputElement) => e.validity.valueMissing)).toBe(true);
		// a detail that only repeats the condition's name says nothing: the form says so and sends nothing
		await detail.fill(c.nameOnly);
		await form.getByRole('button', { name: c.save, exact: true }).click();
		await expect(form.getByRole('alert')).toHaveText(c.nameOnlyError);
		await expect(detail).toBeFocused();
		expect(sent).toBe(0);
		page.off('request', count);
		await detail.fill(c.lung);
		const cousin = nextAdd(page);
		await form.getByRole('button', { name: c.save, exact: true }).click();
		const body = await cousin;
		expect(body.relationship).toBe('PCOUSN');
		expect(body.sex_at_birth).toBe('female');
		expect(body.conditions).toEqual([expect.objectContaining({ kind: 'cancer_other', text: c.lung })]);
		await expect(page.getByRole('list', { name: c.list }).getByText(c.cousin, { exact: true })).toBeVisible();

		// a paternal grandfather with a known gene variant: sent as male, never asked
		await page.getByRole('button', { name: c.add, exact: true }).click();
		await rel.selectOption('PGRFTH');
		await expect(sex).toHaveCount(0);
		await form.getByRole('button', { name: c.condAdd }).click();
		await form.locator('.cond select').selectOption('hereditary_variant');
		await expect(detail).toHaveAttribute('placeholder', c.gene);
		await detail.fill('BRCA2');
		const grandfather = nextAdd(page);
		await form.getByRole('button', { name: c.save, exact: true }).click();
		const gb = await grandfather;
		expect(gb.sex_at_birth).toBe('male');
		expect(gb.conditions).toEqual([expect.objectContaining({ kind: 'hereditary_variant', text: 'BRCA2' })]);
		await expect(page.getByRole('list', { name: c.list }).getByText(c.grandfather, { exact: true })).toBeVisible();
		// the pattern the variant makes names the gene beside the relative
		await expect(page.locator('#fam-pat-h').locator('..').getByText(c.pattern, { exact: true })).toBeVisible();

		await removeRelative(page, c, c.cousin);
		await removeRelative(page, c, c.grandfather);
		expect(errors).toEqual([]);
	});
}


test('the parent selector disables while Save is pending and retries finish an interrupted edge deletion', async ({ page }) => {
	const c = CASES[0];
	await page.goto('/family?lang=en');
	await page.locator('.mcard', { hasText: 'Alex Rivera' }).click();

	// Add a synthetic parent linked to Alex.
	await page.getByRole('button', { name: c.add, exact: true }).click();
	const form = page.locator('form.drawer');
	await form.getByLabel(c.rel).selectOption('PRN');
	await form.getByLabel(c.sex).selectOption('male');
	const parentSel = form.getByLabel('→ this profile');
	await parentSel.selectOption('__self__');
	await form.getByRole('button', { name: c.save, exact: true }).click();
	await expect(form).toHaveCount(0);

	// Reopen the relative and clear the parent link; delay the member PUT and fail the first edge DELETE.
	await page.getByRole('list', { name: c.list }).getByRole('button', { name: /^Parent/ }).first().click();
	await expect(parentSel).toHaveValue('__self__');
	await parentSel.selectOption('');

	let putCount = 0;
	let releasePut!: () => void;
	const putGate = new Promise<void>((r) => { releasePut = r; });
	await page.route('**/api/profiles/alex/family/*', async (route) => {
		if (route.request().method() === 'PUT' && !route.request().url().includes('/edges/')) {
			putCount++;
			await putGate;
		}
		await route.continue();
	});
	let deleteAttempts = 0;
	await page.route('**/api/profiles/alex/family/edges/*', async (route) => {
		if (route.request().method() === 'DELETE') {
			deleteAttempts++;
			if (deleteAttempts === 1) {
				await route.fulfill({ status: 500, contentType: 'application/json', body: JSON.stringify({ error: 'boom', message: 'transient delete failure' }) });
				return;
			}
		}
		await route.continue();
	});

	await form.getByRole('button', { name: c.save, exact: true }).click();
	// While Save is pending, the entire form (member fields and parent selector) must be disabled.
	const nameInput = form.getByLabel('Name (optional)');
	await expect(parentSel).toBeDisabled();
	await expect(nameInput).toBeDisabled();
	await expect(form.getByLabel(c.rel)).toBeDisabled();
	await expect(form.getByLabel(c.sex)).toBeDisabled();
	await expect(page.getByRole('button', { name: c.add, exact: true })).toBeDisabled();
	await expect(page.getByRole('list', { name: c.list }).getByRole('button', { name: /^Parent/ }).first()).toBeDisabled();
	releasePut();

	// First DELETE fails: drawer stays open with error alert and fields re-enabled.
	await expect(form.getByRole('alert')).toBeVisible();
	await expect(parentSel).toBeEnabled();
	await expect(nameInput).toBeEnabled();
	await expect(form.getByLabel(c.rel)).toBeEnabled();
	expect(putCount).toBe(1);
	expect(deleteAttempts).toBe(1);

	// Retry Save: must NOT resubmit member PUT, must retry DELETE, and close cleanly.
	// Wait for the post-close listFamily reload so cleanup clicks the successor member ID, not the superseded one.
	const familyRefreshed = page.waitForResponse(
		(r) => deleteAttempts >= 2 && r.request().method() === 'GET' && /\/api\/profiles\/alex\/family$/.test(r.url()) && r.ok()
	);
	await form.getByRole('button', { name: c.save, exact: true }).click();
	await expect(form).toHaveCount(0);
	await familyRefreshed;
	expect(putCount).toBe(1);
	expect(deleteAttempts).toBe(2);

	await page.unrouteAll({ behavior: 'ignoreErrors' });
	// Clean up the synthetic parent.
	await page.getByRole('list', { name: c.list }).getByRole('button', { name: /^Parent/ }).first().click();
	await form.getByRole('button', { name: c.remove }).click();
	await form.getByRole('button', { name: c.removeOk, exact: true }).click();
	await expect(form).toHaveCount(0);
});

test('callers without read:sensitive do not get the parent-link control and can still save members', async ({ page }) => {
	const c = CASES[0];
	let edgeWrites = 0;
	await page.route('**/api/me', async (route) => {
		const res = await route.fetch();
		const data = await res.json();
		for (const p of data.profiles ?? []) {
			if (p.slug === 'alex') {
				p.role = 'caregiver';
				p.scopes = (p.scopes ?? []).filter((s: string) => s !== 'read:sensitive');
			}
		}
		await route.fulfill({ response: res, json: data });
	});
	await page.route('**/api/profiles/alex/family/edges**', async (route) => {
		if (route.request().method() !== 'GET') edgeWrites++;
		await route.continue();
	});

	await page.goto('/family?lang=en');
	await page.locator('.mcard', { hasText: 'Alex Rivera' }).click();
	await page.getByRole('button', { name: c.add, exact: true }).click();
	const form = page.locator('form.drawer');
	await expect(form.getByLabel('→ this profile')).toHaveCount(0);

	await form.getByLabel(c.rel).selectOption('PRN');
	await form.getByLabel(c.sex).selectOption('female');
	await form.getByLabel('Name (optional)').fill('NoSensTest');
	await form.getByRole('button', { name: c.save, exact: true }).click();
	await expect(form).toHaveCount(0);
	expect(edgeWrites).toBe(0);

	await page.unrouteAll({ behavior: 'ignoreErrors' });
	await page.getByLabel('Hide names').uncheck();
	await page.getByRole('list', { name: c.list }).getByRole('button', { name: /NoSensTest/ }).first().click();
	await form.getByRole('button', { name: c.remove }).click();
	await form.getByRole('button', { name: c.removeOk, exact: true }).click();
	await expect(form).toHaveCount(0);
});

test('a relative with multiple parent links can add a second link and clear a chosen link without touching the first', async ({ page }) => {
	const c = CASES[0];
	await page.goto('/family?lang=en');
	await page.locator('.mcard', { hasText: 'Alex Rivera' }).click();
	await page.getByLabel('Hide names').uncheck();

	const form = page.locator('form.drawer');
	// Add a synthetic child target and a synthetic parent linked to Alex.
	await page.getByRole('button', { name: c.add, exact: true }).click();
	await form.getByLabel(c.rel).selectOption('SIB');
	await form.getByLabel(c.sex).selectOption('female');
	await form.getByLabel('Name (optional)').fill('MultiLinkChild');
	await form.getByRole('button', { name: c.save, exact: true }).click();
	await expect(form).toHaveCount(0);

	await page.getByRole('button', { name: c.add, exact: true }).click();
	await form.getByLabel(c.rel).selectOption('PRN');
	await form.getByLabel(c.sex).selectOption('male');
	await form.getByLabel('Name (optional)').fill('MultiLinkParent');
	const targetSel = form.getByLabel('→ this profile');
	await targetSel.selectOption('__self__');
	await form.getByRole('button', { name: c.save, exact: true }).click();
	await expect(form).toHaveCount(0);

	// Reopen MultiLinkParent: single-link case stays simple (no link selector) and offers '+' to add a second link.
	await page.getByRole('list', { name: c.list }).getByRole('button', { name: /MultiLinkParent/ }).first().click();
	await expect(form.getByRole('combobox', { name: 'Parent link', exact: true })).toHaveCount(0);
	await expect(targetSel).toHaveValue('__self__');
	await form.getByRole('button', { name: 'Add parent link', exact: true }).click();
	await expect(form.getByRole('combobox', { name: 'Parent link', exact: true })).toBeVisible();
	await expect(form.getByRole('combobox', { name: 'Parent link', exact: true })).toHaveValue('');
	await targetSel.selectOption({ label: 'Sibling · MultiLinkChild' });
	const afterSecondLink = page.waitForResponse(
		(r) => r.request().method() === 'GET' && /\/api\/profiles\/alex\/family$/.test(r.url()) && r.ok()
	);
	await form.getByRole('button', { name: c.save, exact: true }).click();
	await expect(form).toHaveCount(0);
	await afterSecondLink;

	// Reopen MultiLinkParent: both links are listed; pick the MultiLinkChild link and clear it.
	await page.getByRole('list', { name: c.list }).getByRole('button', { name: /MultiLinkParent/ }).first().click();
	const linkPicker = form.getByRole('combobox', { name: 'Parent link', exact: true });
	await expect(linkPicker).toBeVisible();
	await linkPicker.selectOption({ label: '→ Sibling · MultiLinkChild' });
	await targetSel.selectOption('');
	const afterClearSecond = page.waitForResponse(
		(r) => r.request().method() === 'GET' && /\/api\/profiles\/alex\/family$/.test(r.url()) && r.ok()
	);
	await form.getByRole('button', { name: c.save, exact: true }).click();
	await expect(form).toHaveCount(0);
	await afterClearSecond;

	// Reopen MultiLinkParent: back to the single-link view, with the first link (Alex) still intact.
	await page.getByRole('list', { name: c.list }).getByRole('button', { name: /MultiLinkParent/ }).first().click();
	await expect(form.getByRole('combobox', { name: 'Parent link', exact: true })).toHaveCount(0);
	await expect(targetSel).toHaveValue('__self__');

	// Clean up both synthetic relatives.
	await form.getByRole('button', { name: c.remove }).click();
	await form.getByRole('button', { name: c.removeOk, exact: true }).click();
	await expect(form).toHaveCount(0);

	await page.getByRole('list', { name: c.list }).getByRole('button', { name: /MultiLinkChild/ }).first().click();
	await form.getByRole('button', { name: c.remove }).click();
	await form.getByRole('button', { name: c.removeOk, exact: true }).click();
	await expect(form).toHaveCount(0);
});

test('after two saves whose link change failed, picking another parent link still saves', async ({ page }) => {
	const c = CASES[0];
	const url = '/api/profiles/alex/family';
	const add = async (data: object) => {
		const res = await page.request.post(url, { data });
		expect(res.ok()).toBe(true);
		return (await res.json()).id as string;
	};
	const child = await add({ relationship: 'SIB', sex_at_birth: 'female', display_name: 'FailedLinkChild' });
	const parent = await add({ relationship: 'PRN', sex_at_birth: 'male', display_name: 'FailedLinkParent' });
	for (const to_id of [null, child]) {
		const res = await page.request.post(`${url}/edges`, { data: { from_id: parent, to_id, relationship: 'parent_of' } });
		expect(res.ok()).toBe(true);
	}
	try {
		await page.goto('/family?lang=en');
		await page.locator('.mcard', { hasText: 'Alex Rivera' }).click();
		await page.getByLabel('Hide names').uncheck();
		const form = page.locator('form.drawer');
		const relatives = page.getByRole('list', { name: c.list });
		await relatives.getByRole('button', { name: /FailedLinkParent/ }).first().click();
		const linkPicker = form.getByRole('combobox', { name: 'Parent link', exact: true });
		const targetSel = form.getByLabel('→ this profile');
		const nameInput = form.getByLabel('Name (optional)');

		// The first two link deletions fail; each save still stores the relative, which gives its links new ids.
		let deleteAttempts = 0;
		await page.route('**/api/profiles/alex/family/edges/*', async (route) => {
			if (route.request().method() === 'DELETE' && ++deleteAttempts <= 2) {
				await route.fulfill({ status: 500, contentType: 'application/json', body: JSON.stringify({ error: 'boom', message: 'synthetic link failure' }) });
				return;
			}
			await route.continue();
		});
		await linkPicker.selectOption({ label: '→ Alex Rivera' });
		await targetSel.selectOption('');
		for (const name of ['FailedLinkParent one', 'FailedLinkParent two']) {
			await nameInput.fill(name);
			const failed = page.waitForResponse((r) => r.request().method() === 'DELETE' && r.status() === 500);
			await form.getByRole('button', { name: c.save, exact: true }).click();
			await failed;
			await expect(form.getByRole('alert')).toBeVisible();
			await expect(nameInput).toBeEnabled();
		}
		expect(deleteAttempts).toBe(2);

		// Picking the other link and clearing it resolves against the relative as it now stands.
		await linkPicker.selectOption({ label: '→ Sibling · FailedLinkChild' });
		await targetSel.selectOption('');
		const refreshed = page.waitForResponse(
			(r) => r.request().method() === 'GET' && /\/api\/profiles\/alex\/family$/.test(r.url()) && r.ok()
		);
		await form.getByRole('button', { name: c.save, exact: true }).click();
		await expect(form).toHaveCount(0);
		await refreshed;
		expect(deleteAttempts).toBe(3);

		// The link to Alex is untouched and the link to the sibling is gone.
		await page.unrouteAll({ behavior: 'ignoreErrors' });
		await relatives.getByRole('button', { name: /FailedLinkParent two/ }).first().click();
		await expect(linkPicker).toHaveCount(0);
		await expect(targetSel).toHaveValue('__self__');
	} finally {
		await page.unrouteAll({ behavior: 'ignoreErrors' });
		const listed = await (await page.request.get(url)).json();
		for (const row of listed.items ?? []) {
			if (/^FailedLink/.test(row.display_name ?? '')) await page.request.delete(`${url}/${row.id}?reason=test`, { timeout: 5000 });
		}
	}
});

test('editing a shared relative submits the revision loaded with the relative', async ({ page }) => {
	const url = '/api/profiles/alex/family';
	const created = await page.request.post(url, {
		data: { relationship: 'GGRFTH', display_name: 'Synthetic relative', deceased: true, shared: true },
	});
	expect(created.ok()).toBe(true);
	const member = await created.json();
	expect(member.shared_revision).toEqual(expect.any(String));
	try {
		await page.goto('/family?lang=en');
		await page.locator('.mcard', { hasText: 'Alex Rivera' }).click();
		await page.getByRole('checkbox', { name: 'Hide names' }).uncheck();
		await page.getByRole('list', { name: 'Family members' }).getByRole('button', { name: /Synthetic relative/ }).click();
		const form = page.locator('form.drawer');
		await form.getByLabel('Name (optional)').fill('Corrected synthetic relative');
		const update = page.waitForResponse((response) =>
			response.url().endsWith(`${url}/${member.id}`) && response.request().method() === 'PUT'
		);
		await form.getByRole('button', { name: 'Save', exact: true }).click();
		const response = await update;
		expect(response.request().postDataJSON().shared_revision).toBe(member.shared_revision);
		expect(response.ok()).toBe(true);
		await expect(form).toHaveCount(0);
		await expect(page.getByRole('list', { name: 'Family members' }).getByRole('button', { name: /Corrected synthetic relative/ })).toBeVisible();
	} finally {
		await page.request.delete(`${url}/${member.id}`, { timeout: 5000 });
	}
});

test('a save that lost a race keeps both edits and asks only about the field both people changed', async ({ page }) => {
	const url = '/api/profiles/alex/family';
	const created = await page.request.post(url, {
		data: { relationship: 'GGRFTH', display_name: 'Synthetic relative before conflict', deceased: true, shared: true },
	});
	expect(created.ok()).toBe(true);
	const member = await created.json();
	try {
		await page.goto('/family?lang=en');
		await page.locator('.mcard', { hasText: 'Alex Rivera' }).click();
		await page.getByRole('checkbox', { name: 'Hide names' }).uncheck();
		const relatives = page.getByRole('list', { name: 'Family members' });
		await relatives.getByRole('button', { name: /Synthetic relative before conflict/ }).click();
		const form = page.locator('form.drawer');
		await form.getByLabel('Name (optional)').fill('My synthetic draft');
		// someone else renames the relative, adds a note and marks it sensitive while the drawer is open
		const concurrent = await page.request.put(`${url}/${member.id}`, {
			data: {
				relationship: 'GGRFTH', deceased: true, display_name: 'Concurrent synthetic correction',
				notes: 'Concurrent synthetic note', sensitivity: ['mental_health'], shared_revision: member.shared_revision,
			},
		});
		expect(concurrent.ok()).toBe(true);
		await form.getByRole('button', { name: 'Save', exact: true }).click();
		const clash = form.locator('section.clash');
		await expect(clash.getByRole('heading')).toHaveText('Someone else changed this relative while you were editing');
		await expect(clash.getByRole('radio', { name: 'Yours: My synthetic draft' })).toBeChecked();
		await expect(clash.getByRole('radio', { name: 'Theirs: Concurrent synthetic correction' })).not.toBeChecked();
		await expect(clash).toContainText('They also changed: Notes. Those changes stay.');
		await expect(form.getByRole('button', { name: 'Save', exact: true })).toBeDisabled();
		const saved = page.waitForResponse((r) => r.url().endsWith(`${url}/${member.id}`) && r.request().method() === 'PUT');
		await clash.getByRole('button', { name: 'Save with these choices' }).click();
		expect((await saved).ok()).toBe(true);
		await expect(form).toHaveCount(0);
		await expect(relatives.getByRole('button', { name: /My synthetic draft/ })).toBeVisible();
		const listed = await (await page.request.get(url)).json();
		const row = listed.items.find((m: { id: string }) => m.id === member.id);
		expect([row.display_name, row.notes]).toEqual(['My synthetic draft', 'Concurrent synthetic note']);
		// a label the form never shows is never turned back by the merge
		expect(row.sensitivity).toEqual(['mental_health']);
	} finally {
		await page.request.delete(`${url}/${member.id}`, { timeout: 5000 });
	}
});

test('a full date can be cut back to its year: choosing no month empties the day', async ({ page }) => {
	const url = '/api/profiles/alex/family';
	const created = await page.request.post(url, {
		data: { relationship: 'GGRFTH', display_name: 'Synthetic dated relative', deceased: true, shared: true, born_date: '1879-03-02' },
	});
	expect(created.ok()).toBe(true);
	const member = await created.json();
	try {
		await page.goto('/family?lang=en');
		await page.locator('.mcard', { hasText: 'Alex Rivera' }).click();
		await page.getByRole('checkbox', { name: 'Hide names' }).uncheck();
		await page.getByRole('list', { name: 'Family members' }).getByRole('button', { name: /Synthetic dated relative/ }).click();
		const form = page.locator('form.drawer');
		const day = form.getByRole('spinbutton', { name: 'Day of birth' });
		await expect(day).toHaveValue('2');
		await form.getByRole('combobox', { name: 'Month of birth' }).selectOption({ label: 'Not known' });
		await expect(day).toBeDisabled();
		await expect(day).toHaveValue('');
		const saved = page.waitForResponse((r) => r.url().endsWith(`${url}/${member.id}`) && r.request().method() === 'PUT');
		await form.getByRole('button', { name: 'Save', exact: true }).click();
		expect((await saved).ok()).toBe(true);
		await expect(form).toHaveCount(0);
		const listed = await (await page.request.get(url)).json();
		const row = listed.items.find((m: { id: string }) => m.id === member.id);
		expect([row.born_date, row.born_precision]).toEqual(['1879', 'year']);
	} finally {
		await page.request.delete(`${url}/${member.id}`, { timeout: 5000 });
	}
});

test('older changes of a shared relative stay on screen below the newest twenty', async ({ page }) => {
	const url = '/api/profiles/alex/family';
	const created = await page.request.post(url, {
		data: { relationship: 'GGRFTH', display_name: 'Synthetic busy relative', deceased: true, shared: true },
	});
	expect(created.ok()).toBe(true);
	let member = await created.json();
	try {
		// 21 saves after the creation: 22 change sets, one more page than the first
		for (let n = 1; n <= 21; n++) {
			const saved = await page.request.put(`${url}/${member.id}`, {
				data: { relationship: 'GGRFTH', deceased: true, display_name: 'Synthetic busy relative', notes: `Synthetic note ${n}`, shared_revision: member.shared_revision },
			});
			expect(saved.ok()).toBe(true);
			member = await saved.json();
		}
		await page.goto('/family?lang=en');
		await page.locator('.mcard', { hasText: 'Alex Rivera' }).click();
		await page.getByRole('checkbox', { name: 'Hide names' }).uncheck();
		await page.getByRole('list', { name: 'Family members' }).getByRole('button', { name: /Synthetic busy relative/ }).click();
		const panel = page.getByRole('region', { name: 'Shared with the household' });
		const entries = panel.locator('ol.hist > li');
		await expect(entries).toHaveCount(20);
		await panel.getByRole('button', { name: 'Show older changes' }).click();
		await expect(entries).toHaveCount(22);
		await expect(panel.getByRole('button', { name: 'Show older changes' })).toHaveCount(0);
		// still there a moment later: nothing reloads the panel behind the person's back
		await page.waitForTimeout(500);
		await expect(entries).toHaveCount(22);
	} finally {
		await page.request.delete(`${url}/${member.id}`, { timeout: 5000 });
	}
});

test('a shared relative shows who may edit and where its facts come from, and takes a claim by mouse at phone width', async ({ page }) => {
	const url = '/api/profiles/alex/family';
	const created = await page.request.post(url, {
		data: { relationship: 'GGRFTH', display_name: 'Synthetic claim relative', deceased: true, shared: true, born_date: '1879-03' },
	});
	expect(created.ok()).toBe(true);
	const member = await created.json();
	try {
		await page.setViewportSize({ width: 390, height: 844 });
		await page.goto('/family?lang=en');
		await page.locator('.mcard', { hasText: 'Alex Rivera' }).click();
		await page.getByRole('checkbox', { name: 'Hide names' }).uncheck();
		await page.getByRole('list', { name: 'Family members' }).getByRole('button', { name: /Synthetic claim relative/ }).click();
		const panel = page.getByRole('region', { name: 'Shared with the household' });
		await expect(panel.getByRole('heading', { name: 'Who may edit' })).toBeVisible();
		const born = panel.locator('ul.facts > li', { hasText: 'March 1879' });
		await expect(born).toContainText('March 1879 · month and year only');
		await expect(born).toContainText('entered by a person');
		await born.getByRole('button', { name: 'Say how this fact stands' }).click();
		await born.getByLabel('This fact is').selectOption({ label: 'Disputed (someone doubts it)' });
		await born.getByLabel('Note (optional)').fill('A synthetic letter gives 1880.');
		await born.getByRole('button', { name: 'Add', exact: true }).click();
		await expect(born).toContainText('Disputed: A synthetic letter gives 1880.');
		// nothing in the panel is wider than a phone
		const box = await panel.boundingBox();
		expect(box && box.x + box.width).toBeLessThanOrEqual(390);
	} finally {
		await page.request.delete(`${url}/${member.id}`, { timeout: 5000 });
	}
});

// The language picker reads the registry (src/lib/i18n/langs.ts): one button that names the current
// language and opens a menu with every language under its own name. The page switches as a whole and
// the choice survives a reload. A new language adds one row here.
import { expect, test } from '@playwright/test';

const LANGS = [
	{ code: 'es', label: 'ES', name: 'Español', group: 'Idioma', household: 'Hogar' },
	{ code: 'en', label: 'EN', name: 'English', group: 'Language', household: 'Household' },
	{ code: 'de', label: 'DE', name: 'Deutsch', group: 'Sprache', household: 'Haushalt' },
	{ code: 'fr', label: 'FR', name: 'Français', group: 'Langue', household: 'Foyer' },
	{ code: 'ca', label: 'CA', name: 'Català', group: 'Idioma', household: 'Llar' },
	{ code: 'it', label: 'IT', name: 'Italiano', group: 'Lingua', household: 'Nucleo familiare' },
	{ code: 'pt', label: 'PT', name: 'Português', group: 'Idioma', household: 'Agregado familiar' }
];

test('the picker names the current language and its menu switches the page to each language', async ({ page }) => {
	const errors: string[] = [];
	page.on('pageerror', (e) => errors.push(e.message));
	await page.goto(`/?lang=${LANGS[0].code}`);
	const btn = page.locator('header .lpick > button');
	for (const l of LANGS) {
		await expect(btn).toHaveAttribute('aria-haspopup', 'menu');
		await expect(btn).toHaveAttribute('aria-expanded', 'false');
		await expect(btn).toHaveText(l.label);
		await expect(btn).toHaveAccessibleName(`${l.group}: ${l.name}`);
		await btn.click();
		const menu = page.getByRole('menu');
		await expect(btn).toHaveAttribute('aria-expanded', 'true');
		// every registry language once, under its own name; the current one is the checked one
		await expect(menu.getByRole('menuitemradio')).toHaveText(LANGS.map((x) => x.name));
		for (const x of LANGS) {
			await expect(menu.getByRole('menuitemradio', { name: x.name, exact: true })).toHaveAttribute('aria-checked', String(x.code === l.code));
		}
		const next = LANGS[(LANGS.findIndex((x) => x.code === l.code) + 1) % LANGS.length];
		await menu.getByRole('menuitemradio', { name: next.name, exact: true }).click();
		await expect(btn).toHaveAttribute('aria-expanded', 'false');
		await expect(page.locator('html')).toHaveAttribute('lang', next.code);
		await expect(btn).toHaveAccessibleName(`${next.group}: ${next.name}`);
		await expect(page.locator('.side .plabel').first()).toHaveText(next.household);
		// The choice is saved: a reload without ?lang keeps it.
		await page.goto('/');
		await expect(page.locator('html')).toHaveAttribute('lang', next.code);
	}
	expect(errors).toEqual([]);
});

test('the picker works from the keyboard: arrows open and move, Enter picks, Escape returns to the button', async ({ page }) => {
	await page.goto('/?lang=en');
	const btn = page.locator('header .lpick > button');
	await btn.focus();
	// Enter opens the menu with the focus on the current language
	await page.keyboard.press('Enter');
	const menu = page.getByRole('menu');
	await expect(menu).toBeVisible();
	await expect(menu.getByRole('menuitemradio', { name: 'English', exact: true })).toBeFocused();
	// the arrows move, wrapping around; Home and End jump
	await page.keyboard.press('ArrowDown');
	await expect(menu.getByRole('menuitemradio', { name: 'Deutsch', exact: true })).toBeFocused();
	await page.keyboard.press('ArrowUp');
	await page.keyboard.press('ArrowUp');
	await expect(menu.getByRole('menuitemradio', { name: 'Español', exact: true })).toBeFocused();
	await page.keyboard.press('ArrowUp');
	await expect(menu.getByRole('menuitemradio', { name: 'Português', exact: true })).toBeFocused();
	await page.keyboard.press('Home');
	await expect(menu.getByRole('menuitemradio', { name: 'Español', exact: true })).toBeFocused();
	await page.keyboard.press('End');
	await expect(menu.getByRole('menuitemradio', { name: 'Português', exact: true })).toBeFocused();
	// Escape closes and the focus returns to the button, with nothing picked
	await page.keyboard.press('Escape');
	await expect(menu).toHaveCount(0);
	await expect(btn).toBeFocused();
	await expect(btn).toHaveText('EN');
	// ArrowDown opens on the first language, Enter picks it, and the focus returns to the button
	await page.keyboard.press('ArrowDown');
	await expect(menu.getByRole('menuitemradio', { name: 'Español', exact: true })).toBeFocused();
	await page.keyboard.press('Enter');
	await expect(page.locator('html')).toHaveAttribute('lang', 'es');
	await expect(btn).toBeFocused();
	await expect(btn).toHaveText('ES');
	// a click outside an open menu closes it
	await btn.click();
	await expect(menu).toBeVisible();
	await page.mouse.click(5, 5);
	await expect(menu).toHaveCount(0);
});

// The sign-in page (and the enroll page, the same card) carries the same picker.
test('the sign-in page has the same picker, and it switches the page', async ({ page }) => {
	await page.route('**/api/auth/state', (route) =>
		route.fulfill({ json: { setup_needed: false, passkeys_possible: true, password_allowed: false, oidc: { enabled: false, label: null }, user: null, auth_kind: null } })
	);
	await page.goto('/login?lang=es');
	const btn = page.locator('.login .lpick > button');
	await expect(btn).toHaveText('ES');
	await btn.click();
	const menu = page.getByRole('menu');
	await expect(menu.getByRole('menuitemradio')).toHaveText(LANGS.map((x) => x.name));
	await menu.getByRole('menuitemradio', { name: 'English', exact: true }).click();
	await expect(page.locator('html')).toHaveAttribute('lang', 'en');
	await expect(btn).toHaveText('EN');
});

// The language choices that reach the server send registry codes: the family invite (the new login's
// locale), the summary sheet, the next-draw sheet, a new share link and the gap letter. Each offers every language once, by code, named in itself.
test('the family invite offers every registry language by its code', async ({ page }) => {
	await page.goto('/family?lang=en');
	await page.locator('.ph .right .btn.pri').click();
	const invite = page.locator('form[aria-labelledby=fm-inv-h] select').first();
	await expect(invite).toBeVisible();
	const options = await invite.evaluate((s: HTMLSelectElement) => [...s.options].map((o) => [o.value, o.text.trim()]));
	expect(options).toEqual(LANGS.map((l) => [l.code, l.name]));
});

test('the summary sheet offers every registry language by its code', async ({ page }) => {
	const want = LANGS.map((l) => [l.code, l.name]);
	await page.goto('/summary?lang=en');
	const radios = page.locator('input[type=radio][name=lang]');
	await expect(radios).toHaveCount(LANGS.length);
	const values = await radios.evaluateAll((rs) => rs.map((r) => [(r as HTMLInputElement).value, r.parentElement?.textContent?.trim() ?? '']));
	expect(values).toEqual(want);
});

test('the next-draw sheet offers every registry language by its code', async ({ page }) => {
	await page.goto('/due/next-draw?lang=en');
	const radios = page.locator('input[type=radio][name=nd-lang]');
	await expect(radios).toHaveCount(LANGS.length);
	const values = await radios.evaluateAll((rs) => rs.map((r) => [(r as HTMLInputElement).value, r.parentElement?.textContent?.trim() ?? '']));
	expect(values).toEqual(LANGS.map((l) => [l.code, l.name]));
	// the sheet starts in the screen's language
	await expect(radios.and(page.locator(':checked'))).toHaveValue('en');
});

test('a new share link offers every registry language by its code', async ({ page }) => {
	await page.goto('/links?lang=es');
	const select = page.getByLabel('Idioma del resumen');
	await expect(select).toBeVisible();
	const options = await select.evaluate((s: HTMLSelectElement) => [...s.options].map((o) => [o.value, o.text.trim()]));
	expect(options).toEqual(LANGS.map((l) => [l.code, l.name]));
	await expect(select).toHaveValue('es');
});

test('the gap letter offers every registry language by its code', async ({ page }) => {
	await page.goto('/timeline?lang=en');
	const letter = page.locator('.letter').first();
	await expect(letter).toBeVisible();
	const chips = await letter
		.locator('a.chip')
		.evaluateAll((as) => as.map((a) => [new URL((a as HTMLAnchorElement).href).searchParams.get('lang'), a.textContent?.trim() ?? '', a.getAttribute('lang')]));
	expect(chips).toEqual(LANGS.map((l) => [l.code, l.name, l.code]));
});

// Longer words must not push text out of its card: the glance card header, the biomarker list, the
// buttons of a due item and the header picker, in every language, on a desktop and on a phone. On the
// phone the open menu stays inside the viewport. A tablet keeps a search field wide enough to type in.
const DESKTOP = { width: 1440, height: 900 };
const TABLETS = [
	{ width: 768, height: 1024 },
	{ width: 1024, height: 768 }
];
const PHONE = { width: 390, height: 844 };

for (const l of LANGS) {
	test(`nothing runs out of its card in ${l.code}`, async ({ page }) => {
		const out: string[] = [];
		await page.setViewportSize(DESKTOP);
		await page.goto(`/?lang=${l.code}`);
		await expect(page.locator('.sc').first()).toBeVisible();
		out.push(
			...(await page.locator('.sc').evaluateAll((cards) =>
				cards.flatMap((c) => {
					const edge = c.getBoundingClientRect().right;
					return [...c.querySelectorAll('.hd > *')]
						.filter((e) => e.getBoundingClientRect().right > edge + 0.5)
						.map((e) => `glance: "${e.textContent?.trim()}" ends at ${Math.round(e.getBoundingClientRect().right)} > card ${Math.round(edge)}`);
				})
			))
		);
		await page.goto(`/biomarkers?lang=${l.code}`);
		const list = page.locator('.tscroll:has(table.bml)');
		await expect(list).toBeVisible();
		const { scroll, client } = await list.evaluate((e) => ({ scroll: e.scrollWidth, client: e.clientWidth }));
		if (scroll > client + 1) out.push(`biomarkers: the list is ${scroll} px wide in a ${client} px card`);
		// the picker once left the search 4 px wide on an iPad held upright
		for (const vp of TABLETS) {
			await page.setViewportSize(vp);
			const w = await page.locator('header.top .search input').evaluate((e) => Math.round(e.getBoundingClientRect().width));
			if (w < 120) out.push(`tablet ${vp.width}: the search is ${w} px wide`);
		}

		await page.setViewportSize(PHONE);
		await page.goto(`/due?lang=${l.code}`);
		await expect(page.locator('.duerow').first()).toBeVisible();
		out.push(
			...(await page.locator('.duerow').evaluateAll((rows) =>
				rows.flatMap((r) => {
					const card = r.closest('.card') ?? r;
					const edge = card.getBoundingClientRect().right;
					return [...r.querySelectorAll('button')]
						.filter((b) => b.getBoundingClientRect().right > edge + 0.5)
						.map((b) => `due: "${b.textContent?.trim()}" ends at ${Math.round(b.getBoundingClientRect().right)} > card ${Math.round(edge)}`);
				})
			))
		);
		// the picker: the review count and the avatar stay on its row
		const head = await page.locator('header.top').evaluate((h) => {
			const b = h.querySelector('.lpick > button')!.getBoundingClientRect();
			const mid = (e: Element | null) => {
				const r = e?.getBoundingClientRect();
				return r && Math.round(r.top + r.height / 2);
			};
			return { top: Math.round(b.top), bottom: Math.round(b.bottom), review: mid(h.querySelector('a.iconbtn')), av: mid(h.querySelector('.av')) };
		});
		if (head.review === undefined || head.review < head.top || head.review > head.bottom) out.push(`picker: the review count is not on its row (${head.review} outside ${head.top}-${head.bottom})`);
		if (head.av !== undefined && (head.av < head.top || head.av > head.bottom)) out.push(`picker: the avatar is not on its row (${head.av} outside ${head.top}-${head.bottom})`);
		// the open menu stays whole inside the viewport, every option inside the menu
		await page.locator('header.top .lpick > button').click();
		const menuBox = await page.getByRole('menu').evaluate((m) => {
			const r = m.getBoundingClientRect();
			const spill = [...m.querySelectorAll('[role=menuitemradio]')].filter((o) => {
				const b = o.getBoundingClientRect();
				return b.left < r.left - 0.5 || b.right > r.right + 0.5;
			});
			return { left: r.left, right: r.right, top: r.top, bottom: r.bottom, spill: spill.map((o) => o.textContent?.trim()) };
		});
		if (menuBox.left < -0.5 || menuBox.right > PHONE.width + 0.5 || menuBox.top < -0.5 || menuBox.bottom > PHONE.height + 0.5)
			out.push(`picker: the open menu leaves the viewport (${Math.round(menuBox.left)}-${Math.round(menuBox.right)} x ${Math.round(menuBox.top)}-${Math.round(menuBox.bottom)})`);
		if (menuBox.spill.length) out.push(`picker: options spill out of the menu: ${menuBox.spill.join(', ')}`);
		expect(out).toEqual([]);
	});
}

// A notice puts the bell in the header too. Beside the picker and the bell, the search once shrank to
// 6 px at 1051 to 1100 px.
const NOTICES = {
	items: [
		{
			id: '00000000-0000-4000-8000-000000000001',
			kind: 'break_glass.request',
			profile: { id: '00000000-0000-4000-8000-000000000002', slug: 'alex', display_name: 'Alex Rivera' },
			request_id: '00000000-0000-4000-8000-000000000003',
			actor: { user_id: '00000000-0000-4000-8000-000000000004', display_name: 'Sam Fixture' },
			contact: { user_id: '00000000-0000-4000-8000-000000000004', display_name: 'Sam Fixture' },
			created_at: '2026-11-26T09:00:00Z',
			read_at: null
		}
	],
	uses: [],
	ice: [],
	unread: 1
};

for (const l of LANGS) {
	test(`with the bell shown, the header search stays wide enough to type in, in ${l.code}`, async ({ page }) => {
		await page.route('**/api/notifications', (route) => route.fulfill({ json: NOTICES }));
		await page.setViewportSize({ width: 1080, height: 900 });
		await page.goto(`/?lang=${l.code}`);
		await expect(page.locator('header.top .nt .iconbtn')).toBeVisible();
		const out: string[] = [];
		for (const width of [1051, 1080, 1100]) {
			await page.setViewportSize({ width, height: 900 });
			const w = await page.locator('header.top .search input').evaluate((e) => Math.round(e.getBoundingClientRect().width));
			if (w < 120) out.push(`${width} px with the bell: the search is ${w} px wide`);
		}
		expect(out).toEqual([]);
	});
}

// On a tablet with the bell shown, the review count, the bell and the avatar share the picker's row in
// every language. The avatar once wrapped to a row of its own at 768 px in de, fr and it.
for (const l of LANGS) {
	test(`with the bell shown, the avatar stays on the picker row on a tablet, in ${l.code}`, async ({ page }) => {
		await page.route('**/api/notifications', (route) => route.fulfill({ json: NOTICES }));
		await page.setViewportSize({ width: 768, height: 1024 });
		await page.goto(`/?lang=${l.code}`);
		await expect(page.locator('header.top .nt .iconbtn')).toBeVisible();
		await expect(page.locator('header.top .av')).toBeVisible();
		const out: string[] = [];
		for (const width of [761, 768, 820, 900, 1024, 1100]) {
			await page.setViewportSize({ width, height: 1024 });
			const head = await page.locator('header.top').evaluate((h) => {
				const box = (s: string) => h.querySelector(s)!.getBoundingClientRect();
				const row = box('.lpick > button');
				const mid = (s: string) => Math.round(box(s).top + box(s).height / 2);
				return { top: Math.round(row.top), bottom: Math.round(row.bottom), review: mid('a.iconbtn'), bell: mid('.nt .iconbtn'), av: mid('.av'), reviewH: Math.round(box('a.iconbtn').height), avW: Math.round(box('.av').width) };
			});
			for (const [what, y] of [['review count', head.review], ['bell', head.bell], ['avatar', head.av]] as const) {
				if (y < head.top || y > head.bottom) out.push(`${width} px: the ${what} is off the picker row (${y} outside ${head.top}-${head.bottom})`);
			}
			// the fix shortens a label, never a hit target
			if (head.reviewH < 34 || head.avW < 26) out.push(`${width} px: a hit target shrank (review ${head.reviewH} px high, avatar ${head.avW} px wide)`);
		}
		expect(out).toEqual([]);
	});
}

// The picker button shows its focus ring whole: keyboard focus draws the global accent outline.
test('the focus ring of the picker button is drawn whole', async ({ page }) => {
	await page.goto('/?lang=en');
	await expect(page.locator('.sc').first()).toBeVisible();
	const btn = page.locator('header .lpick > button');
	for (let i = 0; i < 100 && !(await btn.evaluate((b) => b === document.activeElement)); i++) await page.keyboard.press('Tab');
	const ring = await btn.evaluate((b) => {
		const st = getComputedStyle(b);
		const r = b.getBoundingClientRect();
		const reach = parseFloat(st.outlineWidth) + Math.max(0, parseFloat(st.outlineOffset));
		return { focusVisible: b.matches(':focus-visible'), style: st.outlineStyle, width: parseFloat(st.outlineWidth), inside: r.top >= reach && r.left >= reach };
	});
	expect(ring).toMatchObject({ focusVisible: true, style: 'solid' });
	expect(ring.width).toBeGreaterThan(0);
	expect(ring.inside).toBe(true);
});

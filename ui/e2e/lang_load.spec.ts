// One language per download (src/lib/i18n/langs.ts), against the built app: what the browser fetches,
// that no key is drawn while the strings travel, and what happens when they cannot be read.
import { expect, test, type Page } from '@playwright/test';

// household, a string that differs between all languages, whatever quotes and spaces the build writes
const own = (word: string) => new RegExp(`\\bhousehold["'\`]?\\s*:\\s*["'\`]${word}["'\`]`);
const OWN = { de: own('Haushalt'), fr: own('Foyer'), it: own('Nucleo familiare'), ca: own('Llar'), pt: own('Agregado familiar') };
type Own = keyof typeof OWN;

/** The languages of OWN in the scripts the page fetched, once for each fetch. */
function watch(page: Page) {
	const got: Own[] = [];
	const reads: Promise<void>[] = [];
	page.on('response', (r) => {
		if (!new URL(r.url()).pathname.endsWith('.js') || !r.ok()) return;
		reads.push(
			r.text().then((text) => {
				got.push(...(Object.keys(OWN) as Own[]).filter((l) => OWN[l].test(text)));
			})
		);
	});
	return async () => {
		await Promise.all(reads);
		return [...got].sort();
	};
}
const household = (page: Page) => page.locator('.side .plabel').first();

test('the first screen fetches the language it shows and no other', async ({ page }) => {
	const fetched = watch(page);
	await page.goto('/?lang=de');
	await expect(household(page)).toHaveText('Haushalt');
	await page.waitForLoadState('networkidle');
	expect(await fetched()).toEqual(['de']);
	// a pick fetches one more, once
	await page.locator('header .lpick > button').click();
	await page.getByRole('menuitemradio', { name: 'Italiano', exact: true }).click();
	await expect(household(page)).toHaveText('Nucleo familiare');
	expect(await fetched()).toEqual(['de', 'it']);
});

test('an English reader fetches none of the other languages', async ({ page }) => {
	const fetched = watch(page);
	await page.goto('/?lang=en');
	await expect(household(page)).toHaveText('Household');
	await page.waitForLoadState('networkidle');
	expect(await fetched()).toEqual([]);
});

/** The script that holds German, from a first visit. */
async function germanFile(page: Page): Promise<string> {
	let url = '';
	const reads: Promise<void>[] = [];
	const look = (r: import('@playwright/test').Response) => {
		if (new URL(r.url()).pathname.endsWith('.js') && r.ok())
			reads.push(r.text().then((s) => void (OWN.de.test(s) && (url = new URL(r.url()).pathname)), () => {}));
	};
	page.on('response', look);
	await page.goto('/?lang=de');
	await expect(household(page)).toHaveText('Haushalt');
	await Promise.all(reads);
	page.off('response', look);
	expect(url).not.toBe('');
	return url;
}

test('nothing is drawn while the strings of the first language travel', async ({ page, context }) => {
	const file = await germanFile(page);
	const slow = await context.newPage();
	let go = () => {};
	const held = new Promise<void>((r) => (go = r));
	let asked = false;
	await context.route(`**${file}`, async (route) => {
		asked = true;
		await held;
		await route.continue();
	});
	// every text the page ever shows: a key or an English word would stay in this list
	await slow.addInitScript(() => {
		const seen: string[] = ((window as unknown as { seen: string[] }).seen = []);
		new MutationObserver(() => {
			const text = document.querySelector('.side .plabel')?.textContent;
			if (text && seen.at(-1) !== text) seen.push(text);
		}).observe(document, { subtree: true, childList: true, characterData: true });
	});
	// the scripts still on their way: German alone once everything else that starts the page is there
	const open = new Set<string>();
	const path = (r: import('@playwright/test').Request) => new URL(r.url()).pathname;
	slow.on('request', (r) => r.resourceType() === 'script' && open.add(path(r)));
	slow.on('requestfinished', (r) => open.delete(path(r)));
	await slow.goto('/?lang=de', { waitUntil: 'commit' });
	await expect.poll(() => asked && [...open].join()).toBe(file);
	await slow.evaluate(() => new Promise((r) => requestAnimationFrame(() => setTimeout(r))));
	await expect(slow.locator('.side')).toHaveCount(0);
	go();
	await expect(household(slow)).toHaveText('Haushalt');
	expect(await slow.evaluate(() => (window as unknown as { seen: string[] }).seen)).toEqual(['Haushalt']);
});

test('a language that cannot be read keeps the page and says so; the start falls back to English and keeps the choice', async ({ page, context }) => {
	const file = await germanFile(page);
	await context.route(`**${file}`, (route) => route.abort());
	const other = await context.newPage();
	await other.goto('/?lang=es');
	const btn = other.locator('header .lpick > button');
	await btn.click();
	await other.getByRole('menuitemradio', { name: 'Deutsch', exact: true }).click();
	await expect(other.getByRole('alert').filter({ hasText: 'No se ha podido cargar este idioma' })).toBeVisible();
	await expect(btn).toHaveText('ES');
	// a click anywhere else closes the message, and the same pick says it again
	await other.locator('main').click({ position: { x: 2, y: 2 } });
	await expect(other.getByRole('alert').filter({ hasText: 'cargar este idioma' })).toHaveCount(0);
	await btn.click();
	await other.getByRole('menuitemradio', { name: 'Deutsch', exact: true }).click();
	await expect(other.getByRole('alert').filter({ hasText: 'cargar este idioma' })).toBeVisible();
	await expect(other.locator('html')).toHaveAttribute('lang', 'es');
	expect(await other.evaluate(() => localStorage.getItem('oh.lang'))).not.toBe('de');
	// English is in the first download, so a pick of English needs no connection
	await context.setOffline(true);
	await btn.click();
	await expect(other.getByRole('alert').filter({ hasText: 'cargar este idioma' })).toHaveCount(0);
	await other.getByRole('menuitemradio', { name: 'English', exact: true }).click();
	await expect(household(other)).toHaveText('Household');
	await context.setOffline(false);
	// the start: German was chosen before, its file does not come
	await other.evaluate(() => localStorage.setItem('oh.lang', 'de'));
	await other.goto('/');
	await expect(household(other)).toHaveText('Household');
	await expect(other.locator('html')).toHaveAttribute('lang', 'en');
	expect(await other.evaluate(() => localStorage.getItem('oh.lang'))).toBe('de');
});

test('a slow language that a later pick replaced does not take back what the page says of that pick', async ({ page, context }) => {
	const file = await germanFile(page);
	const other = await context.newPage();
	let go = () => {};
	const held = new Promise<void>((r) => (go = r));
	let asked = false;
	await context.route(`**${file}`, async (route) => {
		asked = true;
		await held;
		await route.continue();
	});
	await other.goto('/?lang=es');
	const pick = async (name: string) => {
		await other.locator('header .lpick > button').click();
		await other.getByRole('menuitemradio', { name, exact: true }).click();
	};
	const german = other.waitForResponse(`**${file}`);
	await pick('Deutsch');
	await expect.poll(() => asked).toBe(true);
	// every other language fails from here on
	await context.route('**/*.js', (route) => (route.request().url().endsWith(file) ? route.fallback() : route.abort()));
	await pick('Français');
	const said = other.getByRole('alert').filter({ hasText: 'No se ha podido cargar este idioma' });
	await expect(said).toBeVisible();
	go();
	expect((await german).ok()).toBe(true);
	// the same module, so the strings of German have reached the first pick; then the page has its turn
	await other.evaluate(`import(${JSON.stringify(file)}).then(() => new Promise((r) => requestAnimationFrame(() => setTimeout(r))))`);
	await expect(said).toBeVisible();
	await expect(other.locator('html')).toHaveAttribute('lang', 'es');
	await other.keyboard.press('Escape');
	await expect(said).toHaveCount(0);
});

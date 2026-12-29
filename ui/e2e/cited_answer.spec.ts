// MCP & access, "Compare a cited answer": a person types what an agent said beside its source id. The
// page tells a match, a mismatch, a corrected and a withdrawn record apart, says one thing for every
// source that is not available, and lets nothing but the source id leave it. Made-up values only.
import { expect, test as base, type Page, type Request } from '@playwright/test';

interface Saved {
	id: string;
	src: string;
}

async function post(page: Page, url: string, data: Record<string, unknown>, status: number) {
	const response = await page.request.post(url, { data });
	expect(response.status(), await response.text()).toBe(status);
	return response.json();
}

const test = base.extend<{ slug: string }>({
	slug: async ({ page }, use) => {
		const slug = 'cited-' + crypto.randomUUID().slice(0, 8);
		await post(page, '/api/household/profiles', { slug, display_name: 'Noa Demo', role: 'guardian', relationship: 'other' }, 201);
		await page.addInitScript((s) => localStorage.setItem('oh.profile', s), slug);
		try {
			await use(slug);
		} finally {
			const deleted = await page.request.delete('/api/profiles/' + slug, { params: { confirm: slug } });
			expect(deleted.ok(), await deleted.text()).toBe(true);
		}
	}
});

const lab = (page: Page, slug: string, value: string, extra: Record<string, unknown> = {}): Promise<Saved> =>
	post(page, `/api/profiles/${slug}/manual-observations`, { name: 'Ácido úrico', value, unit: 'mg/dL', date: '2026-03-01', ...extra }, 201);

const cardOf = (page: Page) => page.getByRole('region', { name: 'Compare a cited answer' });

async function ask(page: Page, src: string, value: string, unit = '', date = '') {
	const card = cardOf(page);
	await card.getByLabel('Source id', { exact: true }).fill(src);
	await card.getByLabel('Value', { exact: true }).fill(value);
	await card.getByLabel('Unit (if given)').fill(unit);
	await card.getByLabel('Date (if given)').fill(date);
	await card.getByRole('button', { name: 'Compare', exact: true }).click();
	return card.locator('.out');
}

test('a match, a wrong value, a wrong unit and a wrong date', async ({ page, slug }) => {
	const saved = await lab(page, slug, '5.1');
	await page.goto('/mcp-access?lang=en');
	let out = await ask(page, saved.src, '5,1', 'mg/dL', '2026-03-01');
	await expect(out).toContainText('Matches what is printed on file');
	await expect(out).toContainText('The same number, written in another way.');
	await expect(out).toContainText('No newer version has replaced this record.');
	// an edit takes the result away: it never stands beside another answer
	await cardOf(page).getByLabel('Value', { exact: true }).fill('5');
	await expect(out).toBeEmpty();

	for (const [row, value, unit, date] of [
		['Value', '5.2', 'mg/dL', '2026-03-01'],
		['Unit (if given)', '5.1', 'mmol/L', '2026-03-01'],
		['Date (if given)', '5.1', 'mg/dL', '2026-03-02']
	] as const) {
		out = await ask(page, saved.src, value, unit, date);
		await expect(out).toContainText('Does not match what is printed on file');
		await expect(out.getByRole('row').filter({ hasText: 'Different' })).toHaveCount(1);
		await expect(out.getByRole('row').filter({ has: page.getByRole('rowheader', { name: row, exact: true }) })).toContainText('Different');
	}
});

test('a corrected record shows the printed value in use now, and a withdrawn one says so', async ({ page, slug }) => {
	const first = await lab(page, slug, '5.1');
	const second = await lab(page, slug, '5.7', { corrects: first.id, reason: 'typing error' });
	await page.goto('/mcp-access?lang=en');
	let out = await ask(page, first.src, '5.1', 'mg/dL', '2026-03-01');
	await expect(out).toContainText('Matches what is printed on file');
	await expect(out).toContainText('This record was corrected.');
	await expect(out.getByRole('listitem')).toContainText('5.7 mg/dL');
	await out.getByRole('listitem').getByRole('button').click();
	await expect(page.getByRole('dialog')).toContainText(second.src);
	await page.getByRole('dialog').getByRole('button', { name: 'Close' }).click();

	await post(page, `/api/profiles/${slug}/observations/${second.id}/retract`, { reason: 'entered in error' }, 200);
	out = await ask(page, first.src, '5.1', 'mg/dL', '2026-03-01');
	await expect(out).toContainText('This record was withdrawn.');
	await expect(out.getByRole('listitem')).toHaveCount(0);
});

test('every unavailable source reads the same, and text that is no source id is not sent', async ({ page, slug }) => {
	const saved = await lab(page, slug, '5.1');
	await page.goto('/mcp-access?lang=en');
	const asked: string[] = [];
	page.on('request', (r) => {
		if (r.url().includes('/printed')) asked.push(new URL(r.url()).pathname);
	});
	const out = await ask(page, 'src_neverexisted', '5.1');
	await expect(out).toContainText('This source is not available');
	const unknown = await out.innerHTML();
	await ask(page, '5.1 mg/dL', '5.1');
	await expect(out).toContainText('This source is not available');
	expect(await out.innerHTML()).toBe(unknown);
	expect(asked).toEqual(['/api/sources/src_neverexisted/printed']);
	// control: a source that opens reads differently
	await ask(page, saved.src, '5.1');
	await expect(out).toContainText('Cannot be fully confirmed');
	await expect(out).not.toContainText('This source is not available');
});

test('the typed value, unit and date leave the page in no way', async ({ page, slug, baseURL }) => {
	const saved = await lab(page, slug, '5.1');
	const typed = ['918273.64', 'zzqq', '1987-06-05'];
	const holds = (text: string) => typed.filter((s) => text.includes(s));

	const logged: string[] = [];
	page.on('console', (m) => logged.push(m.text()));
	await page.goto('/mcp-access?lang=en');
	await page.waitForLoadState('networkidle');
	const requests: Request[] = [];
	page.on('request', (r) => requests.push(r));
	const sockets: string[] = [];
	page.on('websocket', (s) => sockets.push(s.url()));
	const address = page.url();
	const steps = await page.evaluate(() => history.length);

	const out = await ask(page, saved.src, ...(typed as [string, string, string]));
	await expect(out).toContainText('Does not match what is printed on file');
	// control: the search does find the three where they are allowed to be, on the page
	expect(holds(await out.innerText())).toEqual(typed);
	await page.waitForLoadState('networkidle');

	// one request, to the app itself, that names the source and nothing else
	expect(requests.map((r) => `${r.method()} ${r.url()}`)).toEqual([`GET ${baseURL}/api/sources/${saved.src}/printed`]);
	expect(sockets).toEqual([]);
	for (const r of requests) expect(holds(r.url() + (r.postData() ?? '') + JSON.stringify(await r.allHeaders()))).toEqual([]);

	expect(page.url()).toBe(address);
	const kept = await page.evaluate(async () => ({
		steps: history.length,
		state: JSON.stringify(history.state),
		local: JSON.stringify({ ...localStorage }),
		session: JSON.stringify({ ...sessionStorage }),
		cookie: document.cookie,
		databases: (await indexedDB.databases()).length,
		caches: (await caches.keys()).length
	}));
	expect(kept.steps).toBe(steps);
	expect(kept.databases + kept.caches).toBe(0);
	expect(kept.local).toContain(slug); // control: the read of the storage works
	expect(holds(JSON.stringify(kept))).toEqual([]);

	await page.evaluate(() => console.log('control line'));
	await expect.poll(() => logged).toContain('control line');
	expect(holds(logged.join('\n'))).toEqual([]);

	// the audit log of the server has the read, without the three
	const audit = await (await page.request.get('/api/audit?limit=60')).text();
	expect(audit).toContain('/api/sources/{src_id}/printed');
	expect(holds(audit)).toEqual([]);

	await page.reload();
	await expect(cardOf(page).getByLabel('Value', { exact: true })).toHaveValue('');
});

test('a missing value or an unreadable date is said at its field, by keyboard alone', async ({ page }) => {
	await page.goto('/mcp-access?lang=en');
	const card = cardOf(page);
	const src = card.getByLabel('Source id', { exact: true });
	await src.focus();
	await page.keyboard.press('Enter');
	await expect(card.getByRole('alert')).toHaveText('The source id is missing.');
	await expect(src).toBeFocused();
	await page.keyboard.type('src_neverexisted');
	await page.keyboard.press('Enter');
	await expect(card.getByRole('alert')).toHaveText('The value is missing.');
	await expect(card.getByLabel('Value', { exact: true })).toBeFocused();
	await page.keyboard.type('5');
	await card.getByLabel('Date (if given)').focus();
	await page.keyboard.type('03/04/2026');
	await page.keyboard.press('Enter');
	await expect(card.getByRole('alert')).toContainText('This date cannot be read.');
	await expect(card.getByLabel('Date (if given)')).toHaveAttribute('aria-invalid', 'true');
});

test.describe('an answer in flight', () => {
	// The page route must hold the request even when the share target worker would claim the tab.
	test.use({ serviceWorkers: 'block' });

	test('an answer that arrives after an edit is dropped', async ({ page, slug }) => {
		const saved = await lab(page, slug, '5.1');
		await page.goto('/mcp-access?lang=en');
		let release = () => {};
		const held = new Promise<void>((resolve) => (release = resolve));
		await page.route('**/api/sources/*/printed*', async (route) => {
			await held;
			await route.continue();
		});
		const out = await ask(page, saved.src, '5.1', 'mg/dL', '2026-03-01');
		await expect(out).toContainText('Loading');
		await cardOf(page).getByLabel('Value', { exact: true }).fill('5.2');
		await expect(out).toBeEmpty();

		const late = page.waitForResponse('**/api/sources/*/printed*');
		release();
		await (await late).finished();
		// a second read, made after the late answer came in, has ended and two frames are drawn: a late result would show
		await page.evaluate(async (url) => {
			await (await fetch(url)).json();
			await new Promise((drawn) => requestAnimationFrame(() => requestAnimationFrame(drawn)));
		}, `/api/sources/${saved.src}/printed`);
		expect(await out.innerText()).toBe('');
		// control: the same answer shows when nothing is edited after the question
		await cardOf(page).getByRole('button', { name: 'Compare', exact: true }).click();
		await expect(out).toContainText('Does not match what is printed on file');
	});
});

test.describe('a source behind several results', () => {
	// as above: the page route must see the request
	test.use({ serviceWorkers: 'block' });

	test('each result says what became of it, and only a corrected one names the value in use', async ({ page }) => {
		const result = (name: string, value: string, more: object) => ({ name, value, unit: 'mg/dL', date: '2026-03-01', date_precision: 'date', at: null, ...more });
		await page.route('**/api/sources/src_shared/printed', (route) =>
			route.fulfill({ json: {
				state: 'corrected',
				printed: [result('Synthetic urate', '5.1', { state: 'unchanged' }), result('Synthetic glucose', '92', { state: 'corrected' }), result('Synthetic sodium', '140', { state: 'withdrawn' }), result('Synthetic iron', '60', { state: 'corrected' })],
				in_use: [result('Synthetic iron', '65', { src_id: 'src_iron', replaces: 3 }), result('Synthetic glucose', '95', { src_id: 'src_newer', replaces: 1 })]
			} }));
		await page.goto('/mcp-access?lang=en');
		const [same, corrected, withdrawn] = ['No newer version has replaced this record.', 'This record was corrected.', 'This record was withdrawn.'];

		// the answer agrees with the result that nobody changed: the correction beside it is not its own
		let out = await ask(page, 'src_shared', '5.1', 'mg/dL', '2026-03-01');
		await expect(out).toContainText('Matches what is printed on file');
		await expect(out).toContainText(same);
		await expect(out).not.toContainText(corrected);
		await expect(out.getByRole('listitem')).toHaveCount(0);

		out = await ask(page, 'src_shared', '92', 'mg/dL', '2026-03-01');
		await expect(out).toContainText(corrected);
		await expect(out).not.toContainText(same);
		await expect(out.getByRole('listitem')).toHaveCount(1);
		await expect(out.getByRole('listitem')).toContainText('95 mg/dL');

		// an answer that agrees with none shows all of them, each with its own words, in the order of the file
		out = await ask(page, 'src_shared', '7', 'mg/dL', '2026-03-01');
		await expect(out.getByRole('table')).toHaveCount(4);
		await expect(out.locator('.state')).toContainText([same, corrected, withdrawn, corrected]);
		await expect(out.getByRole('listitem')).toHaveCount(2);
		await expect(out.getByRole('listitem')).toContainText(['95 mg/dL', '65 mg/dL']);
	});
});

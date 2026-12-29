// Import & review: an accept of several rows says what became of each row, and the result outlives a sign-in of the same person.
import { expect, test, type Page } from '@playwright/test';
import { buildTask } from '../tests/fixtures/review_grouping';
import { routeTask, type TaskServer } from './review_grouping_routes';
import { mark, marked, noSession, noteShown, signIn } from './sign_in';

const task = buildTask('A');
const itemOf = (name: string) => task.rows.find((r) => (r.item.payload.observation as { printed_name: string }).printed_name === name)!.item;
const url = `/import-review?profile=alex&lang=en&doc=${task.documentId}`;
const row = (page: Page, name: string) => page.locator(`[data-row="${itemOf(name).id}"]`);
const result = (page: Page) => page.getByTestId('unit-group-result');
const line = (page: Page, name: string) => result(page).getByRole('listitem').filter({ hasText: name });
/** What "Accept selected" sends of each row: no edits, and the token, the kind and the day that the page showed. */
const wire = (...names: string[]) => names.map((name) => ({ id: itemOf(name).id, body: { edits: null, kind: 'candidate_row', day: '2026-03-11', seen: itemOf(name).seen, as: expect.any(String) } }));

/** Selects rows in the order of the report and accepts them. */
async function acceptSelected(page: Page, ...names: string[]) {
	for (const name of names) await row(page, name).getByRole('checkbox').check();
	await page.getByRole('button', { name: `Accept selected (${names.length})` }).click();
}
const acceptReady = (page: Page, n: number) => page.getByRole('button', { name: `Accept the rows that pass every check (${n})` }).click();

/** A promise and its release, to keep an answer back. */
function gate() {
	let release!: () => void;
	const held = new Promise<void>((resolve) => { release = resolve; });
	return { held, release };
}

test('one refused row of a selection stops no other, and each row has its outcome', async ({ page }) => {
	const server = await routeTask(page, task);
	server.answers.set(itemOf('Creatinine').id, { status: 422, code: 'synthetic' });
	server.answers.set(itemOf('Sodium').id, { status: 409, code: 'review_item_changed' });
	server.answers.set(itemOf('Uric acid').id, 'lost');
	await page.goto(url);
	await acceptSelected(page, 'Glucose', 'Creatinine', 'Sodium', 'Uric acid', 'Potassium');
	await expect(result(page)).toBeFocused();
	await expect(result(page)).toContainText('2 rows accepted');
	await expect(result(page)).toContainText('Selected rows · Synthetic report A.svg');
	await expect(result(page)).toContainText('3 rows need another look');
	await expect(result(page).getByRole('listitem')).toHaveCount(3);
	await expect(line(page, 'Creatinine')).toContainText('Synthetic refusal');
	await expect(line(page, 'Sodium')).toContainText('It changed after the page showed it');
	await expect(line(page, 'Uric acid')).toContainText('No clear answer');
	expect(server.accepts).toEqual(wire('Glucose', 'Creatinine', 'Sodium', 'Uric acid', 'Potassium'));
	// the accepted rows are gone, the others wait, and none of them is still selected
	for (const name of ['Glucose', 'Potassium']) await expect(row(page, name)).toHaveCount(0);
	for (const name of ['Creatinine', 'Sodium']) await expect(row(page, name).getByRole('checkbox')).not.toBeChecked();
	await result(page).getByRole('button', { name: 'Close' }).click();
	await expect(result(page)).toHaveCount(0);
});

test('a row that the accept of the ready rows left open is named, with no reason', async ({ page }) => {
	const server = await routeTask(page, task);
	server.leftOut.add(itemOf('Potassium').id);
	await page.goto(url);
	await acceptReady(page, 2);
	await expect(result(page)).toBeFocused();
	await expect(result(page)).toContainText('1 row accepted');
	await expect(result(page)).toContainText('Rows that pass every check');
	await expect(result(page).getByRole('listitem')).toHaveText(['Potassium · 4.2 mmol/L · 2026-03-11: It was not accepted with the others. If it is still in the list, you can decide on it there.']);
	await expect(row(page, 'Sodium')).toHaveCount(0);
	await expect(row(page, 'Potassium')).toBeVisible();
});

test('a stored row that the page never loaded counts in the result, and only the rows of the page are named', async ({ page }) => {
	await routeTask(page, task);
	await page.route('**/api/review/bulk-accept', (route) => route.fulfill({ json: { accepted: ['5d0c5a0e-6b0f-4c57-9a3b-2f1f6f0a7c11'] } }));
	await page.goto(url);
	await acceptReady(page, 2);
	await expect(result(page)).toContainText('1 row accepted');
	await expect(result(page)).toContainText('2 rows need another look');
	await expect(result(page).getByRole('listitem')).toHaveCount(2);
	for (const name of ['Sodium', 'Potassium']) await expect(line(page, name)).toContainText('It was not accepted with the others');
});

test('no clear answer to the accept of the ready rows: the heading does not say that nothing was accepted', async ({ page }) => {
	const server = await routeTask(page, task);
	server.bulkRefusal = { status: 500, code: 'http_500' };
	await page.goto(url);
	await acceptReady(page, 2);
	await expect(result(page)).toContainText('It is not clear whether anything was accepted');
	await expect(result(page)).not.toContainText('0 rows accepted');
	await expect(result(page).getByRole('listitem')).toHaveCount(2);
	for (const name of ['Sodium', 'Potassium']) await expect(line(page, name)).toContainText('No clear answer');
});

test('a refused accept of the ready rows says that nothing was accepted', async ({ page }) => {
	const server = await routeTask(page, task);
	server.bulkRefusal = { status: 409, code: 'synthetic' };
	await page.goto(url);
	await acceptReady(page, 2);
	await expect(result(page)).toContainText('Nothing was accepted');
	await expect(result(page)).toContainText('Synthetic refusal');
	await expect(result(page).getByRole('listitem')).toHaveCount(0);
	for (const name of ['Sodium', 'Potassium']) await expect(row(page, name)).toBeVisible();
	expect(server.decisions).toEqual([]);
});

/** Counts each time the page draws a result, also on a page that loads later. */
async function watchResults(page: Page) {
	const seen = { drawn: 0 };
	await page.exposeFunction('resultDrawn', () => void seen.drawn++);
	await page.addInitScript(() => {
		new MutationObserver(() => {
			if (document.querySelector('[data-testid="unit-group-result"]')) (window as unknown as { resultDrawn: () => void }).resultDrawn();
		}).observe(document, { childList: true, subtree: true });
	});
	return seen;
}

/** The session ends at the second of three rows. Gives the sign-in form. */
async function endedInTheMiddle(page: Page, server: TaskServer) {
	server.answers.set(itemOf('Sodium').id, { status: 401, code: 'unauthenticated' });
	const login = await signIn(page);
	await page.goto(url);
	await acceptSelected(page, 'Glucose', 'Sodium', 'Potassium');
	await expect(login.form).toBeVisible();
	expect(server.accepts).toEqual(wire('Glucose', 'Sodium'));
	await mark(page);
	return login;
}

test('the result of a run that the end of the session cut off shows after a sign-in of the same person', async ({ page }) => {
	const server = await routeTask(page, task);
	const login = await endedInTheMiddle(page, server);
	server.answers.clear();
	await login.submit();
	await expect(result(page)).toContainText('1 row accepted');
	await expect(result(page)).toContainText('2 rows were not sent, because the session ended');
	await expect(result(page).getByRole('listitem')).toHaveText(['Sodium · 140 mmol/L · 2026-03-11', 'Potassium · 4.2 mmol/L · 2026-03-11']);
	expect(await marked(page)).toBe(true);
	// the rows that were not sent wait in the list, and the page sends nothing by itself
	for (const name of ['Sodium', 'Potassium']) await expect(row(page, name)).toBeVisible();
	await expect(row(page, 'Glucose')).toHaveCount(0);
	expect(server.accepts).toHaveLength(2);
	await acceptSelected(page, 'Sodium', 'Potassium');
	await expect(result(page).first()).toContainText('2 rows accepted');
	await expect(result(page)).toHaveCount(2);
	// two results of one kind and one report: their buttons have names of their own
	for (const n of [1, 2]) await expect(page.getByRole('button', { name: `Close ${n}: Selected rows · Synthetic report A.svg`, exact: true })).toBeVisible();
});

test('after a sign-in of somebody else nothing of the result shows', async ({ page }) => {
	const seen = await watchResults(page);
	const server = await routeTask(page, task);
	const login = await endedInTheMiddle(page, server);
	// the same profiles, so only the person differs
	const mine = await (await page.request.get('/api/me')).json() as { user: Record<string, unknown> };
	await page.route('**/api/me', (route) => route.fulfill({ json: { ...mine, user: { ...mine.user, id: '7a0c1d52-3b1e-4c58-9a55-0f6f3e6b7a09', display_name: 'Carmen Ortega' } } }));
	seen.drawn = 0;
	await login.submit();
	await expect(page.getByRole('link', { name: /Carmen Ortega/ })).toBeVisible();
	await expect(row(page, 'Sodium')).toBeVisible();
	await expect(result(page)).toHaveCount(0);
	expect(await marked(page)).toBe(false);
	expect(seen.drawn).toBe(0);
	expect(server.accepts).toHaveLength(2);
});

test('a run sends nothing more after a sign-in, also when its own request was not the one that found the session ended', async ({ page }) => {
	const server = await routeTask(page, task);
	const login = await signIn(page);
	const answer = gate();
	server.hold.accept = answer.held;
	await page.goto(url);
	await acceptSelected(page, 'Glucose', 'Sodium');
	await expect.poll(() => server.accepts.length).toBe(1);
	// the page that opens next finds no session, while the first accept still waits for its answer
	let ended = true;
	await page.route(/\/api\/profiles\/alex\/timeline/, (route) => (ended ? route.fulfill(noSession) : route.fallback()));
	await page.locator('nav a[href="/timeline"]').click();
	await expect(login.form).toBeVisible();
	ended = false;
	await mark(page);
	await login.submit();
	await expect(page.locator('nav a[href="/timeline"]')).toBeVisible();
	expect(await marked(page)).toBe(true);
	answer.release();
	await page.goBack();
	await expect(result(page)).toContainText('1 row accepted');
	await expect(result(page).getByRole('listitem')).toHaveText(['Sodium · 140 mmol/L · 2026-03-11']);
	expect(server.accepts).toEqual(wire('Glucose'));
	expect(login.used).toEqual({ password: 1, recovery: 0 });
});

test('a run that ends after the way through another page shows its result, and the list is read again', async ({ page }) => {
	const server = await routeTask(page, task);
	const answer = gate();
	server.hold.accept = answer.held;
	await page.goto(url);
	await acceptSelected(page, 'Glucose', 'Sodium');
	await expect.poll(() => server.accepts.length).toBe(1);
	await page.locator('nav a[href="/timeline"]').click();
	await expect(page).toHaveURL(/\/timeline/);
	await page.goBack();
	await expect(row(page, 'Glucose')).toBeVisible();
	await expect(result(page)).toHaveCount(0);
	answer.release();
	await expect(result(page)).toContainText('2 rows accepted');
	for (const name of ['Glucose', 'Sodium']) await expect(row(page, name)).toHaveCount(0);
	await expect(row(page, 'Potassium')).toBeVisible();
	expect(server.accepts).toEqual(wire('Glucose', 'Sodium'));
});

test('the rows of a run that goes on take no accept in the page the person came back to, until the list is read again', async ({ page }) => {
	const server = await routeTask(page, task);
	const answer = gate();
	server.hold.accept = answer.held;
	await page.goto(url);
	await acceptSelected(page, 'Glucose', 'Sodium');
	await expect.poll(() => server.accepts.length).toBe(1);
	await page.locator('nav a[href="/timeline"]').click();
	await expect(page).toHaveURL(/\/timeline/);
	await page.goBack();
	const held = async () => {
		for (const name of ['Glucose', 'Sodium']) {
			await expect(row(page, name).getByRole('button', { name: `Accept ${name}` })).toBeDisabled();
			await expect(row(page, name).getByRole('checkbox')).toBeDisabled();
		}
	};
	await held();
	await expect(row(page, 'Potassium').getByRole('button', { name: 'Accept Potassium' })).toBeEnabled();
	await page.locator('#i2-select-all').check();
	await expect(row(page, 'Potassium').getByRole('checkbox')).toBeChecked();
	for (const name of ['Glucose', 'Sodium']) await expect(row(page, name).getByRole('checkbox')).not.toBeChecked();
	await page.locator('#i2-select-all').uncheck();
	await expect(page.getByRole('button', { name: /^Accept the rows that pass every check/ })).toBeDisabled();
	// the run ends, and the list still shows its rows: they stay held until it is read again
	const list = gate();
	server.hold.list = list.held;
	answer.release();
	await expect(result(page)).toContainText('2 rows accepted');
	await held();
	list.release();
	for (const name of ['Glucose', 'Sodium']) await expect(row(page, name)).toHaveCount(0);
	await expect(row(page, 'Potassium').getByRole('checkbox')).toBeEnabled();
	expect(server.accepts).toEqual(wire('Glucose', 'Sodium'));
});

test('a run that an error of the page breaks off ends, says so, and its rows can be accepted again', async ({ page }) => {
	const server = await routeTask(page, task);
	// the read of the open rows gives something that the page cannot read
	let broken = true;
	await page.route(/\/api\/review\?.*document_id=/, (route) =>
		broken ? route.fulfill({ json: { items: [{ ...itemOf('Glucose'), payload: null }], open: 1 } }) : route.fallback());
	await page.goto(url);
	const group = page.getByTestId('unit-group').filter({ hasText: '“mg/dI”' });
	await group.getByRole('button', { name: 'Decide together' }).click();
	await group.getByRole('textbox').fill('mg/dL');
	await group.getByRole('button', { name: 'Confirm the unit' }).click();
	const accept = group.getByRole('button', { name: /^Accept \d+ values$/ });
	await accept.click();
	await expect(result(page)).toContainText('An error in the page stopped this accept early');
	await expect(result(page)).toContainText('rows were not sent:');
	await expect(result(page)).not.toContainText('the session ended');
	expect(server.accepts).toEqual([]);
	await result(page).getByRole('button', { name: 'Close' }).click();
	await expect(result(page)).toHaveCount(0);
	broken = false;
	// one confirmation is good for one accept
	await group.getByRole('button', { name: 'Confirm the unit' }).click();
	await accept.click();
	await expect(result(page)).toContainText('rows accepted');
	expect(server.accepts.length).toBeGreaterThan(1);
});

test('a sign-out ends a run: it sends nothing more, also before the sign-out is answered', async ({ page }) => {
	const server = await routeTask(page, task);
	const answer = gate();
	server.hold.accept = answer.held;
	const out = gate();
	let asked = 0;
	// the session of the other tests goes on
	await page.route('**/api/auth/logout', async (route) => {
		asked++;
		await out.held;
		return route.fulfill({ json: { ok: true } });
	});
	await page.goto(url);
	await acceptSelected(page, 'Glucose', 'Sodium');
	await expect.poll(() => server.accepts.length).toBe(1);
	await page.locator('a.av[href="/settings"]').click();
	await page.getByRole('button', { name: 'Log out' }).click();
	await expect.poll(() => asked).toBe(1);
	const first = page.waitForResponse('**/api/review/*/accept');
	answer.release();
	await (await first).finished();
	// time for the page to go on with the next row, if it did
	await page.waitForTimeout(500);
	expect(server.accepts).toEqual(wire('Glucose'));
	out.release();
	await page.waitForURL((at) => at.pathname === '/');
});

/** The report has a problem with its dates, and this row waits only for them. */
function waitForDates(server: TaskServer, name: string) {
	server.flags = { dates: { problems: ['date_missing'] } };
	server.rows.set(itemOf(name).id, { ...server.rows.get(itemOf(name).id)!, reasons: ['date_invalid'] });
}
const onDay = (page: Page) => page.locator('.dpick').getByRole('button');

test('an accept on the picked day has the same result: each row the server left open is named, with no reason', async ({ page }) => {
	const server = await routeTask(page, task);
	waitForDates(server, 'Sodium');
	server.leftOut.add(itemOf('Potassium').id);
	await page.goto(url);
	await page.locator('#dpick-day').fill('2026-03-10');
	const before = server.docReads;
	await onDay(page).click();
	await expect(result(page)).toContainText('Rows on the picked day');
	await expect(result(page)).toContainText('1 row accepted');
	await expect(result(page).getByRole('listitem')).toHaveCount(1);
	await expect(line(page, 'Potassium')).toContainText('It was not accepted with the others');
	expect(server.decisions.map((d) => d.id)).toEqual([itemOf('Sodium').id]);
	// the day is the collection date of the report now, so the page reads the report again
	await expect.poll(() => server.docReads).toBeGreaterThan(before);
	await expect(row(page, 'Potassium')).toBeVisible();
});

test('a refused accept on the picked day says that nothing was accepted', async ({ page }) => {
	const server = await routeTask(page, task);
	waitForDates(server, 'Sodium');
	server.bulkRefusal = { status: 409, code: 'conflict' };
	await page.goto(url);
	await page.locator('#dpick-day').fill('2026-03-10');
	await onDay(page).click();
	await expect(result(page)).toContainText('Nothing was accepted');
	await expect(result(page).getByRole('listitem')).toHaveCount(0);
	expect(server.decisions).toEqual([]);
});

test('an accept on the picked day that takes only rows the page has not loaded says how many, and a refusal is said on the page', async ({ page }) => {
	const server = await routeTask(page, task);
	waitForDates(server, 'Sodium');
	// every loaded row waits for something else too, and the report has one more that the list leaves out
	for (const [id, item] of server.rows) server.rows.set(id, { ...item, reasons: ['date_invalid', 'unit_unconvertible'] });
	server.notListed = 1;
	server.bulkRefusal = { status: 409, code: 'synthetic' };
	await page.goto(url);
	await page.locator('#dpick-day').fill('2026-03-10');
	await onDay(page).click();
	await expect(page.getByRole('alert').filter({ hasText: 'Synthetic refusal' })).toBeVisible();
	await expect(result(page)).toHaveCount(0);
	await page.route('**/api/review/bulk-accept', (route) => route.fulfill({ json: { accepted: ['5d0c5a0e-6b0f-4c57-9a3b-2f1f6f0a7c11'] } }));
	await onDay(page).click();
	await expect(result(page)).toBeFocused();
	await expect(result(page)).toContainText('1 row accepted');
	await expect(result(page)).toContainText('Rows on the picked day · Synthetic report A.svg');
	await expect(result(page).getByRole('listitem')).toHaveCount(0);
	await expect(page.getByRole('alert').filter({ hasText: 'Synthetic refusal' })).toHaveCount(0);
});

test('a role that no longer decides on the rows takes the result with it, without a new sign-in', async ({ page }) => {
	await routeTask(page, task);
	await page.goto(url);
	await acceptSelected(page, 'Glucose');
	await expect(result(page)).toContainText('1 row accepted');
	const mine = await (await page.request.get('/api/me')).json() as { profiles: { slug: string }[] };
	const profiles = mine.profiles.map((p) => (p.slug === 'alex' ? { ...p, role: 'viewer' } : p));
	await page.route('**/api/me', (route) => route.fulfill({ json: { ...mine, profiles } }));
	await row(page, 'Sodium').getByRole('button', { name: 'Accept Sodium' }).click();
	await expect(row(page, 'Sodium')).toHaveCount(0);
	await expect(result(page)).toHaveCount(0);
});

test.describe('another account', () => {
	// The page route must hold the page itself, also when the share target worker would claim the tab.
	test.use({ serviceWorkers: 'block' });

	test('another account in the middle of a group accept ends the run, and the page loads again as theirs', async ({ page }) => {
		const server = await routeTask(page, task);
		const [answer, asked, load] = [gate(), gate(), gate()];
		server.hold.accept = answer.held;
		await page.goto(url);
		const mine = await (await page.request.get('/api/me')).json();
		const group = page.getByTestId('unit-group').filter({ hasText: '“mg/dI”' });
		await group.getByRole('button', { name: 'Decide together' }).click();
		await group.getByRole('textbox').fill('mg/dL');
		await group.getByRole('button', { name: 'Confirm the unit' }).click();
		await group.getByRole('button', { name: /^Accept \d+ values$/ }).click();
		await expect.poll(() => server.accepts.length).toBe(1);
		expect(server.accepts[0].body.as).toBe(mine.user.id);
		await mark(page);
		// somebody else signs in, in another tab
		const other = '7a0c1d52-3b1e-4c58-9a55-0f6f3e6b7a09';
		await page.route('**/api/me', (route) => route.fulfill({ json: { ...mine, user: { ...mine.user, id: other, display_name: 'Carmen Ortega' } } }));
		server.account = other;
		// The page is held while it loads again, so what the run still sends is counted. Playwright gets no answer from the page then.
		await page.route((at) => at.pathname === '/import-review', async (route) => {
			asked.release();
			await load.held;
			await route.fallback();
		});
		const shown = await noteShown(page, { result: '[data-testid="unit-group-result"]' });
		answer.release();
		await asked.held;
		await new Promise((done) => setTimeout(done, 500)); // no page.waitForTimeout: Playwright can ask the held page for its trace
		expect(server.accepts).toHaveLength(1);
		load.release();
		await expect(page.getByRole('link', { name: /Carmen Ortega/ })).toBeVisible();
		expect(await marked(page)).toBe(false);
		expect(await shown()).toEqual({ most: { result: 0 }, last: { result: 0 } });
		await expect(row(page, 'Glucose')).toBeVisible();
		await expect(result(page)).toHaveCount(0);
		expect([server.accepts.length, server.decisions]).toEqual([1, []]);
		// what they decide now is theirs
		await acceptSelected(page, 'Sodium');
		await expect(result(page)).toContainText('1 row accepted');
		expect(server.accepts[1].body.as).toBe(other);
	});

	test('after a decision for another account the page reads and shows nothing more until it has loaded again', async ({ page }) => {
		const server = await routeTask(page, task);
		const [answer, late, asked, load] = [gate(), gate(), gate(), gate()];
		server.hold.accept = answer.held;
		// a check of a row from a structured source: its answer is on its way when the decision is refused
		const checked = itemOf('Potassium');
		server.rows.set(checked.id, { ...checked, payload: { ...checked.payload, src: { kind: 'fhir_import' } } });
		let checks = 0;
		let answered = 0;
		await page.route('**/api/review/*/recheck', async (route) => {
			checks++;
			await late.held;
			await route.fulfill({ json: { checks: [], effective_at: '2026-03-11T00:00:00+00:00', effective_precision: 'date' } });
			answered++;
		});
		await page.goto(url, { waitUntil: 'networkidle' });
		await row(page, 'Potassium').getByRole('button', { name: 'New check' }).click();
		await expect.poll(() => checks).toBe(1);
		// somebody else signs in, in another tab
		server.account = '7a0c1d52-3b1e-4c58-9a55-0f6f3e6b7a09';
		await page.route((at) => at.pathname === '/import-review', async (route) => {
			asked.release();
			await load.held;
			await route.fallback();
		});
		const reads = { review: 0, documents: 0 };
		page.on('request', (request) => {
			const kind = /^\/api\/(review|documents)(\/|$)/.exec(new URL(request.url()).pathname)?.[1] as keyof typeof reads | undefined;
			if (kind && request.method() === 'GET') reads[kind]++;
		});
		const accept = row(page, 'Glucose').getByRole('button', { name: 'Accept Glucose' });
		const [glucose, potassium] = [itemOf('Glucose'), checked].map((item) => `[data-row="${item.id}"]`);
		const shown = await noteShown(page, {
			checks: `${potassium} [role="status"]`, refusal: `${glucose} [role="alert"]`, off: `${glucose} button[aria-label="Accept Glucose"]:disabled`
		});
		// the refusal waits for the end of the click: a click waits for a load that begins during it, and this one is held
		await accept.click();
		answer.release();
		await asked.held;
		late.release();
		await expect.poll(() => answered).toBe(1);
		await new Promise((done) => setTimeout(done, 500)); // no page.waitForTimeout: Playwright can ask the held page for its trace
		expect(reads).toEqual({ review: 0, documents: 0 });
		const again = page.waitForEvent('load');
		load.release();
		await again;
		// `off` in both: the button went off, and it was still off at the end
		const only = { checks: 0, refusal: 0, off: 1 };
		expect(await shown()).toEqual({ most: only, last: only });
		await expect(accept).toBeEnabled();
		expect([server.accepts.length, server.decisions]).toEqual([1, []]);
	});
});

test('an accept of the ready rows for another account stores nothing, and the page loads again', async ({ page }) => {
	const server = await routeTask(page, task);
	await page.goto(url);
	const button = page.getByRole('button', { name: /^Accept the rows that pass every check/ });
	await expect(button).toBeEnabled();
	await mark(page);
	server.account = '7a0c1d52-3b1e-4c58-9a55-0f6f3e6b7a09';
	const again = page.waitForEvent('load');
	await button.click();
	await again;
	expect(await marked(page)).toBe(false);
	await expect(button).toBeEnabled();
	await expect(result(page)).toHaveCount(0);
	expect(server.decisions).toEqual([]);
});

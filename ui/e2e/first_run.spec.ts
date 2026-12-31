// The first steps of a new record on the home page, with routed answers: nothing uploaded, a file being
// read, everything held, a failed import, part accepted, and the first result with its source. Alex's own
// dashboard is emptied on its way to the page; nothing is written to the demo household.
import { expect, test, type Locator, type Page } from '@playwright/test';

const WORDS = {
	en: { empty: 'Start by uploading a lab PDF or a photo', processing: 'A file is being read', held: 'Everything that came in waits for a check', failed: 'The import failed', partial: 'The first results are in the record', done: 'The first result is in the record', none: 'No results yet', upload: 'Upload a lab report', check: 'Check what waits', reason: 'See the reason', source: 'Open its source', hide: 'Hide', two: '2 items wait', one: '1 more item waits' },
	es: { empty: 'Empieza subiendo un análisis en PDF o una foto', processing: 'Se está leyendo un archivo', held: 'Todo lo que ha llegado espera una revisión', failed: 'La importación falló', partial: 'Los primeros resultados ya están en el historial', done: 'El primer resultado ya está en el historial', none: 'Aún no hay resultados', upload: 'Subir un análisis', check: 'Revisar lo pendiente', reason: 'Ver el motivo', source: 'Abrir su origen', hide: 'Ocultar', two: '2 elementos esperan', one: '1 elemento más espera' }
} as const;
const FAILED_ID = '00000000-0000-4000-8000-0000000004f1';
const REASON = 'synthetic reason: the page tree is broken';

type Marker = { src: string | null };
type Card = { markers: Marker[]; status: string; newest: string | null };
interface Record_ {
	result: boolean;
	items: object[];
	jobs: object[];
	docs: object[];
	/** Questions about named jobs fail; the list of all jobs still answers. */
	pollFails: boolean;
}

/** Routes the answers the first steps read; change the returned record, then load the page again. */
async function record(page: Page, viewer = false) {
	const me = await (await page.request.get('/api/me')).json();
	const alex: string = me.profiles.find((p: { slug: string }) => p.slug === 'alex').id;
	const now: Record_ = { result: false, items: [], jobs: [], docs: [], pollFails: false };
	const kinds = () => (now.items as { kind: string }[]).reduce<Record<string, number>>((n, i) => ({ ...n, [i.kind]: (n[i.kind] ?? 0) + 1 }), {});
	if (viewer)
		await page.route('**/api/me', (route) =>
			route.fulfill({ json: { ...me, profiles: me.profiles.map((p: { slug: string }) => (p.slug === 'alex' ? { ...p, role: 'viewer', can_manage: false } : p)) } })
		);
	await page.route('**/api/profiles/*/dashboard?*', async (route) => {
		const response = await route.fetch();
		const d = await response.json();
		const real = (d.systems as Card[]).flatMap((s) => s.markers).find((m) => m.src);
		const systems = (d.systems as Card[]).map((s, i) => ({ ...s, withheld: false, status: 'nodata', newest: null, markers: now.result && i === 0 && real ? [real] : [] }));
		await route.fulfill({ response, json: { ...d, systems, medications: [], changes: [], genome: null, review_open: now.items.length } });
	});
	await page.route(
		(u) => u.pathname === '/api/review',
		(route) => route.fulfill({ json: { items: now.items, open: now.items.length, open_by_kind: kinds() } })
	);
	await page.route(`**/api/review/${FAILED_ID}`, (route) => route.fulfill({ json: now.items[0] }));
	await page.route((u) => u.pathname === '/api/jobs', (route) =>
		now.pollFails && new URL(route.request().url()).searchParams.has('ids')
			? route.fulfill({ status: 500, json: { detail: { code: 'synthetic', message: 'synthetic failure' } } })
			: route.fulfill({ json: { jobs: now.jobs } })
	);
	await page.route((u) => /^\/api\/profiles\/[^/]+\/documents$/.test(u.pathname), (route) => route.fulfill({ json: { items: now.docs } }));
	const at = '2026-12-01T10:00:00Z';
	const item = (kind: string, id: string, payload: object = {}) => ({
		id, kind, profile_id: alex, status: 'open', reasons: [], document_id: null, candidate_row_id: null, observation_id: null, payload,
		row_conf: null, proposed_by_token: null, context_src_ids: null, decided_by: null, decided_at: null, decision_reason: null, result_ids: null, created_at: at
	});
	const job = (state: string) => ({
		id: 4401, kind: 'import.pdf', state, attempts: 1, max_attempts: 3, last_error: state === 'dead' ? REASON : null, result: null,
		created_at: at, finished_at: null, profile_id: alex, filename: 'labnorte.pdf', document_id: null
	});
	const held = (n: number) => Array.from({ length: n }, (_, i) => item('fhir_unmapped', `00000000-0000-4000-8000-00000000050${i}`));
	return { now, held, job, failed: () => item('job_failed', FAILED_ID, { job_id: 4401, kind: 'import.pdf', attempts: 3, error: REASON }) };
}
const start = (page: Page) => page.locator('section.start');
/** Opens the page until `shown` is there, the review queue has answered and the page had one turn after it. The card needs both answers, so a card that should not come is there by then. */
async function opened(page: Page, open: () => Promise<unknown>, shown: Locator) {
	const queue = page.waitForResponse((r) => new URL(r.url()).pathname === '/api/review');
	await open();
	await expect(shown).toBeVisible();
	await (await queue).finished();
	await page.evaluate(() => new Promise((resolve) => setTimeout(resolve, 50)));
}

for (const lang of ['en', 'es'] as const) {
	const w = WORDS[lang];

	test(`each state has its own next step, up to the source of the first result, in ${lang}`, async ({ page }) => {
		const r = await record(page);
		await page.goto(`/?lang=${lang}`);
		await expect(start(page).getByRole('heading', { name: w.empty })).toBeVisible();
		await expect(start(page).getByRole('link', { name: w.upload })).toHaveAttribute('href', '/import-review');

		r.now.items = r.held(2);
		await page.reload();
		await expect(start(page).getByRole('heading', { name: w.held })).toBeVisible();
		await expect(start(page)).toContainText(w.two);
		await expect(start(page).getByRole('link')).toHaveCount(1);
		await start(page).getByRole('link', { name: w.check }).click();
		await expect(page).toHaveURL(/\/import-review$/);

		r.now.items = r.held(1);
		r.now.result = true;
		await page.goto(`/?lang=${lang}`);
		await expect(start(page).getByRole('heading', { name: w.partial })).toBeVisible();
		await expect(start(page)).toContainText(w.one);

		r.now.items = [];
		await page.reload();
		await expect(start(page).getByRole('heading', { name: w.done })).toBeVisible();
		await start(page).getByRole('button', { name: w.source }).click();
		await expect(page.locator('dialog.srcp')).toBeVisible();
		await expect(start(page)).toHaveCount(0);
		// the first steps are over
		await opened(page, () => page.reload(), page.locator('.dash .mk'));
		await expect(start(page)).toHaveCount(0);
	});

	test(`an import that fails while the page is open says so and leads to its reason, in ${lang}`, async ({ page }) => {
		const r = await record(page);
		r.now.jobs = [r.job('running')];
		r.now.docs = [{ status: 'active' }];
		await page.goto(`/?lang=${lang}`);
		await expect(start(page).getByRole('heading', { name: w.processing })).toBeVisible();
		r.now.jobs = [r.job('dead')];
		r.now.items = [r.failed()];
		await expect(start(page).getByRole('heading', { name: w.failed })).toBeVisible({ timeout: 15_000 });
		r.now.docs = [];
		await start(page).getByRole('link', { name: w.reason }).click();
		await expect(page).toHaveURL(new RegExp(`/import-review\\?item=${FAILED_ID}$`));
		await expect(page.locator(`[data-row="${FAILED_ID}"]`)).toContainText(REASON);
	});

	test(`a viewer gets no upload step, in ${lang}`, async ({ page }) => {
		await record(page, true);
		await page.goto(`/?lang=${lang}`);
		await expect(start(page).getByRole('heading', { name: w.none })).toBeVisible();
		await expect(start(page).getByRole('link')).toHaveCount(0);
	});

	test(`hidden holds for one profile until the record is empty again, in ${lang}`, async ({ page }) => {
		const r = await record(page);
		r.now.items = r.held(2);
		await page.goto(`/?lang=${lang}`);
		await start(page).getByRole('button', { name: w.hide }).click();
		await expect(start(page)).toHaveCount(0);
		await expect(page.locator('#main')).toBeFocused();
		await opened(page, () => page.reload(), page.locator('.dash'));
		await expect(start(page)).toHaveCount(0);
		const kept = await page.evaluate(() => Object.entries(localStorage).filter(([k]) => k.startsWith('oh.start.')));
		expect(kept).toHaveLength(1);
		expect(kept[0][0]).toMatch(/^oh\.start\.[0-9a-f-]{36}\.[0-9a-f-]{36}$/);
		expect(kept[0][1]).toBe('over');

		r.now.items = [];
		await page.reload();
		await expect(start(page).getByRole('heading', { name: w.empty })).toBeVisible();
		// another profile has its own choice
		await start(page).getByRole('button', { name: w.hide }).click();
		await expect(start(page)).toHaveCount(0);
		await page.getByRole('button', { name: 'Lucía Rivera', exact: true }).click();
		await expect(start(page).getByRole('heading', { name: w.empty })).toBeVisible();
	});
}

test('a record that already has results gets no first steps', async ({ page }) => {
	await opened(page, () => page.goto('/?lang=en'), page.locator('.dash .mk').first());
	await expect(start(page)).toHaveCount(0);
});

test('when the page cannot ask about a running import it stops, keeps the dashboard and waits for Retry', async ({ page }) => {
	test.setTimeout(90_000); // five questions, 5 s apart
	const r = await record(page);
	r.now.jobs = [r.job('running')];
	r.now.docs = [{ status: 'active' }];
	r.now.pollFails = true;
	const lists: number[] = [];
	const polls: number[] = [];
	let dashboards = 0;
	page.on('request', (request) => {
		const u = new URL(request.url());
		if (u.pathname === '/api/jobs') (u.searchParams.has('ids') ? polls : lists).push(Date.now());
		if (u.pathname === '/api/profiles/alex/dashboard') dashboards++;
	});
	await page.goto('/?lang=en');
	await expect(start(page).getByRole('heading', { name: WORDS.en.processing })).toBeVisible();
	const retry = start(page).getByRole('button', { name: 'Retry' });
	await expect(retry).toBeVisible({ timeout: 45_000 });
	await expect(page.locator('.dash')).toBeVisible();
	expect(polls).toHaveLength(5);
	expect(polls[0] - lists[0]).toBeGreaterThan(4_000);
	expect(dashboards).toBe(1);

	// the import still runs: Retry asks again, and the page follows it to its end
	r.now.pollFails = false;
	// the click reads the list of all jobs once, which would tell of the end too: it still says that the import runs
	const list = page.waitForResponse((answer) => {
		const u = new URL(answer.url());
		return u.pathname === '/api/jobs' && !u.searchParams.has('ids');
	});
	await retry.click();
	await (await list).finished();
	await expect(retry).toHaveCount(0);
	await expect(start(page).getByRole('heading', { name: WORDS.en.processing })).toBeVisible();
	r.now.jobs = [r.job('dead')];
	r.now.items = [r.failed()];
	await expect(start(page).getByRole('heading', { name: WORDS.en.failed })).toBeVisible({ timeout: 15_000 });
	// so the end came from a new question about the job
	expect(polls.length).toBeGreaterThan(5);
});

test('a stored file with no result leads to the documents', async ({ page }) => {
	const r = await record(page);
	await page.goto('/?lang=en');
	await expect(start(page).getByRole('heading', { name: WORDS.en.empty })).toBeVisible();
	r.now.jobs = [r.job('done')];
	r.now.docs = [{ status: 'active' }];
	await page.reload();
	await expect(start(page).getByRole('heading', { name: 'The file is stored' })).toBeVisible();
	await expect(start(page).getByRole('link', { name: 'All documents' })).toHaveAttribute('href', '/documents');
});

test('the review card names the household only when more waits there', async ({ page }) => {
	const r = await record(page);
	r.now.items = r.held(2);
	const me = await (await page.request.get('/api/me')).json();
	let total = 5;
	await page.route('**/api/me', (route) => route.fulfill({ json: { ...me, review_open: total } }));
	const card = page.locator('.dash .review');
	await page.goto('/?lang=en');
	await expect(card).toContainText('2 of 5 in the household');
	total = 0;
	await page.reload();
	await expect(card.locator('.big')).toHaveText('2');
	await expect(card).not.toContainText('in the household');
});

test('newer imports of another profile do not hide a running one', async ({ page }) => {
	const r = await record(page);
	r.now.docs = [{ status: 'active' }];
	// the list of the household is full of newer jobs of somebody else
	const others = Array.from({ length: 50 }, (_, i) => ({ ...r.job('done'), id: 5000 + i, profile_id: '00000000-0000-4000-8000-000000000999', filename: `other-${i}.pdf` }));
	await page.route((u) => u.pathname === '/api/jobs', (route) => {
		const asked = new URL(route.request().url()).searchParams;
		return route.fulfill({ json: { jobs: asked.has('ids') || asked.get('profile') === 'alex' ? [r.job('running')] : others } });
	});
	await page.goto('/?lang=en');
	await expect(start(page).getByRole('heading', { name: WORDS.en.processing })).toBeVisible();
	// the card of lab reports names the same import
	await page.goto('/import-review?lang=en');
	await expect(page.locator('.ib').filter({ hasText: 'Lab reports' }).locator('.nm')).toHaveText('labnorte.pdf');
});

for (const end of ['done', 'dead', 'failed'] as const) {
	test(`an import that says failed shows as failed at once and then with its final answer: ${end}`, async ({ page }) => {
		test.setTimeout(90_000); // questions come 5 s apart
		const r = await record(page);
		r.now.jobs = [r.job('running')];
		r.now.docs = [{ status: 'active' }];
		let polls = 0;
		page.on('request', (request) => {
			const u = new URL(request.url());
			if (u.pathname === '/api/jobs' && u.searchParams.has('ids')) polls++;
		});
		await page.goto('/?lang=en');
		await expect(start(page).getByRole('heading', { name: WORDS.en.processing })).toBeVisible();
		// the reason is not filed yet, so the link leads to the documents
		r.now.jobs = [r.job('failed')];
		await expect(start(page).getByRole('heading', { name: WORDS.en.failed })).toBeVisible({ timeout: 15_000 });
		const reason = start(page).getByRole('link', { name: WORDS.en.reason });
		await expect(reason).toHaveAttribute('href', '/documents');
		if (end === 'failed') {
			const before = polls;
			await expect.poll(() => polls, { timeout: 30_000 }).toBeGreaterThan(before + 2);
			await expect(start(page).getByRole('heading', { name: WORDS.en.failed })).toBeVisible();
			return;
		}
		if (end === 'dead') r.now.items = [r.failed()];
		if (end === 'done') r.now.items = r.held(2);
		r.now.jobs = [r.job(end)];
		if (end === 'dead') await expect(reason).toHaveAttribute('href', `/import-review?item=${FAILED_ID}`, { timeout: 15_000 });
		else await expect(start(page).getByRole('heading', { name: WORDS.en.held })).toBeVisible({ timeout: 15_000 });
	});
}

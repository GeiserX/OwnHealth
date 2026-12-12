// The summary cards of Import & review say what their number counts, in en and es: the open items each
// channel left for a person, and the inbox mail held in quarantine. The numbers are the server's counts
// per kind, not a count over the list's first page. Apple Health has no number of its own: an export's
// clinical records that need a look wait as FHIR items and count on the FHIR / IPS card. The agent card
// names its channel in words, not as a token scope. The weekly ClinVar check, which the app adds by
// itself once a household has a genome, is no inbox a person set up: neither the inbox card nor the
// Inbox screen counts it, and a failing check shows on the OwnGenome card. Rows are seeded with psql
// into the database serve.sh made, then removed.
import { expect, test, type Page, type Route } from '@playwright/test';
import { execFileSync } from 'node:child_process';

const db = process.env.OWNHEALTH_E2E_DB ?? '';

/** One statement in the test database; its answer, trimmed. */
function sql(q: string): string {
	return execFileSync('docker', ['exec', 'ownhealth-testpg', 'psql', '-U', 'postgres', '-d', db, '-qAtc', q], { encoding: 'utf8' }).trim();
}

function collectPageErrors(page: Page): string[] {
	const errors: string[] = [];
	page.on('pageerror', (e) => errors.push(e.message));
	return errors;
}

/**
 * Runs `fn` with a ClinVar check on the demo household: switched on, its last two runs failed. Its last
 * run is now, with a successful run the day before. The source points at a missing local file.
 */
async function withFailingClinvar(fn: () => Promise<void>) {
	const id = sql(
		`insert into source (household_id, kind, label, config, poll_seconds, enabled, consecutive_failures, last_run_at, last_success_at) select household_id, 'clinvar', 'ClinVar', '{"path": "/nonexistent/clinvar.vcf.gz"}', 604800, true, 2, now(), now() - interval '1 day' from profile where slug = 'alex' returning id`
	);
	expect(id).toMatch(/^[0-9a-f-]{36}$/);
	try {
		await fn();
	} finally {
		sql(`delete from source where id = '${id}'`);
	}
}

async function openAs(page: Page, path: string, lang: string) {
	await page.goto(`${path}?lang=${lang}`);
	await page.evaluate(() => localStorage.setItem('oh.profile', 'alex'));
	await page.reload();
}

const WORDS = {
	en: { counted: ['Lab reports', 'FHIR / IPS', 'OwnGenome', 'Agent proposals'], apple: 'Apple Health', genome: 'OwnGenome', agent: 'Agent proposals', agentSub: 'sent by agents over MCP', review: 'to review', held: 'in quarantine', cvFailing: 'ClinVar check failing', unavailable: 'Counts unavailable: the server did not report them', fhirNone: 'No standalone FHIR import yet' },
	es: { counted: ['Informes de laboratorio', 'FHIR / IPS', 'OwnGenome', 'Propuestas de agentes'], apple: 'Apple Health', genome: 'OwnGenome', agent: 'Propuestas de agentes', agentSub: 'enviadas por agentes vía MCP', review: 'por revisar', held: 'en cuarentena', cvFailing: 'la revisión de ClinVar falla', unavailable: 'Recuentos no disponibles: el servidor no los proporcionó', fhirNone: 'Aún no hay ninguna importación FHIR independiente' }
} as const;

const card = (page: Page, title: string) => page.locator('.inbox .ib').filter({ has: page.getByText(title, { exact: true }) });

for (const lang of ['en', 'es'] as const) {
	test(`each Import & review card says what its number counts (${lang})`, async ({ page }) => {
		const errors = collectPageErrors(page);
		expect(db, 'the config names the database').not.toBe('');
		const w = WORDS[lang];
		await openAs(page, '/import-review', lang);
		const inbox = page.locator('.inbox a.ib[href="/inbox"]');
		const line = inbox.locator('.ibs');
		// the demo household's own sources (its mailbox, folder and Nightscout), before the ClinVar check exists
		await expect(line).toHaveText(lang === 'en' ? /^\d+ sources?/ : /^\d+ or[ií]gen(es)?/);
		const before = (await line.textContent())?.trim();
		await expect(card(page, w.genome).locator('.ibw')).toHaveCount(0);
		await withFailingClinvar(async () => {
			await page.reload();
			for (const title of w.counted) {
				const c = card(page, title);
				await expect(c).toHaveCount(1);
				await expect(c.locator('.c')).toHaveText(/^\d+$/);
				await expect(c.locator('.cw')).toHaveText(w.review);
			}
			// an export's held clinical records count on the FHIR / IPS card, so this card has no number
			await expect(card(page, w.apple)).toHaveCount(1);
			await expect(card(page, w.apple).locator('.c')).toHaveCount(0);
			await expect(card(page, w.agent)).toContainText(w.agentSub);
			await expect(page.locator('.inbox')).not.toContainText('write:propose');
			// the same sources, and no ClinVar check counted as one or as failing; the number is the held mail, and says so
			await expect(line).toHaveText(before ?? '');
			await expect(inbox.locator('.c')).toHaveText(/^\d+$/);
			await expect(inbox.locator('.cw')).toHaveText(w.held);
			// the check's failure shows with what it finds
			await expect(card(page, w.genome).locator('.ibw')).toHaveText(w.cvFailing);
			for (const width of [1280, 1440]) {
				await page.setViewportSize({ width, height: 900 });
				const { genomeBottom, neighborBottoms } = await page.locator('.inbox .ib').evaluateAll((cards) => {
					const genome = cards.find((c) => c.querySelector('.ibw'))!;
					const top = genome.getBoundingClientRect().top;
					const subtitleBottom = (c: Element) => c.querySelector('.ibs')!.getBoundingClientRect().bottom;
					const neighbors = cards.filter((c) => c !== genome && Math.abs(c.getBoundingClientRect().top - top) < 1);
					return { genomeBottom: subtitleBottom(genome), neighborBottoms: neighbors.map(subtitleBottom) };
				});
				expect(neighborBottoms.length, `cards share a row at ${width}px`).toBeGreaterThan(0);
				for (const bottom of neighborBottoms) {
					expect(Math.abs(bottom - genomeBottom), `subtitles line up at ${width}px`).toBeLessThan(1);
				}
			}
			await expect(page.locator('body')).not.toContainText(/i2_\w+|fu_\w+/);
		});
		expect(errors).toEqual([]);
	});
}

// A fresh install with a genome: GET /api/inboxes lists the ClinVar check alone. Neither screen counts it
// as an inbox, the Inbox screen still offers to add one, and the check keeps its own card there.
test('with only the ClinVar check, Import & review and the Inbox screen both ask to set up an inbox', async ({ page }) => {
	const errors = collectPageErrors(page);
	// the demo household's real list, with every source but the ClinVar check taken out
	const inboxList = (u: URL) => u.pathname === '/api/inboxes';
	await page.route(inboxList, async (route: Route) => {
		const res = await route.fetch();
		// the route answers a bare list; anything else (an error) goes through as it came
		const body: unknown = await res.json();
		if (!Array.isArray(body)) return route.fulfill({ response: res });
		await route.fulfill({ response: res, json: body.filter((s: { kind: string }) => s.kind === 'clinvar') });
	});
	await withFailingClinvar(async () => {
		await openAs(page, '/inbox', 'en');
		const tile = (k: string) => page.locator('.inbox .ib').filter({ has: page.locator('.k', { hasText: k }) }).locator('.c');
		await expect(page.locator('.srccard')).toHaveCount(1);
		await expect(page.locator('.srccard .kind')).toContainText('ClinVar weekly check');
		await expect(tile('Sources')).toHaveText('0');
		await expect(tile('Failing')).toHaveText('0');
		await expect(tile('Last successful sync')).toHaveText('never');
		await expect(page.getByText('No sources yet. Data still arrives by upload.')).toBeVisible();
		await expect(page.locator('.empty').getByRole('button', { name: 'Add source' })).toBeVisible();
		await page.getByRole('link', { name: 'Import & review' }).first().click();
		await expect(page).toHaveURL(/\/import-review/);
		const inbox = page.locator('.inbox a.ib[href="/inbox"]');
		await expect(inbox.locator('.ibs')).toHaveText('set up in Inbox');
		await expect(card(page, 'OwnGenome').locator('.ibw')).toHaveText('ClinVar check failing');
	});
	await page.unroute(inboxList);
	expect(errors).toEqual([]);
});

for (const lang of ['en', 'es'] as const) {
	test(`a phone explains unavailable review counts without hover (${lang})`, async ({ page }) => {
		const errors = collectPageErrors(page);
		await page.setViewportSize({ width: 390, height: 844 });
		await page.route((u) => u.pathname === '/api/review', async (route) => {
			const res = await route.fetch();
			const { items, open } = await res.json();
			expect(open).toBeGreaterThan(0);
			await route.fulfill({ response: res, json: { items, open } });
		});
		await openAs(page, '/import-review', lang);
		await expect(page.locator('.inbox a.ib[href="/inbox"] .c')).toHaveText(/^\d+$/);
		const status = page.getByRole('status').filter({ hasText: WORDS[lang].unavailable });
		await expect(status).toHaveText(WORDS[lang].unavailable);
		await expect(status).toBeVisible();
		for (const title of WORDS[lang].counted) {
			const count = card(page, title).locator('.c');
			await expect(count).toHaveText(/—/);
			await expect(count).toHaveAttribute('title', lang === 'en' ? 'Review count unavailable' : 'Recuento de revisión no disponible');
			await expect(count.locator('.sr-only')).toHaveText(lang === 'en' ? 'Review count unavailable' : 'Recuento de revisión no disponible');
		}
		await expect(card(page, WORDS[lang].apple).locator('.c')).toHaveCount(0);
		expect(errors).toEqual([]);
	});
}

// Apple Health clinical records wait as fhir_unmapped, but latest=fhir excludes the export that made
// them. With no standalone FHIR job or document, the card must not call that state "nothing imported".
test('the FHIR card distinguishes Apple Health review items from a standalone FHIR import', async ({ page }) => {
	const errors = collectPageErrors(page);
	await page.route((u) => u.pathname === '/api/review', async (route) => {
		const res = await route.fetch();
		const body = await res.json();
		await route.fulfill({ response: res, json: { ...body, open_by_kind: { ...body.open_by_kind, fhir_unmapped: 1, fhir_unmapped_summary: 0 } } });
	});
	await page.route((u) => u.pathname === '/api/profiles/alex/documents' && u.searchParams.get('latest') === 'fhir', (route) => route.fulfill({ json: { items: [] } }));
	await page.route((u) => u.pathname === '/api/jobs', async (route) => {
		const res = await route.fetch();
		const body = await res.json();
		await route.fulfill({ response: res, json: { ...body, jobs: body.jobs.filter((j: { kind: string }) => j.kind !== 'import.fhir_bundle') } });
	});
	for (const lang of ['en', 'es'] as const) {
		await openAs(page, '/import-review', lang);
		const tile = card(page, 'FHIR / IPS');
		await expect(tile.locator('.c')).toHaveText('1');
		await expect(tile.locator('.ibs')).toHaveText(WORDS[lang].fhirNone);
	}
	expect(errors).toEqual([]);
});

// The queue page is the 100 oldest open items. 101 older lab rows fill it, so a card that counted the
// page would read 100 on the lab card and lose every newer item of the other cards.
test('the cards count the whole queue, not the first page of it', async ({ page }) => {
	const errors = collectPageErrors(page);
	await openAs(page, '/import-review', 'en');
	const titles = ['Lab reports', 'FHIR / IPS', 'OwnGenome', 'Agent proposals'];
	const read = async () => {
		const out: Record<string, number> = {};
		for (const title of titles) out[title] = Number(await card(page, title).locator('.c').textContent());
		return out;
	};
	await expect(card(page, 'Lab reports').locator('.c')).toHaveText(/^\d+$/);
	const before = await read();
	const seeded = sql(
		`insert into review_item (household_id, profile_id, kind, payload, reasons, created_at) select p.household_id, p.id, 'candidate_row', (select payload from review_item where kind = 'candidate_row' and profile_id = p.id limit 1) || '{"e2e_page_cap": true}', array['x'], (select min(created_at) from review_item) - make_interval(secs => g) from profile p, generate_series(1, 101) g where p.slug = 'alex' returning id`
	);
	expect(seeded.split('\n')).toHaveLength(101);
	try {
		await page.reload();
		await expect(card(page, 'Lab reports').locator('.c')).toHaveText(String(before['Lab reports'] + 101));
		expect(await read()).toEqual({ ...before, 'Lab reports': before['Lab reports'] + 101 });
	} finally {
		sql(`delete from review_item where payload ? 'e2e_page_cap'`);
	}
	expect(errors).toEqual([]);
});

// On a phone (no hover for the title) a long file name gives way and the newest import's day still shows;
// the agent card's sentence wraps instead of losing its end.
test('the newest-import line keeps its day when the file name is long, on a phone', async ({ page }) => {
	const errors = collectPageErrors(page);
	await page.setViewportSize({ width: 390, height: 844 });
	const alex = sql(`select id from profile where slug = 'alex'`);
	const name = 'alex-rivera.genome-facts.with-a-very-long-name-that-cannot-fit.json';
	const jobs = (u: URL) => u.pathname === '/api/jobs';
	await page.route(jobs, async (route: Route) => {
		const res = await route.fetch();
		const body = (await res.json()) as { jobs: object[] };
		const job = { id: 999999, kind: 'import.genome_facts', state: 'done', attempts: 1, max_attempts: 3, last_error: null, result: {}, created_at: '2026-11-20T10:00:00Z', finished_at: '2026-11-20T10:00:05Z', profile_id: alex, filename: name, document_id: null };
		await route.fulfill({ response: res, json: { ...body, jobs: [job, ...body.jobs] } });
	});
	for (const lang of ['en', 'es'] as const) {
		await openAs(page, '/import-review', lang);
		const line = card(page, 'OwnGenome').locator('.ibs');
		await expect(line.locator('.nm')).toHaveText(name);
		const box = await card(page, 'OwnGenome').boundingBox();
		const day = line.locator('.dt').last();
		await expect(day).toHaveText(/2026/);
		const d = await day.boundingBox();
		expect(box && d && d.x + d.width <= box.x + box.width, 'the day is inside the card').toBe(true);
		const cut = await line.locator('.nm').evaluate((e) => e.scrollWidth > e.clientWidth);
		expect(cut, 'the long name is the part cut').toBe(true);
		const agent = card(page, WORDS[lang].agent).locator('.ibs');
		expect(await agent.evaluate((e) => e.scrollWidth <= e.clientWidth), 'the agent sentence is not cut').toBe(true);
	}
	await page.unroute(jobs);
	expect(errors).toEqual([]);
});

test('discarding quarantined text rejects the extracted row', async ({ page }) => {
	const id = sql(
		`insert into review_item (household_id, profile_id, kind, document_id, payload, reasons)
		 select r.household_id, r.profile_id, r.kind, r.document_id, r.payload, array['possible_injection']
		 from review_item r join profile p on p.id = r.profile_id
		 where p.slug = 'alex' and r.kind = 'candidate_row' and r.document_id is not null limit 1 returning id`
	);
	expect(id).toMatch(/^[0-9a-f-]{36}$/);
	try {
		await openAs(page, '/import-review', 'en');
		await page.goto(`/import-review?lang=en&item=${id}`);
		const row = page.locator(`.xr[data-row="${id}"]`);
		await row.getByRole('button', { name: 'Discard', exact: true }).click();
		await expect(row).toHaveCount(0);
		expect(sql(`select status from review_item where id = '${id}'`)).toBe('rejected');
	} finally {
		sql(`delete from review_item where id = '${id}'`);
	}
});

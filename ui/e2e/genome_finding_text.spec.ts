// The Genome screen shows what the genome file says about a finding and why it gives that confidence, beside our
// own label, on a desktop and on a phone. The findings are made up; the rest of the answer is the demo's.
import { expect, test, type Page } from '@playwright/test';

const summary = 'One copy of a made-up variant. Uncertain: <b id="injected">a second test</b> is needed.';
const basis = 'One caller, low depth: ' + 'x'.repeat(300);

const isGenome = (url: URL) => url.pathname === '/api/profiles/alex/genome';

/** Answers the genome overview with four made-up findings in place of the demo's. */
async function openGenome(page: Page) {
	await page.route(isGenome, async (route) => {
		const response = await route.fetch();
		const view = await response.json();
		const demo = view.findings.find((f: { category: string }) => f.category === 'carrier');
		expect(demo, 'the demo has a carrier finding to copy').toBeTruthy();
		const finding = (id: string, extra: object) => ({
			...demo, id, category: 'monogenic_pathogenic', gene: 'HFE', condition: null, confidence: 'low', zygosity: 'het', call_state: 'alt',
			summary: null, confidence_basis: null, ...extra
		});
		const text = (value: string) => ({ trust: 'untrusted_text', origin: 'genome_facts', text: value });
		const hla = (id: string, marker: string, words: string) => finding(id, {
			category: 'hla', gene: 'HLA-B', call_state: 'ref', value: { alleles: ['HLA-B*07:02'], marker, present: false },
			summary: text(words), confidence_basis: 'typed from reads'
		});
		view.findings = [
			finding('f_00000000000000a1', { summary: text(summary), confidence_basis: basis }),
			finding('f_00000000000000a2', { gene: 'MCM6' }),
			hla('f_00000000000000a3', 'HLA-B*58:01', 'The first allele was not found.'),
			hla('f_00000000000000a4', 'HLA-B*57:01', 'The second allele is not certain.')
		];
		await route.fulfill({ response, json: view });
	});
	await page.goto('/genome?lang=en');
}

async function showsTheWords(page: Page) {
	const row = page.locator('[id="f-f_00000000000000a1"]');
	await expect(row.getByText('The file says: ' + summary)).toBeVisible();
	await expect(row.getByText('Why this confidence: ' + basis)).toBeVisible();
	await expect(row.getByText('low', { exact: true })).toBeVisible();
	// markup in the file is text, never an element of the page
	await expect(page.locator('#injected')).toHaveCount(0);

	// a file with no words adds no empty label
	const silent = page.locator('[id="f-f_00000000000000a2"]');
	await expect(silent).toBeVisible();
	await expect(silent.locator('.gsrc')).toHaveCount(0);
	await expect(silent).not.toContainText('The file says');

	// one row per HLA gene, with the words of each tested allele
	const hla = page.locator('[id="f-f_00000000000000a3"]');
	await expect(hla.getByText('B*58:01 · The file says: The first allele was not found.')).toBeVisible();
	await expect(hla.getByText('B*57:01 · The file says: The second allele is not certain.')).toBeVisible();

	expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(page.viewportSize()!.width);
	// the words sit inside the screen, without a sideways scroll of the table
	const box = await row.locator('.gsrc').boundingBox();
	expect(box).toBeTruthy();
	expect(box!.x).toBeGreaterThanOrEqual(0);
	expect(box!.x + box!.width).toBeLessThanOrEqual(page.viewportSize()!.width);
}

test('the words of the file show beside an uncertain finding', async ({ page }) => {
	await openGenome(page);
	await showsTheWords(page);
});

test.describe('phone', () => {
	test.use({ viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true });

	test('the words of the file show beside an uncertain finding', async ({ page }) => {
		await openGenome(page);
		await showsTheWords(page);
	});
});

test('a locked finding shows no words of the file', async ({ page }) => {
	await page.route(isGenome, async (route) => {
		const response = await route.fetch();
		const view = await response.json();
		view.findings = [];
		view.locked = [{ category: 'risk_marker', gene: 'APOE' }];
		await route.fulfill({ response, json: view });
	});
	await page.goto('/genome?lang=en');
	await expect(page.locator('.lockline').first()).toBeVisible();
	await expect(page.locator('.gsrc')).toHaveCount(0);
});

test('a low confidence shows beside the rank of a score, in the table and among the withdrawn', async ({ page }) => {
	const score = {
		category: 'prs', gene: null, rsid: null, hgvs: null, diplotype: null, phenotype: null, zygosity: null, call_state: null,
		condition: null, evidence: 'E3', confidence: 'low', prs: { status: 'interpretable', reason_code: null },
		value: { pgs_id: 'PGS000018', percentile: 86.4, most_similar_pop: 'EUR', evaluated_in: ['EUR'], matched_pct: 97.2 }
	};
	await page.route(isGenome, async (route) => {
		const response = await route.fetch();
		const view = await response.json();
		view.findings = [{ ...view.findings[0], ...score, id: 'f_00000000000000b1', variants: [], summary: null, confidence_basis: null }];
		await route.fulfill({ response, json: view });
	});
	await page.route((url) => url.pathname === '/api/profiles/alex/genome/withdrawn', (route) =>
		route.fulfill({
			json: {
				items: [{ ...score, fact_id: 'f_00000000000000b2', withdrawal_id: '00000000-0000-4000-8000-0000000000b2', src: 'src_00000000000000b2', reason: 'A made-up reason', withdrawn_at: '2026-10-02T09:00:00Z' }],
				withheld: 0
			}
		})
	);
	await page.goto('/genome?lang=en');
	for (const row of [page.locator('[id="f-f_00000000000000b1"]'), page.locator('.wdlist li')]) {
		await expect(row.getByText('Group rank: percentile 86.4 · EUR reference group')).toBeVisible();
		await expect(row.getByText('low', { exact: true })).toBeVisible();
	}
});

test('a refused score shows its reason and its confidence, with no empty heading for the words of the file', async ({ page }) => {
	await page.route(isGenome, async (route) => {
		const response = await route.fetch();
		const view = await response.json();
		view.findings = [{
			...view.findings[0], id: 'f_00000000000000c1', category: 'prs', gene: null, rsid: null, hgvs: null, diplotype: null, phenotype: null,
			zygosity: null, call_state: null, condition: null, clinvar: null, drugs: [], variants: [], evidence: 'E3', confidence: 'low',
			prs: { status: 'not_interpretable', reason_code: 'ancestry_outside_evaluation' },
			value: { pgs_id: 'PGS000018', most_similar_pop: 'EUR', evaluated_in: ['EAS'], matched_pct: 97.2 },
			summary: null, confidence_basis: null, evidence_native: null, limitations: []
		}];
		await route.fulfill({ response, json: view });
	});
	await page.goto('/genome?lang=en');
	const row = page.locator('[id="f-f_00000000000000c1"]');
	await expect(row.getByText('not interpretable for this person')).toBeVisible();
	await expect(row.getByText('low', { exact: true })).toBeVisible();
	await expect(row.locator('.gsrc')).toHaveCount(0);
	await expect(row).not.toContainText('Why this confidence');
	await expect(row).not.toContainText('null');
});

// The biomarker chart without looking at it: its name, its points, the sentences under it and its table
// give the same latest date, value, unit and status, the keyboard reaches the values, and at 400 % zoom
// (a 320 px wide window) long words wrap and the page does not scroll sideways. A synthetic series.
import { expect, test, type Page } from '@playwright/test';

// the service worker would answer in place of the routes below
test.use({ serviceWorkers: 'block' });

const point = (id: string, date: string, value: number | null, more: Record<string, unknown> = {}) => ({
	id, date, value, unit: 'mg/dL', printed: value == null ? 'Negative' : `${value} mg/dL`, range: '< 130', ref_low: null, ref_high: 130,
	flag: null as string | null, method: null, loinc: '13457-7', lab: 'LabNorte', src: `src_${id}`, src_label: `LabNorte · ${date} · p1`, status: 'ok' as string | null, ...more
});
// more than a year between the first two, a text result the chart leaves out, and two without a status
const POINTS = [
	point('p1', '2021-02-03', 118.456),
	point('p2', '2023-05-04', 126, { status: 'watch' }),
	point('p3', '2023-08-05', null, { unit: null, status: null }),
	point('p4', '2023-10-06', 141, { status: null, flag: 'H' }),
	point('p5', '2024-02-07', 5, { comparator: '<', printed: '<5 mg/dL', status: 'out' })
];

async function open(page: Page, lang: string, points = POINTS, name = 'LDL-C') {
	// one answer for the three unit systems: the page then shows one unit and no toggle
	await page.route('**/api/profiles/*/trend?**', (route) =>
		route.fulfill({ json: {
			name, alias_group: 'e2e_trend_text', codes: ['LOINC:13457-7'], unit: 'mg/dL', unit_options: ['mg/dL'], points, annotations: [],
			stats: { n: points.length, last_vs_previous_pct: null, rcv_pct: null, exceeds_rcv: null }, limitations: []
		} })
	);
	await page.goto(`/biomarkers?code=ldl_c&lang=${lang}`);
	await expect(page.locator('.inwords')).toBeVisible();
}
const chart = (page: Page) => page.locator('svg[role=group]');
const table = (page: Page) => page.locator('table.vals');

test('the chart name, its last point, the sentences and the table give the same latest result', async ({ page }) => {
	await open(page, 'en');
	const row = table(page).getByRole('row', { name: /2024-02-07/ });
	await expect(row.getByRole('rowheader')).toHaveText('2024-02-07');
	await expect(row.getByRole('cell').first()).toHaveText(/^<5\smg\/dL$/);
	await expect(row.locator('.pill')).toHaveText('Out of range');
	const latest = 'Latest result: <5 mg/dL, 2024-02-07. Status: Out of range.';
	await expect(chart(page)).toHaveAccessibleName(`LDL-C. ${latest} 5 results, from 2021-02-03 to 2024-02-07.`);
	await expect(chart(page).getByRole('button').last()).toHaveAccessibleName('2024-02-07 · <5 mg/dL · Out of range · LabNorte');
	await expect(page.locator('.inwords li')).toHaveText([
		'Latest result: <5 mg/dL, 2024-02-07.',
		'Status: Out of range.',
		'5 results, from 2021-02-03 to 2024-02-07.',
		'No results for more than a year: from 2021-02-03 to 2023-05-04.',
		'1 result is text, not a number. The chart leaves it out; the table has it.'
	]);
});

test("the table has a row per result, rounded as on the chart, with a lab's flag and Unassessed in words", async ({ page }) => {
	await open(page, 'en');
	const rows = table(page).locator('tbody tr');
	await expect(rows).toHaveCount(POINTS.length);
	await expect(chart(page).getByRole('button')).toHaveCount(4);
	await expect(rows.filter({ hasText: '2021-02-03' }).getByRole('cell').first()).toHaveText(/^118\.46\smg\/dL$/);
	await expect(chart(page).getByRole('button').first()).toHaveAccessibleName(/^2021-02-03 · 118\.46 mg\/dL · In range/);
	await expect(rows.filter({ hasText: '2023-08-05' }).locator('.pill')).toHaveText('Unassessed');
	await expect(rows.filter({ hasText: '2023-10-06' }).locator('.pill')).toHaveText("High (lab's flag)");
	await expect(chart(page).getByRole('button', { name: "2023-10-06 · 141 mg/dL · High (lab's flag) · LabNorte" })).toHaveCount(1);
});

test('a number without a unit says so on the header, the sentences and the table', async ({ page }) => {
	await open(page, 'en', [point('n1', '2024-02-07', 5.1, { unit: null, printed: '5.1' })]);
	await expect(page.locator('.kv')).toContainText('(no unit)');
	await expect(page.locator('.inwords li').first()).toHaveText('Latest result: 5.1 (no unit), 2024-02-07.');
	await expect(table(page).locator('tbody td').first()).toContainText('(no unit)');
});

test('the keyboard goes through the points to the table and scrolls it', async ({ page }) => {
	await page.setViewportSize({ width: 320, height: 640 });
	await open(page, 'en');
	const points = chart(page).getByRole('button');
	await points.first().focus();
	for (let i = 1; i < 4; i++) {
		await page.keyboard.press('Tab');
		await expect(points.nth(i)).toBeFocused();
		// the tooltip of a point at the right edge is all on screen
		await expect
			.poll(async () => {
				const tip = await page.getByRole('tooltip').boundingBox();
				return !!tip && tip.width > 0 && tip.x >= 0 && tip.x + tip.width <= 320 && tip.y >= 0 && tip.y + tip.height <= 640;
			})
			.toBe(true);
	}
	await page.keyboard.press('Tab');
	const region = page.getByRole('region', { name: 'Results of LDL-C' });
	await expect(region).toBeFocused();
	await page.keyboard.press('ArrowRight');
	await expect.poll(() => region.evaluate((e) => e.scrollLeft)).toBeGreaterThan(0);
});

for (const [lang, name] of [
	['es', 'Colesterol de lipoproteínas de baja densidad calculado'],
	['de', 'Gesamteisenbindungskapazitätsbestimmung im Serum']
] as const) {
	test(`at 320 px nothing is cut and the page does not scroll sideways (${lang})`, async ({ page }) => {
		await page.setViewportSize({ width: 320, height: 640 });
		await open(page, lang, POINTS.map((p) => (p.id === 'p5' ? { ...p, status: null, flag: 'L' } : p)), name);
		// the app view is the scroll container, so the root alone would not show it
		expect(await page.locator('.view').evaluate((e) => e.scrollWidth - e.clientWidth)).toBeLessThanOrEqual(0);
		expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(320);
		const cut = await page.locator('h1, .kv, .bm .pill, .inwords h3, .inwords li, #tt-table').evaluateAll((els) =>
			els
				.filter((e) => !e.closest('.tscroll'))
				.filter((e) => {
					const range = document.createRange();
					range.selectNodeContents(e);
					const r = range.getBoundingClientRect();
					return r.left < 0 || r.right > window.innerWidth + 0.5;
				})
				.map((e) => e.textContent)
		);
		expect(cut).toEqual([]);
	});
}

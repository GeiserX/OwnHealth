import { expect, test, type Page } from '@playwright/test';

async function trend(page: Page, noRange = false, failDefault = false) {
	await page.route('**/api/profiles/*/trend?*', route => {
		const units = new URL(route.request().url()).searchParams.get('units');
		if (failDefault && units === 'as_reported') return route.fulfill({ status: 500 });
		const si = units === 'si';
		const unit = si ? 'mmol/L' : 'mg/dL';
		const points = [-2, 0.004, 0.0041, si ? 3.4 : 131.5].map((value, i) => ({
			id: '00000000-0000-4000-8000-00000000000' + i, date: '2025-0' + (i + 1) + '-01', src: 'point-' + i, unit, value, lab: i ? 'LabNorte' : null,
			printed: i === 3 ? '3.4 mmol/L' : String(value), flag: i === 3 ? 'H' : null,
			comparator: i === 0 ? '<' : null, range: noRange || i !== 3 ? null : '< 3,36',
			ref_high: noRange || i !== 3 ? null : si ? 3.36 : 130, ref_low: null
		}));
		return route.fulfill({ json: { points, unit, codes: [], annotations: [], limitations: [], stats: {n:3}, name: 'Synthetic', alias_group: 'synthetic' } });
	});
	await page.route('**/api/profiles/*/dashboard?*', route => route.fulfill({ json: { systems: [
		{ key: 'test', markers: [{ alias_group: 'synthetic', src: 'older', date: '2024-01-01', status: 'ok' }] }
	] } }));
	await page.goto('/biomarkers?lang=en&code=synthetic');
	await expect(page.locator('.bm .big')).toBeVisible();
	return page.locator('.bm svg[role=group]');
}

test('03 bounds follow each displayed unit even if the default fails', async ({page}) => {
	await trend(page);
	const range = page.locator('.bm tbody tr').first().locator('td').nth(3);
	await expect(range).toHaveText('< 130');
	await page.getByRole('button', {name: 'mmol/L'}).click();
	await expect(range).toHaveText('< 3.36');
	await page.unrouteAll();
	await trend(page, false, true);
	await expect(range).toHaveText('< 3.36');
});
test('04 small adjacent readings remain distinct', async ({page}) => {
	await trend(page);
	await expect(page.locator('.bm tbody tr').nth(1).locator('td').nth(1)).toContainText('0.0041');
});
test('19 an older assessment cannot override a new flag', async ({page}) => {
	await trend(page);
	await expect(page.locator('.bm .card').first().locator('.flag')).toHaveText('H');
});
test('31 signed values stay inside the plot', async ({page}) => {
	const svg = await trend(page);
	expect(await svg.locator('g[role=button]').first().evaluate(g => {
		const box = (g as SVGGraphicsElement).getBBox();
		return box.y + box.height / 2;
	})).toBeLessThan(256);
});
test('32 a bound starts no line', async ({page}) => {
	const svg = await trend(page);
	await expect(svg.locator('polyline')).toHaveAttribute('points', /^\S+ \S+ \S+$/);
	await expect(svg.getByText('<-2', {exact:true})).toBeVisible();
});
test('54 every source button names the selected quantity', async ({page}) => {
	const svg = await trend(page);
	await expect(svg.locator('g[role=button]').last()).toHaveAccessibleName(/131.5 mg\/dL.*H.*Open source/);
	await page.getByRole('button', {name: 'mmol/L'}).click();
	await expect(svg.locator('g[role=button]').first()).toHaveAccessibleName(/<-2 mmol\/L.*Open source/);
});
test('59 no lab reference caption without bounds', async ({page}) => {
	await trend(page,true);
	await expect(page.locator('.bm')).not.toContainText('lab reference range');
	await page.setViewportSize({width:390,height:844});
	await expect(page.locator('.legend')).not.toContainText('printed range');
});
test('30 canonical review preserves the comparison', async ({page}) => {
	const doc = '00000000-0000-4000-8000-000000000099';
	await page.route('**/api/review?*', route => route.fulfill({json:{ open:1, items:[{
		id:'candidate', kind:'candidate_row', document_id:doc, reasons:[], status:'open',
		payload:{observation:{printed_name:'Synthetic',printed_value:'<5',printed_unit:'mg/L',value_cmp:'<',value_canonical:5,unit_canonical:'mg/L'}}
	}]}}));
	await page.goto('/import-review?lang=en&doc='+doc);
	await expect(page.locator('[data-row=candidate] .c-val')).toHaveAttribute('title','<5 mg/L');
});

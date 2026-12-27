// A FHIR file whose panel holds parts OwnHealth cannot bring in: the upload panel says how many and why
// under the file. The panel is a heading whose results are elsewhere, so nothing is added to Alex's record.
import { Buffer } from 'node:buffer';
import { expect, test } from '@playwright/test';

const part = (text: string, rest: object) => ({ code: { text }, ...rest });
const bundle = {
	resourceType: 'Bundle',
	id: 'synthetic-left-out',
	type: 'collection',
	entry: [
		{ resource: { resourceType: 'Patient', id: 'alex-rivera', name: [{ family: 'Rivera', given: ['Alex'] }], birthDate: '1979-05-14' } },
		{
			resource: {
				resourceType: 'Observation',
				id: 'synthetic-heading',
				status: 'final',
				code: { coding: [{ system: 'http://loinc.org', code: '24323-8' }] },
				subject: { reference: 'Patient/alex-rivera' },
				effectiveDateTime: '2026-05-12T09:00:00+02:00',
				hasMember: [{ reference: 'Observation/synthetic-elsewhere' }],
				component: [
					part('Synthetic result', { dataAbsentReason: { text: 'Muestra hemolizada' } }),
					part('Synthetic trace', { valueSampledData: { origin: { value: 0 }, period: 10, dimensions: 1, data: '1 2 3' } })
				]
			}
		}
	]
};

test('an uploaded FHIR file says which parts of a panel were left out', async ({ page }) => {
	await page.goto('/import-review?lang=en');
	await page.getByRole('button', { name: 'Alex Rivera', exact: true }).click();
	const open = page.getByRole('button', { name: 'Upload', exact: true });
	if ((await open.getAttribute('aria-expanded')) !== 'true') await open.click();
	const panel = page.locator('section.up');
	await panel
		.locator('input[type=file]')
		.first()
		.setInputFiles({ name: 'panel.json', mimeType: 'application/fhir+json', buffer: Buffer.from(JSON.stringify(bundle), 'utf8') });
	await expect(panel.getByRole('row', { name: 'panel.json FHIR Imported' })).toBeVisible({ timeout: 20_000 });
	await expect(panel).toContainText('2 parts left out (no value sent: 1, a type OwnHealth cannot read: 1)');
});

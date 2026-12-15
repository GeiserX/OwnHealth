import { expect, test } from '@playwright/test';
import { Buffer } from 'node:buffer';

test('a daily CSV is previewed before saving, with its source, local day and gaps', async ({ page }) => {
	await page.goto('/wearables?lang=en');
	const section = page.getByRole('region', { name: 'Compare daily wearable values' });
	await section.getByText('Import daily values from CSV', { exact: true }).click();
	const csv = [
		'date,metric,statistic,value,unit,source_id,providers,method_key,method_version,config_digest,timezone,boundary,coverage,sample_count,sensitive',
		'2026-03-29,steps,sum,280,count,Sample phone,apple_health,step-sum,1,null,Europe/Madrid,day,0.5,10,false',
		'2026-03-30,steps,sum,null,count,Sample phone,apple_health,step-sum,1,null,Europe/Madrid,day,null,null,false'
	].join('\n');
	await section.getByLabel('CSV file').setInputFiles({ name: 'sample-steps.csv', mimeType: 'text/csv', buffer: Buffer.from(csv, 'utf8') });
	await expect(section.getByText('Rows in the file: 2. Missing values: 1.')).toBeVisible();
	await expect(section.getByText('Calendar day, midnight to midnight · Europe/Madrid', { exact: true })).toBeVisible();
	await expect(section.getByText('280.00 · count', { exact: true })).toBeVisible();
	await expect(section.getByText('No daily CSV series for this profile yet.')).toBeVisible();
	await section.getByRole('button', { name: 'Save daily values' }).click();
	await expect(section.getByText('Daily values saved.')).toBeVisible();
	await expect(section.getByRole('img', { name: 'Compare daily wearable values · Steps' })).toBeVisible();
	await expect(section.getByText('Imported days with a gap: 1')).toBeVisible();
	await section.getByText('Daily values as a table').click();
	await expect(section.getByRole('cell', { name: 'Missing' })).toBeVisible();
	await page.reload();
	await section.getByLabel('Imported series').selectOption({ label: 'Sample phone · step-sum (1)' });
	await expect(section.getByRole('img', { name: 'Compare daily wearable values · Steps' })).toBeVisible();
	await section.getByText('Import daily values from CSV', { exact: true }).click();
	const many = [csv.split('\n')[0], ...Array.from({ length: 31 }, (_, i) =>
		`2026-01-${String(i + 1).padStart(2, '0')},steps,sum,${i === 30 ? 'null' : '270'},count,Sample watch,apple_health,step-sum,1,null,Europe/Madrid,day,0.5,10,false`
	)].join('\n');
	await section.getByLabel('CSV file').setInputFiles({ name: 'sample-january.csv', mimeType: 'text/csv', buffer: Buffer.from(many, 'utf8') });
	await expect(section.getByText('Rows 1 to 30 of 31')).toBeVisible();
	await section.getByRole('button', { name: 'Next rows' }).click();
	await expect(section.getByText('Rows 31 to 31 of 31')).toBeVisible();
	await expect(section.getByText('Missing · count', { exact: true })).toBeVisible();
});

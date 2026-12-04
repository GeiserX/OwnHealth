// The Medications screen closes an open form when the person switches profile, so a medicine typed for
// one person is never saved to another. Demo household: Alex has current medicines, Lucía has none.
import { expect, test } from '@playwright/test';

// The check is that no form survives the switch: a form that is gone cannot save its draft anywhere.
test('switching profile closes the open medicine forms', async ({ page }) => {
	await page.goto('/drug-check?lang=en');
	const current = page.locator('section[aria-labelledby="med-current"]');
	const sub = page.locator('.ph .sub');
	await expect(current.locator('.medrow').first()).toBeVisible();

	// a medicine typed for Alex, then Lucía: the form closes, and a new one on Lucía starts empty
	await current.getByRole('button', { name: 'Add by hand' }).click();
	await current.getByRole('form', { name: 'Add by hand' }).getByLabel('Medicine or supplement').fill('Synthetic draft for Alex');
	await page.getByRole('button', { name: 'Lucía Rivera', exact: true }).click();
	await expect(sub).toContainText('Lucía Rivera');
	await expect(current.getByRole('form')).toHaveCount(0);
	await expect(current.getByRole('button', { name: 'Add by hand' })).toHaveAttribute('aria-expanded', 'false');
	await current.getByRole('button', { name: 'Add by hand' }).click();
	await expect(current.getByRole('form', { name: 'Add by hand' }).getByLabel('Medicine or supplement')).toHaveValue('');
	await current.getByRole('button', { name: 'Add by hand' }).click();

	// "No longer taken" opened on Alex's medicine stays closed after a trip to Lucía and back
	await page.getByRole('button', { name: 'Alex Rivera', exact: true }).click();
	await expect(sub).toContainText('Alex Rivera');
	const row = current.locator('.medrow').first();
	await row.getByRole('button', { name: 'No longer taken' }).click();
	await expect(row.getByRole('form', { name: 'No longer taken' })).toBeVisible();
	await page.getByRole('button', { name: 'Lucía Rivera', exact: true }).click();
	await expect(sub).toContainText('Lucía Rivera');
	await page.getByRole('button', { name: 'Alex Rivera', exact: true }).click();
	await expect(sub).toContainText('Alex Rivera');
	await expect(current.locator('.medrow').first()).toBeVisible();
	await expect(current.getByRole('form')).toHaveCount(0);

	// "Correct" opened on Alex's medicine also stays closed after a trip to Lucía and back
	await row.getByRole('button', { name: 'Correct', exact: true }).click();
	await expect(row.getByRole('form', { name: 'Correct', exact: true })).toBeVisible();
	await page.getByRole('button', { name: 'Lucía Rivera', exact: true }).click();
	await expect(sub).toContainText('Lucía Rivera');
	await page.getByRole('button', { name: 'Alex Rivera', exact: true }).click();
	await expect(sub).toContainText('Alex Rivera');
	await expect(current.locator('.medrow').first()).toBeVisible();
	await expect(current.getByRole('form')).toHaveCount(0);
});

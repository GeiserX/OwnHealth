// The Medications screen speaks the reader's language: a gene result under a current medicine, the drug
// check and the Genome screen name the phenotype in Spanish (the gene symbol as is), and a course that
// ended reads "Terminado", never "Suspendido". English keeps CPIC's own terms. Demo household, Alex.
import { expect, test } from '@playwright/test';

test('Medications names the gene result and the ended course in Spanish', async ({ page }) => {
	await page.goto('/drug-check?lang=es');
	const current = page.locator('section[aria-labelledby=med-current]');
	await expect(current.locator('a.pill', { hasText: 'SLCO1B1 · Función disminuida' })).toBeVisible();
	await expect(current).not.toContainText('Decreased Function');
	const history = page.locator('section[aria-labelledby=med-history]');
	await expect(history).toContainText('Terminado');
	await expect(history).not.toContainText('Suspendido');
});

test('the drug check and the Genome screen name the phenotype in Spanish', async ({ page }) => {
	await page.goto('/drug-check?lang=es&drug=clopidogrel');
	const gene = page.locator('section.card', { hasText: 'CYP2C19' }).first();
	await expect(gene).toContainText('Metabolizador intermedio');
	await expect(gene).toContainText('CYP2C19 Metabolizador intermedio (genotipo)');
	await expect(gene).not.toContainText('Intermediate Metabolizer');
	await page.goto('/genome?lang=es');
	await expect(page.locator('main')).toContainText('Metabolizador intermedio');
	await expect(page.locator('main')).not.toContainText('Intermediate Metabolizer');
});

test('English keeps the CPIC terms and says the course ended', async ({ page }) => {
	await page.goto('/drug-check?lang=en');
	await expect(page.locator('section[aria-labelledby=med-current] a.pill', { hasText: 'SLCO1B1 · Decreased Function' })).toBeVisible();
	const history = page.locator('section[aria-labelledby=med-history]');
	await expect(history).toContainText('Ended');
	await expect(history).not.toContainText('Stopped');
});

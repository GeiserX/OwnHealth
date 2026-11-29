// The Medications screen speaks the reader's language: a gene result under a current medicine, the drug
// check and the Genome screen name the phenotype in Spanish (the gene symbol as is), a course that ended
// reads "Terminado", never "Suspendido", and a supplement kept for next winter reads "En pausa" on its
// group and its live line. English keeps CPIC's own terms, and on the home page its short form
// ("SLCO1B1 DF"). Demo household, Alex.
import { expect, test } from '@playwright/test';

test('Medications names the gene result and the ended course in Spanish', async ({ page }) => {
	await page.goto('/drug-check?lang=es');
	const current = page.locator('section[aria-labelledby=med-current]');
	await expect(current.locator('a.pill', { hasText: 'SLCO1B1 · Función disminuida' })).toBeVisible();
	await expect(current).not.toContainText('Decreased Function');
	const history = page.locator('section[aria-labelledby=med-history]');
	await expect(history).toContainText('Terminado');
	await expect(history).not.toContainText('Suspendido');
	// Alex kept his winter vitamin D3: its group and its live version both read paused, never ended
	const vitD = history.locator('.medrow', { hasText: 'Vitamina D3' });
	await expect(vitD.locator('.pill')).toHaveText('En pausa');
	await expect(vitD.locator('li').first()).toContainText('En pausa');
	await expect(vitD).not.toContainText('Terminado');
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

test('the home page names the gene result in words in Spanish and keeps the CPIC short form in English', async ({ page }) => {
	await page.goto('/?lang=es');
	const badge = page.locator('.meds .pgx').first();
	await expect(badge).toHaveText('SLCO1B1 Función disminuida');
	await expect(badge).toHaveAttribute('title', /^SLCO1B1 Función disminuida · CPIC A · /);
	await expect(page.locator('span.chip', { hasText: 'CYP2C19 *1/*2 Metabolizador intermedio' })).toBeVisible();
	await expect(page.locator('span.chip', { hasText: /\bIM$/ })).toHaveCount(0);
	await page.goto('/?lang=en');
	await expect(page.locator('.meds .pgx').first()).toHaveText('SLCO1B1 DF');
	await expect(page.locator('span.chip', { hasText: 'CYP2C19 *1/*2 IM' })).toBeVisible();
});

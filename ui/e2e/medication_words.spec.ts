// The Medications screen speaks the reader's language: a gene result under a current medicine, the drug
// check and the Genome screen name the phenotype in Spanish (the gene symbol as is), a course that ended
// reads "Terminado", never "Suspendido", and a supplement kept for next winter reads "En pausa" on its
// group and its live line. English keeps CPIC's own terms, and on the home page its short form
// ("SLCO1B1 DF"). Demo household, Alex.
import { expect, test, type Page } from '@playwright/test';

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
	await page.goto('/drug-check?lang=es');
	await page.getByRole('textbox', { name: 'Nombre del fármaco, por ejemplo clopidogrel' }).fill('clopidogrel');
	await page.getByRole('textbox', { name: 'Nombre del fármaco, por ejemplo clopidogrel' }).press('Enter');
	const gene = page.locator('section.card', { hasText: 'CYP2C19' }).first();
	await expect(gene).toContainText('Metabolizador intermedio');
	await expect(gene).toContainText('CYP2C19 Metabolizador intermedio (genotipo)');
	await expect(gene).not.toContainText('Intermediate Metabolizer');
	await page.goto('/genome?lang=es');
	await expect(page.locator('main')).toContainText('Metabolizador intermedio');
	// the page also quotes the genome file, in the file's own language: only our words are Spanish
	await expect(page.locator('.gsrc').first()).toBeVisible();
	const ours = await page.locator('main').evaluate((main) => {
		const copy = main.cloneNode(true) as HTMLElement;
		for (const quoted of copy.querySelectorAll('.gsrc')) quoted.remove();
		return copy.textContent ?? '';
	});
	expect(ours).toContain('Metabolizador intermedio');
	expect(ours).not.toContain('Intermediate Metabolizer');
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

async function addKeptSupplement(page: Page, origin: string, name: string, started: string, stopped?: string) {
	const response = await page.request.post('/api/profiles/alex/records/medication', {
		headers: { Origin: origin },
		data: { name, kind: 'supplement', med_status: 'stopped', decision: 'keep', started, stopped }
	});
	expect(response.status(), await response.text()).toBe(201);
}

const day = (offset: number) => new Date(Date.now() + offset * 86_400_000).toISOString().slice(0, 10);

test('History uses the same dates as Current and Supplements for kept courses', async ({ page, baseURL }) => {
	await page.setViewportSize({ width: 390, height: 844 });
	const taking = 'Synthetic supplement with a planned stop';
	const later = 'Synthetic supplement starting next month';
	await addKeptSupplement(page, baseURL!, taking, day(-30), day(60));
	await addKeptSupplement(page, baseURL!, later, day(30), day(60));

	await page.goto('/drug-check?lang=en');
	const current = page.locator('section[aria-labelledby="med-current"]');
	const history = page.locator('section[aria-labelledby="med-history"]');
	const supplements = page.locator('section[aria-labelledby="med-supp"]');
	await expect(current.getByText(taking, { exact: true })).toBeVisible();
	await expect(current.getByText(later, { exact: true })).toHaveCount(0);
	await expect(supplements.locator('.row', { hasText: taking }).locator('.pill')).toHaveText('Taking');
	await expect(supplements.locator('.row', { hasText: later }).locator('.pill')).toHaveText('Starts later');

	const currentVersion = history.locator('.medrow', { hasText: taking }).locator('li');
	const laterGroup = history.locator('.medrow', { hasText: later });
	await expect(currentVersion).toBeVisible();
	await expect(laterGroup.locator('.pill')).toHaveText('Starts later');
	expect.soft(await currentVersion.innerText()).not.toMatch(/On hold|Ended/);
	const laterDetails = await laterGroup.locator('li').innerText();
	expect.soft(laterDetails).toContain('Starts later');
	expect(laterDetails).not.toContain('On hold');
});

test('Timeline Records keeps the missing date when a kept supplement is on hold', async ({ page, baseURL }) => {
	await page.setViewportSize({ width: 390, height: 844 });
	const name = 'Synthetic supplement with an unknown end date';
	await addKeptSupplement(page, baseURL!, name, day(-30));

	await page.goto('/drug-check?lang=en');
	const history = page.locator('section[aria-labelledby="med-history"]');
	const version = history.locator('.medrow', { hasText: name }).locator('li');
	await expect(version).toContainText('On hold');
	await expect(version).toContainText('end date unknown');
	await expect(page.locator('section[aria-labelledby="med-supp"] .row', { hasText: name }).locator('.pill')).toHaveText('On hold');

	for (const [lang, heading, status] of [
		['es', 'Registros', 'En pausa, fin desconocido'],
		['en', 'Records', 'On hold, end date unknown']
	]) {
		await page.goto(`/timeline?lang=${lang}`);
		const records = page.locator('.card', { has: page.getByRole('heading', { name: heading, level: 3 }) });
		const row = records.locator('.p2row', { hasText: name });
		await expect(row.getByText(name, { exact: true })).toBeVisible();
		await row.scrollIntoViewIfNeeded();
		expect.soft(await row.innerText()).toContain(status);
	}
});

for (const { lang, plannedStart, plannedEnd, pastStart, pause, unknownEnd, unknown, recordsHeading, ongoing } of [
	{ lang: 'en', plannedStart: 'Planned start of', plannedEnd: 'Planned end of', pastStart: 'started', pause: 'On hold', unknownEnd: 'end date unknown', unknown: 'unknown', recordsHeading: 'Records', ongoing: 'ongoing' },
	{ lang: 'es', plannedStart: 'Inicio previsto de', plannedEnd: 'Fin previsto de', pastStart: 'Inicio de', pause: 'En pausa', unknownEnd: 'fin desconocido', unknown: 'desconocido', recordsHeading: 'Registros', ongoing: 'en curso' }
]) {
	test(`Timeline and History show planned dates and an undated pause in ${lang} on a phone`, async ({ page, baseURL }) => {
		await page.setViewportSize({ width: 390, height: 844 });
		const taking = `Synthetic course ${lang.toUpperCase()} A`;
		const later = `Synthetic course ${lang.toUpperCase()} B`;
		const paused = `Synthetic course ${lang.toUpperCase()} C`;
		const started = day(-30);
		for (const data of [
			{ name: taking, started, stopped: day(60) },
			{ name: later, started: day(30), stopped: day(60) },
			{ name: paused, started, med_status: 'on_hold' }
		]) {
			const response = await page.request.post('/api/profiles/alex/records/medication', {
				headers: { Origin: baseURL! },
				data
			});
			expect(response.status(), await response.text()).toBe(201);
		}

		await page.goto(`/timeline?lang=${lang}`);
		const events = page.locator('.ev .t1');
		await expect(events.getByText(lang === 'en' ? `${taking} ${pastStart}` : `${pastStart} ${taking}`, { exact: true })).toBeVisible();
		await expect.soft(events.getByText(`${plannedStart} ${later}`, { exact: true })).toBeVisible({ timeout: 2000 });
		for (const name of [taking, later]) {
			await expect.soft(events.getByText(`${plannedEnd} ${name}`, { exact: true })).toBeVisible({ timeout: 2000 });
		}
		const course = page.locator('.llist > li', { hasText: paused });
		await expect(course).toBeVisible();
		expect.soft(await course.locator('.lseg .num').innerText()).toBe(`${started} – ${unknown}`);
		const records = page.locator('.card', { has: page.getByRole('heading', { name: recordsHeading, level: 3 }) });
		const row = records.locator('.p2row', { hasText: paused });
		await expect(row).toBeVisible();
		expect.soft(await row.innerText()).toContain(`${pause}, ${unknownEnd}`);

		await page.goto(`/drug-check?lang=${lang}`);
		const version = page.locator('section[aria-labelledby="med-history"] .medrow', { hasText: paused }).locator('li');
		await expect(version).toContainText(pause);
		const text = await version.innerText();
		expect.soft(text).toContain(unknownEnd);
		expect(text).not.toContain(ongoing);
	});
}

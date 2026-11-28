// The summary cards of Import & review say what their number counts, in en and es: the open items each
// channel left for a person, and the inbox mail held in quarantine. Apple Health files nothing for
// review, so its card shows no number. The agent card names its channel in words, not as a token scope.
// The weekly ClinVar check, which the app adds by itself once a household has a genome, is no inbox a
// person set up: the inbox card does not count it. The ClinVar source is seeded with psql into the
// database serve.sh made, switched off and failing, then removed; the card reads the same with it.
import { expect, test, type Page } from '@playwright/test';
import { execFileSync } from 'node:child_process';

const db = process.env.OWNHEALTH_E2E_DB ?? '';

/** One statement in the test database; the first line of its answer. */
function sql(q: string): string {
	return execFileSync('docker', ['exec', 'ownhealth-testpg', 'psql', '-U', 'postgres', '-d', db, '-qAtc', q], { encoding: 'utf8' }).trim();
}

function collectPageErrors(page: Page): string[] {
	const errors: string[] = [];
	page.on('pageerror', (e) => errors.push(e.message));
	return errors;
}

const WORDS = {
	en: { counted: ['Lab reports', 'FHIR / IPS', 'OwnGenome', 'Agent proposals'], apple: 'Apple Health', agent: 'Agent proposals', agentSub: 'sent by agents over MCP', review: 'to review', held: 'in quarantine' },
	es: { counted: ['Informes de laboratorio', 'FHIR / IPS', 'OwnGenome', 'Propuestas de agentes'], apple: 'Apple Health', agent: 'Propuestas de agentes', agentSub: 'enviadas por agentes vía MCP', review: 'por revisar', held: 'en cuarentena' }
} as const;

for (const lang of ['en', 'es'] as const) {
	test(`each Import & review card says what its number counts (${lang})`, async ({ page }) => {
		const errors = collectPageErrors(page);
		expect(db, 'the config names the database').not.toBe('');
		const w = WORDS[lang];
		await page.goto(`/import-review?lang=${lang}`);
		await page.evaluate(() => localStorage.setItem('oh.profile', 'alex'));
		await page.reload();
		const inbox = page.locator('.inbox a.ib[href="/inbox"]');
		const line = inbox.locator('.ibs');
		// the demo household's own sources (its mailbox, folder and Nightscout), before the ClinVar check exists
		await expect(line).toHaveText(lang === 'en' ? /^\d+ sources?/ : /^\d+ or[ií]gen(es)?/);
		const before = (await line.textContent())?.trim();
		const clinvar = sql(
			`insert into source (household_id, kind, label, poll_seconds, enabled, consecutive_failures) select household_id, 'clinvar', 'ClinVar', 604800, false, 2 from profile where slug = 'alex' returning id`
		);
		expect(clinvar).toMatch(/^[0-9a-f-]{36}$/);
		try {
			await page.reload();
			const card = (title: string) => page.locator('.inbox .ib').filter({ has: page.getByText(title, { exact: true }) });
			for (const title of w.counted) {
				const c = card(title);
				await expect(c).toHaveCount(1);
				await expect(c.locator('.c')).toHaveText(/^\d+$/);
				await expect(c.locator('.cw')).toHaveText(w.review);
			}
			// nothing from an Apple Health export waits for review: no number that always reads 0
			await expect(card(w.apple)).toHaveCount(1);
			await expect(card(w.apple).locator('.c')).toHaveCount(0);
			await expect(card(w.agent)).toContainText(w.agentSub);
			await expect(page.locator('.inbox')).not.toContainText('write:propose');
			// the same sources, and no ClinVar check counted as one or as failing; the number is the held mail, and says so
			await expect(line).toHaveText(before ?? '');
			await expect(inbox.locator('.c')).toHaveText(/^\d+$/);
			await expect(inbox.locator('.cw')).toHaveText(w.held);
			await expect(page.locator('body')).not.toContainText(/i2_\w+|fu_\w+/);
		} finally {
			sql(`delete from source where id = '${clinvar}'`);
		}
		expect(errors).toEqual([]);
	});
}

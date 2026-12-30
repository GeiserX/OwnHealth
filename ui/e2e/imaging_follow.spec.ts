// How the Imaging page follows an import whose job says `failed`, with the import and job answers mocked. Nothing is
// written to the demo household. Not in imaging.spec.ts: that file runs in serial mode, where a test that fails keeps
// every later one from running.
import { Buffer } from 'node:buffer';
import { expect, test, type Page } from '@playwright/test';

const ID = 424220;
const FAILED_JOB = 'Reading the disc failed:';
const NO_ANSWER = 'synthetic failure of the question';
/** After so many questions in a row without an answer the page stops asking (IMPORT_POLL in logic/imaging.ts). */
const TRIES = 150;

type State = 'running' | 'failed' | 'done' | 'dead';

/** The Imaging page with one disc on its way, whose job answers `now.state`, or an error while `now.refuses`. */
async function follow(page: Page) {
	const now = { state: 'running' as State, refuses: false, asked: 0, refused: 0 };
	await page.route((u) => u.pathname === '/api/imaging/import', (route) => route.fulfill({ json: { files: 1, duplicate: false, job_id: ID } }));
	// other parts of the app read /api/jobs too; only this upload's job counts
	await page.route((u) => u.pathname === '/api/jobs' && u.searchParams.get('ids') === String(ID), (route) => {
		now.asked++;
		if (now.refuses) {
			now.refused++;
			return route.fulfill({ status: 500, json: { detail: { code: 'synthetic', message: NO_ANSWER } } });
		}
		return route.fulfill({ json: { jobs: [{
			id: ID, kind: 'import.dicom', state: now.state, attempts: 1, max_attempts: 3, last_error: null,
			result: now.state === 'done' ? { imported: 3 } : null,
			created_at: '2026-11-24T10:00:00Z', finished_at: now.state === 'done' ? '2026-11-24T10:00:05Z' : null, profile_id: null
		}] } });
	});
	await page.goto('/imaging?lang=en');
	const banner = page.getByRole('status');
	// the page never reads the file
	await page.locator('input[type=file][accept]').setInputFiles({ name: 'disc.zip', mimeType: 'application/zip', buffer: Buffer.from('PK', 'utf8') });
	await expect(banner).toContainText('Upload kept: 1 file');
	return { now, banner };
}

for (const end of ['done', 'dead', 'failed'] as const) {
	test(`a disc whose job says failed shows that at once and then its final answer: ${end}`, async ({ page }) => {
		const { now, banner } = await follow(page);
		// the state of the job at each time the page read the review total
		const totals: string[] = [];
		page.on('request', (r) => { if (new URL(r.url()).pathname === '/api/me') totals.push(now.state); });
		now.state = 'failed';
		await expect(banner).toContainText(FAILED_JOB);
		const before = now.asked;
		now.state = end;
		await expect.poll(() => now.asked, { timeout: 15_000 }).toBeGreaterThan(before + (end === 'failed' ? 2 : 0));
		if (end === 'failed') {
			await expect(banner).toContainText(FAILED_JOB);
			return;
		}
		// the total is read when the item of the failure can be in it
		await expect.poll(() => totals).toContain(end);
		if (end === 'done') await expect(banner).not.toContainText(FAILED_JOB);
		else await expect(banner).toContainText(FAILED_JOB);
	});
}

test('a disc that failed still says so when the page gets no more answers about it', async ({ page }) => {
	test.setTimeout(120_000);
	await page.clock.install();
	const { now, banner } = await follow(page);
	now.state = 'failed';
	await expect(banner).toContainText(FAILED_JOB);
	now.refuses = true;
	// five minutes of questions, each one 2 s after the answer before it
	for (const end = Date.now() + 60_000; now.refused < TRIES && Date.now() < end; ) {
		await page.clock.runFor(2000);
		await new Promise((resolve) => setTimeout(resolve, 10)); // the answer reaches the page, which then sets its next timer
	}
	expect(now.refused).toBe(TRIES);
	// the error of the question is on screen beside the failure, and does not replace it
	await expect(banner).toContainText(NO_ANSWER);
	await expect(banner).toContainText(FAILED_JOB);
});

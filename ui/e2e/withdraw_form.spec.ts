// Import & review: the form to withdraw a document, and the reason typed in it, belong to the document that was open.
import { expect, test, type Page } from '@playwright/test';
import { buildTask, type TaskItem } from '../tests/fixtures/review_grouping';
import { routeTask } from './review_grouping_routes';

const task = buildTask('A');
const other = buildTask('B');

/** What the page sends to withdraw the first document waits for its answer. */
async function heldWithdrawal(page: Page) {
	const held = { arrived: 0, answer: () => {} };
	const answered = new Promise<void>((done) => (held.answer = done));
	await page.route(`**/api/documents/${task.documentId}/retract`, async (route) => {
		held.arrived++;
		await answered;
		return route.fulfill({ json: { document_id: task.documentId, status: 'retracted' } });
	});
	return held;
}

test('the form to withdraw a document closes when another document opens, and the reason goes with it', async ({ page }) => {
	await routeTask(page, task, other);
	const sent: { path: string; reason: unknown }[] = [];
	await page.route('**/api/documents/*/retract', (route) => {
		const path = new URL(route.request().url()).pathname;
		sent.push({ path, reason: (route.request().postDataJSON() as { reason: unknown }).reason });
		return route.fulfill({ json: { document_id: path.split('/')[3], status: 'retracted' } });
	});
	await page.goto(`/import-review?profile=alex&lang=en&doc=${task.documentId}`);
	const reject = page.getByRole('button', { name: 'Reject document', exact: true });
	const reason = page.getByRole('textbox', { name: 'Reason', exact: true });
	await reject.click();
	await reason.fill('Synthetic reason for the first document');

	await page.getByRole('combobox', { name: 'Document', exact: true }).selectOption(other.documentId);
	await expect(page.locator(`[data-row="${other.rows[0].item.id}"]`)).toBeVisible();
	await expect(reason).toHaveCount(0);

	// opened again, it asks for a reason for this document
	await reject.click();
	await expect(reason).toHaveValue('');
	const withdraw = page.getByRole('group', { name: /^Withdraw / }).getByRole('button', { name: 'Reject document', exact: true });
	await expect(withdraw).toBeDisabled();
	await reason.fill('Synthetic reason for the second document');
	await withdraw.click();
	await expect.poll(() => sent).toEqual([{ path: `/api/documents/${other.documentId}/retract`, reason: 'Synthetic reason for the second document' }]);
});

test('the answer to a withdrawal that comes late leaves the form of the document opened since', async ({ page }) => {
	await routeTask(page, task, other);
	const held = await heldWithdrawal(page);
	await page.goto(`/import-review?profile=alex&lang=en&doc=${task.documentId}`);
	const reject = page.getByRole('button', { name: 'Reject document', exact: true });
	const reason = page.getByRole('textbox', { name: 'Reason', exact: true });
	const withdraw = page.getByRole('group', { name: /^Withdraw / }).getByRole('button', { name: 'Reject document', exact: true });
	await reject.click();
	await reason.fill('Synthetic reason for the first document');
	await withdraw.click();
	await expect.poll(() => held.arrived).toBe(1);

	await page.getByRole('combobox', { name: 'Document', exact: true }).selectOption(other.documentId);
	await expect(page.locator(`[data-row="${other.rows[0].item.id}"]`)).toBeVisible();
	await expect(reason).toHaveCount(0);
	await reject.click();
	await reason.fill('Synthetic reason for the second document');
	await expect(withdraw).toBeDisabled();

	// the button works again once the page took the answer
	held.answer();
	await expect(withdraw).toBeEnabled();
	await expect(reason).toHaveValue('Synthetic reason for the second document');
	expect(new URL(page.url()).searchParams.get('doc')).toBe(other.documentId);
});

test('a copy that is withdrawn closes its own question, also when another document is open by then', async ({ page }) => {
	const server = await routeTask(page, task, other);
	const copies = [task, other].map((of, n) => ({
		id: `5e0d4c0${n}-0000-4000-8000-000000000000`, kind: 'near_duplicate', status: 'open', document_id: of.documentId, reasons: [], row_conf: 1,
		payload: { same_as: '5e0d44a1-0000-4000-8000-c00000000000', pages: 1 }
	}));
	for (const copy of copies) server.rows.set(copy.id, copy as unknown as TaskItem);
	const held = await heldWithdrawal(page);
	await page.goto(`/import-review?profile=alex&lang=en&doc=${task.documentId}`);
	await page.getByRole('button', { name: 'Reject this copy', exact: true }).click();
	await page.getByRole('button', { name: 'Yes, retract it', exact: true }).click();
	await expect.poll(() => held.arrived).toBe(1);

	await page.getByRole('combobox', { name: 'Document', exact: true }).selectOption(other.documentId);
	await expect(page.locator(`[data-row="${other.rows[0].item.id}"]`)).toBeVisible();
	await expect(page.getByRole('button', { name: 'Reject this copy', exact: true })).toBeVisible();

	held.answer();
	await expect.poll(() => server.decisions).toEqual([{ id: copies[0].id, action: 'dismiss', edits: null }]);
});

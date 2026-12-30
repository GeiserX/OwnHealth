// Import & review: rows that wait for the same printed unit are previewed, confirmed and accepted in separate steps.
import { expect, test, type Page } from '@playwright/test';
import { buildTask, scoreTask, type TaskItem } from '../tests/fixtures/review_grouping';
import { routeTask, type TaskServer } from './review_grouping_routes';

const task = buildTask('A');
const other = buildTask('B');
const idOf = (name: string) => task.rows.find((r) => (r.item.payload.observation as { printed_name: string }).printed_name === name)!.item.id;
const url = `/import-review?profile=alex&lang=en&doc=${task.documentId}`;
/** What each accept of the group has to send: the confirmed unit, that no other row is for its test and time, and the token, the kind and the day that the page showed. */
const wire = (...names: string[]) => names.map((name) => ({ id: idOf(name), body: { edits: { unit_ucum: 'mg/dL' }, kind: 'candidate_row', day: '2026-03-11', seen: task.rows.find((r) => r.item.id === idOf(name))!.item.seen, alone: true, as: expect.any(String) } }));

const groupOf = (page: Page, printed: string) => page.getByTestId('unit-group').filter({ hasText: `“${printed}”` });
const results = (page: Page) => page.getByTestId('unit-group-result');
const row = (page: Page, name: string) => page.locator(`[data-row="${idOf(name)}"]`);
const own = (page: Page, name: string) => row(page, name).getByRole('button', { name: `Accept ${name}`, exact: true });

/** Opens the group of a unit, takes rows out and confirms the unit. Returns the group. */
async function confirmUnit(page: Page, printed: string, unit: string, without: string[] = []) {
	const group = groupOf(page, printed);
	await group.getByRole('button', { name: 'Decide together' }).click();
	for (const name of without) await group.getByRole('checkbox', { name: `Include ${name}` }).uncheck();
	await group.getByRole('textbox').fill(unit);
	await group.getByRole('button', { name: 'Confirm the unit' }).click();
	return group;
}

/** A promise and its release, to keep an answer back. */
function gate() {
	let release!: () => void;
	const held = new Promise<void>((resolve) => { release = resolve; });
	return { held, release };
}

/** Whatever the page was about to send has arrived once this request, made after it, is answered. */
const settled = (page: Page) => page.evaluate(async () => { await fetch('/readyz'); await fetch('/readyz'); });

/** Every row that the answer key keeps pending is still open. */
function pendingStayOpen(server: TaskServer) {
	expect(task.rows.filter((r) => r.unit === null && server.rows.get(r.item.id)?.status !== 'open').map((r) => r.item.id)).toEqual([]);
}

test('one unit is confirmed once, and only the rows a person kept are accepted', async ({ page }) => {
	const server = await routeTask(page, task);
	await page.goto(url);
	const group = groupOf(page, 'mg/dI');
	await expect(group).toContainText('6 rows of this report wait for the same unit');
	await group.getByRole('button', { name: 'Decide together' }).click();

	// the preview: every row with its day and its printed text, and the rows that stay out with their reason
	const line = (name: string) => group.getByRole('row').filter({ has: page.getByRole('rowheader', { name, exact: true }) });
	await expect(group.locator('tbody tr')).toHaveCount(6);
	await expect(line('Glucose')).toContainText('92 mg/dI');
	await expect(line('Glucose')).toContainText('2026-03-11');
	await expect(group.getByRole('checkbox', { name: 'Include Glucose · 92 mg/dI · 2026-03-11', exact: true })).toBeChecked();
	await expect(group).toContainText('5 rows with this unit stay out');
	await expect(group.getByRole('listitem').filter({ hasText: 'Total cholesterol' })).toContainText('Conflicts with a value already recorded');
	await expect(group.getByRole('listitem').filter({ hasText: 'free text' })).toContainText('Untrusted text detected');
	const unit = group.getByRole('textbox');
	await unit.fill('mg/dL');
	await expect(line('Glucose')).toContainText('92 mg/dL');

	// the paper prints g/dL for this one, so it is taken out
	await group.getByRole('checkbox', { name: 'Include Albumin' }).uncheck();
	await expect(line('Albumin')).toContainText('stays pending');

	// the confirmation stores nothing, and it holds only for the unit that was confirmed
	const accept = group.getByRole('button', { name: 'Accept 5 values' });
	await expect(accept).toHaveCount(0);
	await unit.press('Enter');
	await expect(group.getByRole('status')).toContainText('This is not saved');
	await expect(accept).toBeEnabled();
	await unit.fill('g/dL');
	await expect(accept).toHaveCount(0);
	await unit.fill('mg/dL');
	await expect(accept).toBeEnabled();
	await settled(page);
	expect([server.reads, server.accepts, server.decisions]).toEqual([[], [], []]);

	// meanwhile one row changes, one is decided elsewhere, and the server refuses another
	const calcium = server.rows.get(idOf('Calcium')) as TaskItem;
	server.rows.set(calcium.id, { ...calcium, payload: { ...calcium.payload, observation: { ...(calcium.payload.observation as object), printed_value: '8.4', value_num: '8.4' } } });
	server.rows.set(idOf('Urea'), { ...server.rows.get(idOf('Urea'))!, status: 'accepted' });
	server.answers.set(idOf('Uric acid'), { status: 422, code: 'synthetic' });
	await accept.click();

	const result = results(page);
	await expect(result).toBeFocused();
	await expect(result).toContainText('2 rows accepted');
	await expect(result).toContainText('3 rows need another look');
	await expect(result.getByRole('listitem').filter({ hasText: 'Calcium · 9.4 mg/dI · 2026-03-11' })).toContainText('It changed after you confirmed');
	await expect(result.getByRole('listitem').filter({ hasText: 'Urea' })).toContainText('no longer among the open rows');
	await expect(result.getByRole('listitem').filter({ hasText: 'Uric acid' })).toContainText('Synthetic refusal');
	expect(server.accepts).toEqual(wire('Glucose', 'Creatinine', 'Uric acid'));
	expect(server.decisions.map((d) => d.id)).toEqual([idOf('Glucose'), idOf('Creatinine')]);
	expect(scoreTask(task, server.decisions).wrong).toEqual([]);
	pendingStayOpen(server);

	// every other row still waits, and what stayed needs a new confirmation
	for (const name of ['Albumin', 'Calcium', 'Uric acid', 'Total cholesterol', 'Triglycerides', 'HDL cholesterol', 'Iron', 'Note'])
		await expect(row(page, name)).toBeVisible();
	await expect(row(page, 'Glucose')).toHaveCount(0);
	await expect(group.getByRole('button', { name: 'Confirm the unit' })).toBeVisible();
	await expect(group.getByRole('button', { name: /^Accept / })).toHaveCount(0);
});

test('every row has its one outcome, which outlives a failed reload and the next report', async ({ page }) => {
	const server = await routeTask(page, task, other);
	await page.goto('/import-review?profile=alex&lang=en');
	const group = await confirmUnit(page, 'mg/dI', 'mg/dL', ['Albumin']);
	server.answers.set(idOf('Glucose'), { status: 409, code: 'review_item_changed' });
	server.answers.set(idOf('Creatinine'), { status: 409, code: 'date_order_unanswered' });
	server.answers.set(idOf('Uric acid'), { status: 409, code: 'earlier_result_changed' });
	server.answers.set(idOf('Calcium'), 'lost');
	const reload = gate();
	server.hold.list = reload.held;
	server.listFails = 500;
	await group.getByRole('button', { name: 'Accept 5 values' }).click();

	const result = results(page);
	const complete = async () => {
		await expect(result).toHaveCount(1);
		await expect(result).toContainText('1 row accepted');
		await expect(result).toContainText('Synthetic report A.svg');
		await expect(result.getByRole('listitem')).toHaveCount(4);
		for (const [name, said] of [['Glucose', 'It changed after you confirmed'], ['Creatinine', 'Choose the date order'], ['Uric acid', 'The saved result has changed since this card was made, so nothing was stored'], ['Calcium', 'No clear answer']])
			await expect(result.getByRole('listitem').filter({ hasText: name })).toContainText(said);
	};
	await complete();
	await expect(result).toBeFocused();

	// the reload fails: the list goes, the result stays
	reload.release();
	const retry = page.getByRole('button', { name: 'Retry' });
	await expect(retry).toBeVisible();
	await complete();

	// report A is settled elsewhere, so the page opens report B, and the result still names report A
	server.listFails = 0;
	for (const r of task.rows) server.rows.set(r.item.id, { ...r.item, status: 'accepted' });
	await retry.click();
	await expect(page.locator(`[data-row="${other.rows[0].item.id}"]`)).toBeVisible();
	await complete();

	// nothing was sent a second time, and the person closes the result
	expect(server.accepts).toEqual(wire('Glucose', 'Creatinine', 'Uric acid', 'Calcium', 'Urea'));
	await result.getByRole('button', { name: 'Close' }).click();
	await expect(result).toHaveCount(0);
	await expect(page.locator('#main')).toBeFocused();
});

test('a quick second click sends nothing, the old rows take no accept, and a second group keeps the first result', async ({ page }) => {
	const server = await routeTask(page, task);
	await page.goto(url);
	const box = row(page, 'Uric acid').getByRole('checkbox');
	const selected = page.getByRole('button', { name: /^Accept selected/ });
	const bulk = page.getByRole('button', { name: /^Accept the rows that pass every check/ });
	await box.check();
	const group = await confirmUnit(page, 'mg/dI', 'mg/dL', ['Albumin']);
	server.answers.set(idOf('Uric acid'), { status: 422, code: 'synthetic' });
	const reload = gate();
	server.hold.list = reload.held;
	await group.getByRole('button', { name: 'Accept 5 values' }).dblclick();
	await expect(results(page)).toContainText('4 rows accepted');
	// the list on screen is still the old one, and it offers no second accept of the same rows
	await expect(group).toContainText('6 rows of this report');
	await expect(group.getByRole('button', { name: /^Accept / })).toHaveCount(0);
	// the rows of the run left the selection, and they can be neither picked nor accepted before the list is new
	await expect(box).not.toBeChecked();
	for (const control of [box, bulk, own(page, 'Uric acid')]) await expect(control).toBeDisabled();
	await expect(own(page, 'ALT')).toBeEnabled();
	await settled(page);
	expect(server.accepts).toEqual(wire('Glucose', 'Creatinine', 'Uric acid', 'Calcium', 'Urea'));
	reload.release();
	await expect(row(page, 'Glucose')).toHaveCount(0);
	await box.check();
	for (const button of [selected, bulk, own(page, 'Uric acid')]) await expect(button).toBeEnabled();

	const second = await confirmUnit(page, 'U/I', 'U/L');
	await second.getByRole('button', { name: 'Accept 4 values' }).click();
	await expect(results(page)).toHaveCount(2);
	await expect(results(page).first()).toBeFocused();
	await expect(results(page).last().getByRole('listitem').filter({ hasText: 'Uric acid' })).toContainText('Synthetic refusal');
	expect(scoreTask(task, server.decisions).wrong).toEqual([]);
	pendingStayOpen(server);

	// a closed result hands the focus to the next one
	await results(page).first().getByRole('button', { name: 'Close' }).click();
	await expect(results(page)).toHaveCount(1);
	await expect(results(page)).toContainText('Synthetic refusal');
	await expect(results(page)).toBeFocused();
});

test('while a unit is confirmed, no other accept takes a row of its group', async ({ page }) => {
	const server = await routeTask(page, task);
	// a clean row that waits only for its date, so that the page offers the day picker too
	server.flags = { dates: { problems: ['date_missing'] } };
	server.rows.set(idOf('Sodium'), { ...server.rows.get(idOf('Sodium'))!, reasons: ['date_invalid'] });
	await page.goto(url);
	await page.locator('#dpick-day').fill('2026-03-11');
	const dated = page.locator('.dpick').getByRole('button');
	await expect(dated).toBeEnabled();
	await page.getByRole('checkbox', { name: 'Select every row' }).check();
	const selected = page.getByRole('button', { name: /^Accept selected/ });
	const bulk = page.getByRole('button', { name: /^Accept the rows that pass every check/ });
	await expect(selected).toBeEnabled();
	await row(page, 'Glucose').getByRole('button', { name: 'Edit', exact: true }).click();
	const save = row(page, 'Glucose').getByRole('button', { name: 'Save and accept' });
	await expect(save).toBeEnabled();

	const group = await confirmUnit(page, 'mg/dI', 'mg/dL', ['Albumin']);
	await expect(group.getByRole('status')).toBeFocused();
	for (const button of [selected, bulk, dated, save, own(page, 'Glucose'), own(page, 'Albumin'), own(page, 'Total cholesterol')]) await expect(button).toBeDisabled();
	const reason = 'Accept them there with that unit, or take the confirmation back first.';
	await expect(page.getByTestId('unit-group-hold')).toContainText(reason);
	await expect(row(page, 'Albumin')).toContainText(reason);
	// rows with another unit are free, and so is a selection without the group
	await expect(own(page, 'Sodium')).toBeEnabled();
	await expect(own(page, 'ALT')).toBeEnabled();
	await page.getByRole('checkbox', { name: 'Select every row' }).uncheck();
	await row(page, 'Sodium').getByRole('checkbox').check();
	await expect(selected).toBeEnabled();
	await row(page, 'Glucose').getByRole('checkbox').check();
	await expect(selected).toBeDisabled();

	await group.getByRole('button', { name: 'Take the confirmation back' }).click();
	await expect(group.getByRole('textbox')).toBeFocused();
	for (const button of [selected, bulk, dated, save, own(page, 'Glucose'), own(page, 'Albumin')]) await expect(button).toBeEnabled();
	await expect(page.getByTestId('unit-group-hold')).toHaveCount(0);

	// a held Enter key does the one step of its button: it neither accepts the values nor confirms the unit again
	const hold = async (name: string) => {
		await group.getByRole('button', { name }).focus();
		for (let i = 0; i < 3; i++) await page.keyboard.down('Enter');
		await page.keyboard.up('Enter');
	};
	await hold('Confirm the unit');
	await expect(group.getByRole('status')).toBeFocused();
	await expect(group.getByRole('button', { name: 'Accept 5 values' })).toBeEnabled();
	await hold('Take the confirmation back');
	await expect(group.getByRole('textbox')).toBeFocused();
	await expect(group.getByRole('button', { name: 'Confirm the unit' })).toBeVisible();
	await settled(page);
	expect([server.reads, server.accepts]).toEqual([[], []]);
});

test('no group is offered while an open item of the report is not loaded, and the page says why', async ({ page }) => {
	const server = await routeTask(page, task);
	server.notListed = 1;
	await page.goto(url);
	await expect(page.getByTestId('unit-group-more')).toContainText('1 open item of this report is not loaded');
	await expect(page.getByTestId('unit-group')).toHaveCount(0);
	server.notListed = 0;
	await page.reload();
	await expect(page.getByTestId('unit-group')).toHaveCount(2);
	await expect(page.getByTestId('unit-group-more')).toHaveCount(0);
});

/** Another open value for the test and time of Glucose, as when somebody reopens a rejected row. */
function reopen(server: TaskServer) {
	const glucose = server.rows.get(idOf('Glucose'))!;
	const id = '5e0d4aff-0000-4000-8000-000000000000';
	server.rows.set(id, { ...glucose, id, payload: { ...glucose.payload, observation: { ...(glucose.payload.observation as object), printed_value: '192', value_num: '192' } } });
}

test('a second open result that the list does not have yet is seen in the count of the report', async ({ page }) => {
	const server = await routeTask(page, task, other);
	await page.goto(`/import-review?profile=alex&lang=en&doc=${other.documentId}`);
	await expect(page.locator(`[data-row="${other.rows[0].item.id}"]`)).toBeVisible();
	reopen(server);
	await page.getByRole('combobox', { name: 'Document', exact: true }).selectOption(task.documentId);
	await expect(page.getByTestId('unit-group-more')).toContainText('1 open item of this report is not loaded');
	await expect(page.getByTestId('unit-group')).toHaveCount(0);
});

test('a second open result that appears after the preview keeps its row out of the accept', async ({ page }) => {
	const server = await routeTask(page, task);
	await page.goto(url);
	const group = await confirmUnit(page, 'mg/dI', 'mg/dL', ['Albumin']);
	reopen(server);
	await group.getByRole('button', { name: 'Accept 5 values' }).click();
	await expect(results(page)).toContainText('4 rows accepted');
	await expect(results(page).getByRole('listitem')).toHaveCount(1);
	await expect(results(page).getByRole('listitem')).toContainText('Glucose · 92 mg/dI · 2026-03-11: The open rows of this report changed');
	expect(server.reads).toEqual([task.documentId]);
	expect(server.accepts).toEqual(wire('Creatinine', 'Uric acid', 'Calcium', 'Urea'));
});

test('a row that changed makes the page read its report again, and a failed refresh frees the rows', async ({ page }) => {
	const server = await routeTask(page, task, other);
	await page.goto(url);
	const group = await confirmUnit(page, 'mg/dI', 'mg/dL', ['Albumin']);
	server.answers.set(idOf('Glucose'), { status: 409, code: 'review_item_changed' });
	const reload = gate();
	server.hold.list = reload.held;
	server.listFails = 500;
	const before = server.docReads;
	await group.getByRole('button', { name: 'Accept 5 values' }).click();
	await expect(results(page)).toContainText('It changed after you confirmed');
	await expect.poll(() => server.docReads).toBe(before + 1);
	await expect(own(page, 'Glucose')).toBeDisabled();
	reload.release();
	const retry = page.getByRole('button', { name: 'Retry' });
	await expect(retry).toBeVisible();
	server.listFails = 0;
	await retry.click();
	await expect(own(page, 'Glucose')).toBeEnabled();
});

test('a row that the server finds beside another one is named as out of the group, and the others are accepted', async ({ page }) => {
	const server = await routeTask(page, task);
	await page.goto(url);
	const group = await confirmUnit(page, 'mg/dI', 'mg/dL', ['Albumin']);
	server.answers.set(idOf('Glucose'), { status: 409, code: 'row_not_alone' });
	await group.getByRole('button', { name: 'Accept 5 values' }).click();
	await expect(results(page)).toContainText('4 rows accepted');
	await expect(results(page).getByRole('listitem')).toHaveCount(1);
	await expect(results(page).getByRole('listitem')).toContainText('Glucose');
	await expect(results(page).getByRole('listitem')).toContainText('no longer in the group');
	expect(server.accepts).toHaveLength(5);
	expect(server.accepts.every((sent) => sent.body.alone)).toBe(true);
});

const profile = (page: Page, name: string) => page.getByRole('button', { name, exact: true }).click();
const report = (page: Page, id: string) => page.getByRole('combobox', { name: 'Document', exact: true }).selectOption(id);
const trips = {
	profile: { leave: (page: Page) => profile(page, 'Lucía Rivera'), back: (page: Page) => profile(page, 'Alex Rivera') },
	report: { leave: (page: Page) => report(page, other.documentId), back: (page: Page) => report(page, task.documentId) },
	page: { leave: (page: Page) => page.locator('nav a[href="/timeline"]').click(), back: null }
};
for (const [what, held, returns] of [
	['profile', 'read', false], ['report', 'read', false], ['page', 'read', false],
	['profile', 'read', true], ['report', 'read', true], ['profile', 'accept', true], ['report', 'accept', true]
] as const)
	test(`a run is over when the person leaves the ${what} during the ${held}${returns ? ', also when they come back before the answer' : ''}`, async ({ page }) => {
		const server = await routeTask(page, task, other);
		await page.goto(url);
		const { leave, back } = trips[what];
		const group = await confirmUnit(page, 'mg/dI', 'mg/dL', ['Albumin']);
		const answer = gate();
		server.hold[held] = answer.held;
		await group.getByRole('button', { name: 'Accept 5 values' }).click();
		await expect.poll(() => (held === 'read' ? server.reads : server.accepts).length).toBe(1);
		await leave(page);
		await expect(group).toHaveCount(0);
		if (returns) {
			await back!(page);
			await expect(group).toBeVisible();
		}
		// the page reads the counts again once the run is over
		const over = page.waitForRequest('**/api/me');
		answer.release();
		await over;
		await settled(page);
		expect(server.reads).toEqual([task.documentId]);
		expect(server.accepts).toEqual(held === 'read' ? [] : wire('Glucose'));
		if (what === 'page') return;
		if (!returns && what === 'profile') {
			// the values belong to one profile, so another one does not show them
			await expect(results(page)).toHaveCount(0);
			await back!(page);
		}
		const unsent = held === 'read' ? 5 : 4;
		await expect(results(page)).toContainText(held === 'read' ? '0 rows accepted' : '1 row accepted');
		await expect(results(page)).toContainText(`${unsent} rows were not sent`);
		await expect(results(page).getByRole('listitem')).toHaveCount(unsent);
	});

for (const stays of [true, false])
	test(`a refusal for the date order ${stays ? 'brings up the question' : 'brings up no question on another profile'}`, async ({ page }) => {
		const server = await routeTask(page, task, other);
		server.flags = { date_order: {
			printed: { birth: null, collected: '11/03/2026', reported: null }, short_year: false, read_as: 'day_first', unclear: false, chosen: null,
			readings: { day_first: { birth: null, collected: '2026-03-11', reported: null }, month_first: { birth: null, collected: '2026-11-03', reported: null } }
		} };
		await page.goto(url);
		const group = await confirmUnit(page, 'mg/dI', 'mg/dL', ['Albumin']);
		await expect(page.locator('#dorder')).toHaveCount(0);
		server.answers.set(idOf('Glucose'), { status: 409, code: 'date_order_unanswered' });
		const answer = gate();
		server.hold.accept = answer.held;
		await group.getByRole('button', { name: 'Accept 5 values' }).click();
		await expect.poll(() => server.accepts.length).toBe(1);
		// the report stays in the address, so only the profile is another one
		if (!stays) await trips.profile.leave(page);
		await expect(group).toHaveCount(stays ? 1 : 0);
		const over = page.waitForRequest('**/api/me');
		answer.release();
		await over;
		await settled(page);
		await expect(page.locator('#dorder')).toHaveCount(stays ? 1 : 0);
	});

test('each row is named by its own test', async ({ page }) => {
	await routeTask(page, task);
	await page.goto(url);
	await expect(page.locator('.xr[role="group"]')).toHaveCount(20);
	for (const name of ['Glucose', 'Albumin', 'Urea']) await expect(page.getByRole('group', { name, exact: true })).toHaveAttribute('data-row', idOf(name));
});

// The timed test with people (docs/design/review-grouping-test.md). A person works in the window, so it never runs by itself.
// It is an instrument and not a check: it prints a score, and no score makes it fail.
const arm = process.env.OWNHEALTH_REVIEW_TASK ?? '';
test('timed review task', async ({ page }) => {
	test.skip(!/^[AB]-(single|grouped)$/.test(arm), 'set OWNHEALTH_REVIEW_TASK to A-single, A-grouped, B-single or B-grouped');
	test.setTimeout(0);
	const [form, way] = arm.split('-') as ['A' | 'B', string];
	const timed = buildTask(form);
	const server = await routeTask(page, timed);
	await page.goto(`/import-review?profile=alex&lang=${process.env.OWNHEALTH_REVIEW_LANG ?? 'en'}&doc=${timed.documentId}`);
	if (way === 'single') await page.addStyleTag({ content: '[data-testid^="unit-group"] { display: none !important; }' });
	await expect(page.locator(`[data-row="${timed.rows[0].item.id}"]`)).toBeVisible();
	// the time starts when the person can read the paper too
	const paper = page.locator('img.scan');
	await expect(paper).toBeVisible();
	await expect.poll(() => paper.evaluate((img: HTMLImageElement) => img.complete && img.naturalWidth > 0)).toBe(true);
	const start = Date.now();
	// the facilitator closes the window when the person says "done"
	await page.waitForEvent('close', { timeout: 0 });
	const names = (ids: string[]) => ids.map((id) => (timed.rows.find((r) => r.item.id === id)!.item.payload.observation as { printed_name: string }).printed_name);
	const score = scoreTask(timed, server.decisions);
	console.log(JSON.stringify({
		arm,
		seconds_to_last_decision: server.lastDecision ? Math.round((server.lastDecision - start) / 100) / 10 : null,
		right: score.right.length,
		wrong: names(score.wrong),
		missed: names(score.missed),
		closed: names(score.closed)
	}));
});

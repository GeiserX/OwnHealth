// A review queue in memory that answers for the server, for the synthetic 20-row task (tests/fixtures/review_grouping.ts).
// It refuses what the server refuses: another kind or day than the row has, and a unit that it cannot read. It does not
// judge a value, so whether a unit fits its test is for the score.
import type { Page, Route } from '@playwright/test';
import { paperSvg, TASK_UNITS, type Decision, type Task, type TaskItem } from '../tests/fixtures/review_grouping';

/** What an accept sends. */
export interface AcceptBody {
	edits: Record<string, unknown> | null;
	kind?: string;
	day?: string | null;
	seen?: string | null;
	/** The row has to be the only open one of its report for its test and time. */
	alone?: boolean;
	/** The account that the page shows. */
	as?: string | null;
}

export interface TaskServer {
	/** The rows by id. A check changes them here, as another reviewer would. Only the open ones are listed. */
	rows: Map<string, TaskItem>;
	/** The decisions that the server took, in their order. */
	decisions: Decision[];
	/** When the last of them was taken. A refused request is no decision. */
	lastDecision: number;
	/** The reports whose open items were read on their own, and every accept that arrived, also the refused ones. */
	reads: string[];
	accepts: { id: string; body: AcceptBody }[];
	/** The answer to the accept of a row in place of the usual one. `lost`: the row is taken and no answer comes. */
	answers: Map<string, { status: number; code: string } | 'lost'>;
	/** The rows that the accept of all ready rows leaves open, and its refusal. */
	leftOut: Set<string>;
	bulkRefusal: { status: number; code: string } | null;
	/** The account that is signed in now, when it is another one than the page shows: no decision of the page is taken. */
	account: string | null;
	/** How often a report was read, and the flags that each one has. */
	docReads: number;
	flags: Record<string, unknown>;
	/** Open items of a report that the list leaves out. */
	notListed: number;
	/** Set to a status to make the list of the page fail. */
	listFails: number;
	/** The read of the open items of one report, the list of the page, or an accept waits for these. */
	hold: { read?: Promise<void>; list?: Promise<void>; accept?: Promise<void> };
}

/** Routes one report, or several: then the list of documents answers too, and the page opens the first with rows. */
export async function routeTask(page: Page, ...tasks: Task[]): Promise<TaskServer> {
	const server: TaskServer = {
		rows: new Map(tasks.flatMap((task) => task.rows.map((r) => [r.item.id, r.item]))), decisions: [], lastDecision: 0,
		reads: [], accepts: [], answers: new Map(), leftOut: new Set(), bulkRefusal: null, account: null, docReads: 0, flags: {}, notListed: 0, listFails: 0, hold: {}
	};
	const idOf = (url: string) => new URL(url).pathname.split('/')[3];
	const refusal = (status: number, code: string) => ({ status, json: { detail: { code, message: 'Synthetic refusal' } } });
	/** A row that somebody decided is refused as such. Only a row that nobody knows is not found. */
	const notOpen = (id: string) => (server.rows.has(id) ? refusal(409, 'conflict') : refusal(404, 'not_found'));
	const open = () => [...server.rows.values()].filter((i) => i.status === 'open');
	const isOpen = (id: string) => server.rows.get(id)?.status === 'open';
	const decide = (id: string, action: Decision['action'], edits: Decision['edits'] = null) => {
		server.rows.set(id, { ...server.rows.get(id)!, status: action === 'accept' ? 'accepted' : action === 'reject' ? 'rejected' : 'dismissed' });
		server.decisions.push({ id, action, edits });
		server.lastDecision = Date.now();
	};
	/** A decision from the page of another account than the one signed in now. */
	const another = (route: Route) => server.account !== null && (route.request().postDataJSON() as AcceptBody).as !== server.account;
	const summary = (task: Task) => ({
		id: task.documentId, filename: `Synthetic report ${task.form}.svg`, status: 'active', doc_type: 'lab_report', mime: 'image/svg+xml',
		flags: server.flags, pages: 0, open_review: open().filter((i) => i.document_id === task.documentId).length + server.notListed
	});
	for (const task of tasks) {
		await page.route(`**/api/documents/${task.documentId}`, (route) => {
			server.docReads++;
			return route.fulfill({ json: { ...summary(task), pages_info: [] } });
		});
		await page.route(`**/api/documents/${task.documentId}/file`, (route) => route.fulfill({ contentType: 'image/svg+xml', body: paperSvg(task) }));
	}
	if (tasks.length > 1)
		await page.route(/\/api\/profiles\/alex\/documents(\?|$)/, (route) =>
			route.fulfill({ json: { items: new URL(route.request().url()).searchParams.has('latest') ? [] : tasks.map(summary) } }));
	// the rows are those of one profile
	await page.route('**/api/review?**', async (route) => {
		const query = new URL(route.request().url()).searchParams;
		const report = query.get('document_id');
		if (report) server.reads.push(report);
		await (report ? server.hold.read : server.hold.list);
		if (!report && server.listFails) return route.fulfill(refusal(server.listFails, 'synthetic'));
		const items = query.get('profile') === 'alex' ? open().filter((i) => !report || i.document_id === report) : [];
		return route.fulfill({ json: { items, open: items.length } });
	});
	await page.route('**/api/review/bulk-accept', (route) => {
		if (another(route)) return route.fulfill(refusal(409, 'another_account'));
		if (server.bulkRefusal) return route.fulfill(refusal(server.bulkRefusal.status, server.bulkRefusal.code));
		const { min_row_conf: least, collected_on: day } = route.request().postDataJSON() as { min_row_conf: number; collected_on?: string };
		// a picked day also takes the rows that wait only for their dates
		const waits = (i: TaskItem) => i.reasons.some((r) => !day || r !== 'date_invalid');
		const ready = open().filter((i) => !waits(i) && i.row_conf >= least && !server.leftOut.has(i.id)).map((i) => i.id);
		for (const id of ready) decide(id, 'accept');
		return route.fulfill({ json: { accepted: ready } });
	});
	await page.route('**/api/review/*/accept', async (route) => {
		const id = idOf(route.request().url());
		const body = route.request().postDataJSON() as AcceptBody;
		server.accepts.push({ id, body });
		await server.hold.accept;
		if (another(route)) return route.fulfill(refusal(409, 'another_account'));
		const row = server.rows.get(id);
		if (!row || !isOpen(id)) return route.fulfill(notOpen(id));
		const answer = server.answers.get(id);
		if (answer === 'lost') {
			decide(id, 'accept', body.edits);
			return route.abort();
		}
		if (answer) return route.fulfill(refusal(answer.status, answer.code));
		const day = String((row.payload.observation as { effective_at?: string }).effective_at ?? '').slice(0, 10) || null;
		if ((body.kind != null && body.kind !== row.kind) || (body.day !== undefined && body.day !== day) || body.seen !== row.seen) return route.fulfill(refusal(409, 'review_item_changed'));
		const unit = body.edits?.unit_ucum;
		if (unit != null && !TASK_UNITS.includes(String(unit))) return route.fulfill(refusal(422, 'synthetic_unit'));
		decide(id, 'accept', body.edits);
		return route.fulfill({ json: { id, status: 'accepted', result_ids: [] } });
	});
	for (const [path, action, status] of [['reject', 'reject', 'rejected'], ['dismiss', 'dismiss', 'dismissed']] as const)
		await page.route(`**/api/review/*/${path}`, (route) => {
			const id = idOf(route.request().url());
			if (another(route)) return route.fulfill(refusal(409, 'another_account'));
			if (!isOpen(id)) return route.fulfill(notOpen(id));
			decide(id, action);
			return route.fulfill({ json: { id, status } });
		});
	return server;
}

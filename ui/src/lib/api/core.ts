// Typed fetch wrapper and the foundation endpoints. Same-origin; the session cookie rides along.
import { filenameFromDisposition } from '#lib/logic/download';
import { acceptBody, type Shown } from '#lib/logic/accept_body';
import { bulkAcceptBody } from '#lib/logic/date_problems';
import { validationDetail } from '#lib/logic/errors';
import { jobQueries } from '#lib/logic/poll';
import { app, newSession, sessionGuard } from '#lib/state/app.svelte';
import type { DateOrder, DateOrderChange, FamilyPreview, ImportItem, JobInfo, Me, ProfileSummary, ReviewItem, ReviewRecheck, SourceDetail, SourcePrinted, Uuid } from './types';

export class ApiError extends Error {
	constructor(
		public status: number,
		public code: string,
		message: string,
		public allowed: string[] = [],
		// What the server says to do instead ('Ask by position instead: …'), when it says one.
		public fix: string | null = null,
		// The rest of the answer's detail: the field a date_range names, the names drug_unknown offers.
		public detail: Record<string, unknown> = {}
	) {
		super(message);
	}
}

type Query = Record<string, string | number | boolean | null | undefined>;

function withQuery(path: string, query?: Query): string {
	if (!query) return path;
	const qs = new URLSearchParams();
	for (const [k, v] of Object.entries(query)) if (v !== undefined && v !== null && v !== '') qs.set(k, String(v));
	const s = qs.toString();
	return s ? `${path}?${s}` : path;
}

let leaving = false;
/** Settles never: its caller neither goes on nor shows an error. */
const never = new Promise<never>(() => {});
/**
 * `fetch` for every request to /api. Once the server said that another account is signed in, nothing more leaves this
 * page until it has loaded again. What was on its way reaches no caller either: an answer can be about that account, and
 * an error would be shown.
 */
export async function apiFetch(url: string, init: RequestInit): Promise<Response> {
	if (leaving) return never;
	const res = await fetch(url, init).catch((e: unknown) => {
		if (!leaving) throw e;
	});
	return !res || leaving ? never : res;
}

async function send(method: string, path: string, opts: { query?: Query; body?: unknown; accept?: string } = {}): Promise<Response> {
	const init: RequestInit = { method, credentials: 'same-origin', headers: { Accept: opts.accept ?? 'application/json' } };
	if (opts.body instanceof FormData) init.body = opts.body;
	else if (opts.body !== undefined) {
		init.body = JSON.stringify(opts.body);
		(init.headers as Record<string, string>)['Content-Type'] = 'application/json';
	}
	const sessionEnded = sessionGuard();
	const res = await apiFetch(withQuery(`/api${path}`, opts.query), init);
	if (!res.ok) {
		let code = 'http_' + res.status;
		let message = res.statusText;
		let allowed: string[] = [];
		let fix: string | null = null;
		let detail: Record<string, unknown> = {};
		try {
			const body = await res.json();
			const d = body?.detail;
			if (Array.isArray(d)) ({ code, message } = validationDetail(d));
			else if (d && typeof d === 'object') {
				code = d.code ?? code;
				message = d.message ?? message;
				allowed = d.allowed ?? [];
				fix = typeof d.fix === 'string' ? d.fix : null;
				detail = d;
			} else if (typeof d === 'string') message = d;
		} catch {
			/* not JSON */
		}
		// A session that ended mid-use: the layout shows the sign-in screen instead of a broken page.
		if (res.status === 401 && !path.startsWith('/auth/')) sessionEnded();
		// Somebody else signed in meanwhile, in another tab: a run of this page sends nothing more, and nothing on it is theirs.
		// Two refusals can arrive together: a second reload would start the first one again.
		if (code === 'another_account' && !leaving) {
			leaving = true;
			newSession();
			location.reload();
		}
		if (leaving) return never;
		throw new ApiError(res.status, code, message, allowed, fix, detail);
	}
	return res;
}

export async function request<T>(method: string, path: string, opts: { query?: Query; body?: unknown } = {}): Promise<T> {
	const res = await send(method, path, opts);
	return (res.status === 204 ? undefined : await res.json()) as T;
}

/** A file download (the export zip). Errors map like request(), so step_up_required still reaches withStepUp. */
export async function requestBlob(method: string, path: string, body: unknown, fallbackName: string): Promise<{ blob: Blob; filename: string; headers: Headers }> {
	const res = await send(method, path, { body, accept: 'application/zip, application/octet-stream' });
	return { blob: await res.blob(), filename: filenameFromDisposition(res.headers.get('content-disposition'), fallbackName), headers: res.headers };
}

export const get = <T>(path: string, query?: Query) => request<T>('GET', path, { query });
export const post = <T>(path: string, body?: unknown) => request<T>('POST', path, { body });
export const put = <T>(path: string, body?: unknown) => request<T>('PUT', path, { body });
export const del = <T>(path: string) => request<T>('DELETE', path);

/** Path segment for a profile slug. */
export const p = (slug: string) => `/profiles/${encodeURIComponent(slug)}`;

// ---- foundation endpoints (backend: ownhealth/api/core.py, review.py, imports.py) ----

export const getMe = () => get<Me>('/me');
export const getProfiles = () => get<ProfileSummary[]>('/profiles');
export const getSource = (srcId: string, includeText = false) =>
	get<SourceDetail>(`/sources/${encodeURIComponent(srcId)}`, { include_text: includeText || undefined });
/** What is printed on file behind a source. The request holds the source id alone. */
export const getSourcePrinted = (srcId: string) => get<SourcePrinted>(`/sources/${encodeURIComponent(srcId)}/printed`);

export const listReview = (q: { status?: string; profile?: string; kind?: string; document_id?: Uuid; limit?: number } = {}) =>
	get<{ items: ReviewItem[]; open: number; open_by_kind?: Record<string, number> }>('/review', q);
export const getReviewItem = (id: Uuid) => get<ReviewItem>(`/review/${id}`);
export const recheckReview = (id: Uuid) => post<ReviewRecheck>(`/review/${id}/recheck`);
/** A shared-relative item (#305): the fields it would change, or the values a conflict asks to choose between. */
export const getFamilyPreview = (id: Uuid, ancestorId?: Uuid) =>
	get<FamilyPreview>(`/review/${id}/family-preview${ancestorId ? `?ancestor_id=${encodeURIComponent(ancestorId)}` : ''}`);
/** Sends a decision with the account that this page shows. The server refuses it when another one is signed in by now. */
export const postAsShown = <T>(path: string, body?: Record<string, unknown>) => post<T>(path, { ...body, as: app.me?.user.id ?? null });
const decide = <T>(path: string, body?: Record<string, unknown>) => postAsShown<T>(`/review/${path}`, body);
/** `saw` and `day` (`YYYY-MM-DD`, null for a row that shows none): the kind and the day of the row as the page shows it.
 *  The server refuses the accept when the row has another one by now (#647), and when the card of `item` is another one.
 *  `alone`: it also refuses a row that is not the only open one of its report for its test and time, as a group needs. */
export const acceptReview = (item: Shown, edits?: Record<string, unknown>, saw?: string, day?: string | null, alone?: true) =>
	// `dropped_edges`: an adoption's answer only, the parent links it dropped
	decide<{ id: Uuid; status: 'accepted'; result_ids: Uuid[]; dropped_edges?: Uuid[] }>(`${item.id}/accept`, acceptBody(item, edits, saw, day, alone));
export const rejectReview = (id: Uuid, reason: string) => decide<{ id: Uuid; status: 'rejected' }>(`${id}/reject`, { reason });
export const reopenReview = (id: Uuid) => decide<{ id: Uuid; status: 'open' }>(`${id}/reopen`);
export const dismissReview = (id: Uuid, reason?: string) =>
	decide<{ id: Uuid; status: 'dismissed' }>(`${id}/dismiss`, reason ? { reason } : undefined);
/** `collectedOn` (`YYYY-MM-DD`): the collection day picked for a document held for its dates; rows held only for their dates are accepted on it too (#453). */
export const bulkAccept = (documentId: Uuid, minRowConf: number, collectedOn?: string) =>
	decide<{ accepted: Uuid[] }>('bulk-accept', bulkAcceptBody(documentId, minRowConf, collectedOn));
/** Choose the order of a lab PDF's printed dates; its rows held only for their dates are accepted (#438). */
export const setDateOrder = (documentId: Uuid, order: DateOrder) =>
	decide<DateOrderChange>('date-order', { document_id: documentId, order });

/** The browser's IANA time zone ('Europe/Madrid'), or '' when it names none. */
export function browserZone(): string {
	try {
		return Intl.DateTimeFormat().resolvedOptions().timeZone ?? '';
	} catch {
		return '';
	}
}

// The browser's zone travels with every upload: a CGM export's wall-clock times are read in it when
// the server has no OWNHEALTH_TIMEZONE.
export function uploadFiles(profile: string, files: File[], archive = false): Promise<{ items: ImportItem[] }> {
	const form = new FormData();
	form.set('profile', profile);
	if (archive) form.set('archive', 'true');
	const zone = browserZone();
	if (zone) form.set('timezone', zone);
	for (const f of files) form.append('files', f, f.name);
	return request('POST', '/imports', { body: form });
}
/** The newest import jobs of one profile, by its slug. The list without a profile is the household's, and newer jobs of others can fill it. */
export const listProfileJobs = (profile: string) => get<{ jobs: JobInfo[] }>('/jobs', { profile });
export async function listJobs(ids?: number[]) {
	if (!ids) return get<{ jobs: JobInfo[] }>('/jobs');
	const pages = await Promise.all(jobQueries(ids).map((query) => get<{ jobs: JobInfo[] }>('/jobs', query)));
	return { jobs: pages.flatMap((page) => page.jobs) };
}

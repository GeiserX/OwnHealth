// The first steps of a new record on the home page: from nothing uploaded to the first result with a
// source. Every step is read from answers the server already gives this reader; what the reader may not
// see leaves no trace here. The server decides what is accepted: these helpers only pick what to say.
import type { Dashboard, DocumentSummary, JobInfo, ReviewItem } from '../api/types';
import { jobSettled } from './poll.ts';

/**
 * empty: nothing came in. processing: a file is being read. held: everything that came in waits for a
 * person. failed: the import ended with an error. stored: a file is kept, with no result on the page.
 * partial: some results are in, others wait. done: a result with a source, and nothing waits.
 */
export type Step = 'empty' | 'processing' | 'held' | 'failed' | 'stored' | 'partial' | 'done';

export interface FirstRun {
	step: Step;
	/** The source of a stored result, for the last step. */
	source: string | null;
	/** The items that wait for this reader. */
	waiting: number;
	/** The review item that holds a failed import's reason, when this reader has one. */
	failedItem: string | null;
	/** The import jobs with no final answer yet, to ask about again: at work, or failed a moment ago. */
	running: number[];
	/** The page shows something recorded, with or without a source. */
	recorded: boolean;
}

export interface FirstRunAnswers {
	profileId: string;
	/** The reader may upload and review here; a viewer may not. */
	canAdd: boolean;
	dash: Pick<Dashboard, 'systems' | 'medications' | 'changes' | 'genome'>;
	/** The profile's open review queue; null when it did not load. */
	queue: { items: ReviewItem[]; open: number; open_by_kind?: Record<string, number> } | null;
	/** Import jobs and documents: undefined while they load or were not asked for, null when they failed. */
	jobs?: JobInfo[] | null;
	docs?: Pick<DocumentSummary, 'status'>[] | null;
}

// Items that are not something a person sent in and that waits: a failed job has its own step, and the
// others are notices about a connection, a backup or a stored genome finding.
const NOT_WAITING = new Set(['job_failed', 'restore_check_failed', 'source_gap', 'genome_reinterpretation']);

export const isRunning = (j: Pick<JobInfo, 'state'>): boolean => j.state === 'queued' || j.state === 'running';

/** The jobs of the list, with those that a later answer calls failed. The list itself is read again only once the
 * answer is final: the review item with the reason comes with that. */
export const withFailed = (jobs: JobInfo[] | null, failed: number[]): JobInfo[] | null =>
	jobs && jobs.map((j) => (isRunning(j) && failed.includes(j.id) ? { ...j, state: 'failed' as const } : j));

/** A stored result's source: a value on a card first, else a medicine. Cards the access hides are left out. */
function firstSource(d: FirstRunAnswers['dash']): string | null {
	for (const s of d.systems) if (!s.withheld) for (const m of s.markers) if (m.src) return m.src;
	return d.medications.find((m) => m.src)?.src ?? null;
}

const isRecorded = (d: FirstRunAnswers['dash']): boolean =>
	d.systems.some((s) => !s.withheld && s.markers.length > 0) || d.medications.length > 0 || d.changes.length > 0 || !!d.genome;

/**
 * What waits for this reader on this profile. The queue answers one page, and its count per kind covers
 * all of it; the items of the page that name no profile or another one are taken off.
 */
function waitingCount(a: FirstRunAnswers): number {
	if (!a.canAdd || !a.queue) return 0;
	const { items, open, open_by_kind: kinds } = a.queue;
	const waits = items.filter((i) => !NOT_WAITING.has(i.kind));
	const own = waits.filter((i) => i.profile_id === a.profileId).length;
	if (!kinds) return own ? own + Math.max(0, open - items.length) : 0;
	const all = Object.entries(kinds).reduce((n, [kind, count]) => (NOT_WAITING.has(kind) ? n : n + count), 0);
	return Math.max(0, all - (waits.length - own));
}

/** Whether the step can depend on the jobs and the documents: not once a result or a waiting item decides it. */
export const needsImports = (a: FirstRunAnswers): boolean => !!a.queue && !isRecorded(a.dash) && waitingCount(a) === 0;

/** The step this reader is at, or null when there is nothing true to say (yet): a failed request decides no step. */
export function firstRun(a: FirstRunAnswers): FirstRun | null {
	if (!a.queue) return null;
	const source = firstSource(a.dash);
	const waiting = waitingCount(a);
	const recorded = isRecorded(a.dash);
	let running: number[] = [];
	const at = (step: Step, failedItem: string | null = null): FirstRun => ({ step, source, waiting, failedItem, running, recorded });
	if (source) return at(waiting ? 'partial' : 'done');
	if (waiting) return at('held');
	if (recorded) return null;
	if (!a.jobs || a.docs === undefined) return null;
	// The server blanks the file name of a job whose file this reader may not see: such a job is not told.
	const jobs = a.jobs.filter((j) => j.profile_id === a.profileId && j.kind.startsWith('import.') && !!j.filename);
	running = jobs.filter((j) => !jobSettled(j)).map((j) => j.id);
	if (jobs.some(isRunning)) return at('processing');
	// The server has not filed the reason of this failure yet, so an item in the queue is about another one.
	if (a.canAdd && running.length) return at('failed');
	// A reviewer's failed import is the open item with its reason: once a person closes it, it is settled.
	// The server takes the reason out when this reader may not open the file: then nothing is told here.
	const failed = a.canAdd
		? a.queue.items.find((i) => i.kind === 'job_failed' && i.profile_id === a.profileId && String(i.payload.kind ?? '').startsWith('import.') && 'error' in i.payload)
		: undefined;
	if (failed) return at('failed', failed.id);
	if (!a.docs) return null;
	const active = a.docs.some((d) => d.status === 'active');
	// A viewer has no review queue: the newest job tells it, while its file is still in the record.
	if (!a.canAdd && active && jobs.length && !isRunning(jobs[0]) && jobs[0].state !== 'done') return at('failed');
	// a card the access hides may hold values: neither "empty" nor "no result" would be known
	if (a.dash.systems.some((s) => s.withheld)) return null;
	if (active) return at('stored');
	return at('empty');
}

/** The saved choice. on: the steps show. off: hidden while still empty. over: hidden, or finished, since. */
export type Mark = 'on' | 'off' | 'over' | null;

/** Where the choice is kept: ids only, so neither the key nor the value says anything about health. */
export const markKey = (userId: string, profileId: string): string => `oh.start.${userId}.${profileId}`;
export const readMark = (v: string | null): Mark => (v === 'on' || v === 'off' || v === 'over' ? v : null);

/**
 * The choice after this step. The steps start on a record with nothing in it yet, never on one that
 * already has results. Once hidden or finished they come back only when the record is empty again.
 */
export function nextMark(mark: Mark, r: FirstRun | null): Mark {
	if (!r) return mark;
	if (mark === null) return r.recorded || r.step === 'stored' ? null : 'on';
	if (mark === 'off') return r.step === 'empty' ? 'off' : 'over';
	if (mark === 'over') return r.step === 'empty' ? 'on' : 'over';
	return mark;
}

/** The choice after the person hides the steps, or opens the source at their end. */
export const hiddenMark = (r: FirstRun): Mark => (r.step === 'empty' ? 'off' : 'over');

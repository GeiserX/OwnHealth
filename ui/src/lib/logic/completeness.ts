/** Pages are complete only when the source explicitly ends the traversal. Fail
 * closed on a repeated cursor or overlapping page instead of dropping a row. */
export async function collect<T extends { id: string | number }>(
	read: (cursor: number) => Promise<{items: T[]; next: number | null}>, first = 0
): Promise<T[]> {
	const items = new Map<T['id'], T>();
	const visited = new Set<number>();
	let cursor: number | null = first;
	while (cursor != null) {
		if (visited.has(cursor)) throw new Error('Repeated page');
		visited.add(cursor);
		const page: {items: T[]; next: number | null} = await read(cursor);
		for (const item of page.items) {
			if (items.has(item.id)) throw new Error('Overlapping pages');
			items.set(item.id, item);
		}
		cursor = page.next;
	}
	return [...items.values()];
}

/** One interpretation of an independent read, including partial pages and
 * failures that have different recovery paths. */
export function readState(resource: {loading: boolean; error: unknown; data: unknown}) {
	if (resource.loading) return 'loading';
	if (!resource.error) return resource.data === null ? 'idle' : 'ready';
	const error = resource.error as {status?:number;code?:string};
	if (error.status === 403) return 'denied';
	return error.code === 'drug_unknown' ? 'unknown' : 'failed';
}

export const terminal = new Set(['done','failed','dead']);
export async function pendingJobs<T extends {id:number;state:string}>(
	ids: number[], jobs: Record<number,T>, read: (ids:number[]) => Promise<T[]>
): Promise<boolean> {
	const pending = [...new Set(ids)].filter(id => !terminal.has(jobs[id]?.state));
	let missing = false;
	for (let i = 0; i < pending.length; i += 50) {
		const batch = pending.slice(i,i+50);
		const returned = await read(batch);
		const seen = new Set(returned.map(j => j.id));
		for (const j of returned) if (batch.includes(j.id)) jobs[j.id] = j;
		if (batch.some(id => !seen.has(id))) missing = true;
	}
	// Missing rows count against the poller's retry budget even on HTTP 200.
	if (missing) throw new Error('Missing job');
	return pending.every(id => terminal.has(jobs[id]?.state));
}

export function importStatus(state?: string | null) {
	return state === undefined ? 'unknown' : state ?? 'stored';
}

type EvidenceRecord = {evidence_day?:string | null; id:string; kind:string; title:string; status:string; detail:Record<string,unknown>};
export function evidenceOption(r: EvidenceRecord, limit: string) {
	const d = r.detail;
	if (r.status !== 'current' || (Array.isArray(d.sensitivity) && d.sensitivity.length)) return null;
	const table = r.kind === 'visit' ? 'encounter' : r.kind;
	if (!['encounter','immunization','procedure'].includes(table)) return null;
	const raw = r.evidence_day ?? d.performed ?? d.occurred ?? d.period_start ?? d.effective_at;
	if (typeof raw !== 'string' || !Number.isFinite(Date.parse(raw))) return null;
	const day = new Date(raw).toISOString().slice(0,10);
	if (day > limit) return null;
	return {value: table + ':' + r.id, label: [r.title, day].filter(Boolean).join(' · ')};
}

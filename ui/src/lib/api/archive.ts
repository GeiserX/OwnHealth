import { get, postAsShown } from './core';

export type ArchiveOutcome = 'exact' | 'linked' | 'ambiguous' | 'conflict' | 'unmatched' | 'identity' | 'source_unavailable' | 'skipped';

export interface ArchiveMatch {
	id: string;
	exact: boolean;
}

interface ArchiveFact {
	id: string;
	label: string | null;
	/** The saved reading, comparator included; a reviewer's edit can differ from the print. */
	value: string | null;
	unit: string | null;
	date: string | null;
	detail: string | null;
}

export interface ArchiveRow {
	key: string;
	line: number | null;
	kind: string | null;
	label: string | null;
	value: string | null;
	unit: string | null;
	detail: string | null;
	date: string | null;
	reasons: string[];
	page: number | null;
	document_id: string | null;
	outcome: ArchiveOutcome;
	matches: ArchiveMatch[];
	matches_truncated: boolean;
	can_edit: boolean;
}

interface ArchivePreview {
	version: string;
	rows: ArchiveRow[];
	facts: Record<string, ArchiveFact>;
}

export interface AcceptedDocumentFact {
	id: string;
	kind: string;
	label: string | null;
	/** As this page printed it. Null on a page that only corroborates the saved record. */
	value: string | null;
	unit: string | null;
	/** The saved reading; a reviewer's edit can differ from the print. */
	saved_cmp: string | null;
	saved_value: string | null;
	saved_unit: string | null;
	src_id: string;
	page: number | null;
}

export const previewArchive = (id: string) => get<ArchivePreview>(`/documents/${encodeURIComponent(id)}/archive`);
/** `separateFor`: the `question` of a 409 `result_may_be_saved` that the person answered. */
export const approveArchive = (id: string, version: string, key?: string, target?: string, edits?: Record<string, unknown>, separateFor?: string) =>
	postAsShown<{ accepted: number }>(`/documents/${encodeURIComponent(id)}/archive`, { version, key, target, edits, separate_for: separateFor });
export const documentFacts = (id: string) =>
	get<{ facts: AcceptedDocumentFact[] }>(`/documents/${encodeURIComponent(id)}/facts`);

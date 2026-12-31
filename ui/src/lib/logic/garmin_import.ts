// Results shared by Garmin, Strava and Fitbit Takeout exports. GarminResult.svelte renders the counts
// and the files left out with their reasons.

export type ActivityExportSummary = {
	files_imported: number;
	gps_left_out: boolean;
	rows_without_file?: number;
	files_without_row?: number;
	rows_left_out?: number;
	not_imported: { member: string; reason: string }[];
	/** Files left out past the list of their reason, counted rather than named (a month of watch
	 * monitoring files with no readings). */
	not_imported_more?: { reason: string; n: number }[];
};

/** The archive details of a job result or a document's flags. */
export function exportSummary(value: unknown): ActivityExportSummary | null {
	const details = value as { garmin?: unknown; strava?: unknown; fitbit_takeout?: unknown } | null | undefined;
	const summary = (details?.strava ?? details?.fitbit_takeout ?? details?.garmin) as Partial<ActivityExportSummary> | undefined;
	if (typeof summary?.files_imported !== 'number' || !Array.isArray(summary.not_imported)) return null;
	const more = unlisted(summary.not_imported_more);
	return {
		files_imported: summary.files_imported,
		gps_left_out: summary.gps_left_out === true,
		not_imported: summary.not_imported,
		...(typeof summary.rows_without_file === 'number' && { rows_without_file: summary.rows_without_file }),
		...(typeof summary.files_without_row === 'number' && { files_without_row: summary.files_without_row }),
		...(rowsLeftOut(summary) > 0 && { rows_left_out: rowsLeftOut(summary) }),
		...(more.length > 0 && { not_imported_more: more })
	};
}

/** The counted files of the server's `not_imported_more` (`{reason: files}`), by reason. */
function unlisted(value: unknown): { reason: string; n: number }[] {
	if (!value || typeof value !== 'object' || Array.isArray(value)) return [];
	return Object.entries(value as Record<string, unknown>).flatMap(([reason, n]) =>
		typeof n === 'number' && Number.isInteger(n) && n > 0 ? [{ reason, n }] : []
	);
}

/** Every file left out: the ones listed by name and the ones counted. */
export function omittedCount(summary: ActivityExportSummary): number {
	return summary.not_imported.length + (summary.not_imported_more ?? []).reduce((sum, more) => sum + more.n, 0);
}

const num = (v: unknown): number => (typeof v === 'number' && Number.isFinite(v) ? v : 0);

/** The rows a Fitbit Takeout import left out because their time could not be read or placed
 * (`rows_left_out` of its details); 0 for anything else. */
export function rowsLeftOut(details: unknown): number {
	return num((details as Record<string, unknown> | null | undefined)?.rows_left_out);
}

/** What an import added: the new readings, or that every reading was already there (the same export
 * sent again). Null when the result counts no reading (a document's flags, or nothing usable). */
export function garminReadings(result: unknown): { key: string; n: number } | null {
	if (!result || typeof result !== 'object') return null;
	const r = result as Record<string, unknown>;
	const accepted = num(r.accepted);
	if (accepted > 0) return { key: 'i2_garmin_readings', n: accepted };
	const duplicate = num((r.reasons as Record<string, unknown> | undefined)?.duplicate);
	return duplicate > 0 ? { key: 'i2_garmin_nothing_new', n: duplicate } : null;
}

export function isActivityExportJob(kind: string | undefined): boolean {
	return kind === 'import.garmin_zip' || kind === 'import.strava_zip' || kind === 'import.fitbit_takeout';
}

/** A mixed database has no safe profile for its readings. A hidden result gives no reason. */
export function mixedGadgetbridge(result: unknown): boolean {
	const summary = result as { accepted?: unknown; total?: unknown; reasons?: { several_people?: unknown } } | null;
	const nothingNew = summary?.accepted === 0 || (summary?.accepted === undefined && typeof summary?.total === 'number');
	return nothingNew && typeof summary?.reasons?.several_people === 'number';
}

/** A finished import that read no file of readings: its pill says so instead of "Imported". */
export function exportNothing(job: { kind?: string; state?: string; result?: unknown } | undefined): boolean {
	if (job?.state !== 'done') return false;
	if (job.kind === 'import.gadgetbridge') return mixedGadgetbridge(job.result);
	if (!isActivityExportJob(job.kind)) return false;
	const summary = exportSummary(job.result);
	return summary !== null && summary.files_imported === 0;
}

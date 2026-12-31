// The result of a LibreView or Dexcom Clarity CSV import (job import.cgm_csv, slice 28) as the lines
// the upload panel shows under the file: what came in, what did not and why, and what was not read.
// Pure: tests/cgm_import.test.ts runs it under node; the panel turns each line into text with tp/tf.

/** The reasons the importer counts a reading as not imported, in the order the panel lists them. */
export const CGM_REASONS = [
	'duplicate',
	'below_sensor_range',
	'above_sensor_range',
	'bad_value',
	'bad_time',
	'ambiguous_time',
	'nonexistent_time',
	'repeated_time',
	'cut_row'
] as const;

/** One line: a dictionary key, with its count (plural forms) and its placeholders. */
export interface CgmLine {
	key: string;
	n?: number;
	vars?: Record<string, string | number>;
}

const num = (v: unknown): number => (typeof v === 'number' && Number.isFinite(v) ? v : 0);

/** The lines of an import.cgm_csv job result; null for any other result. */
export function cgmLines(result: unknown): CgmLine[] | null {
	if (!result || typeof result !== 'object') return null;
	const r = result as Record<string, unknown>;
	const d = r.cgm_csv;
	if (!d || typeof d !== 'object') return null;
	const details = d as Record<string, unknown>;
	const reasons = r.reasons && typeof r.reasons === 'object' ? (r.reasons as Record<string, unknown>) : {};
	// the total alone (issue 682) does not tell how many readings are new: the receipt says how many were read
	const lines: CgmLine[] = 'accepted' in r ? [{ key: 'i2_cgm_imported', n: num(r.accepted) }] : [];
	for (const k of CGM_REASONS) {
		const n = num(reasons[k]);
		if (n > 0) lines.push({ key: 'i2_cgm_r_' + k, n });
	}
	// a reason this screen does not know yet is still shown, by its code
	for (const [code, v] of Object.entries(reasons)) {
		if ((CGM_REASONS as readonly string[]).includes(code) || num(v) <= 0) continue;
		lines.push({ key: 'i2_cgm_r_other', n: num(v), vars: { code } });
	}
	// Low and High rows counted above whose time is not known: no 14-day summary can count them
	const markers = details.markers && typeof details.markers === 'object' ? (details.markers as Record<string, unknown>) : {};
	const untimed = num(markers.untimed);
	if (untimed > 0) lines.push({ key: 'i2_cgm_markers_untimed', n: untimed });
	const other = num(details.other_rows);
	if (other > 0) lines.push({ key: 'i2_cgm_other_rows', n: other });
	const unknown = Array.isArray(details.unknown_columns) ? details.unknown_columns.filter((c): c is string => typeof c === 'string') : [];
	if (unknown.length) lines.push({ key: 'i2_cgm_unknown_cols', n: unknown.length, vars: { cols: unknown.join(', ') } });
	lines.push(zoneLine(details.timezone));
	// dates that read two ways and nothing in the file to say which: the order used, to check
	if (details.date_order_assumed === 'day_first' || details.date_order_assumed === 'month_first') {
		lines.push({ key: 'i2_cgm_date_' + details.date_order_assumed });
	}
	// the same file read before in another zone: its readings were replaced, never stored twice
	const replaced = num(details.replaced);
	if (replaced > 0) {
		const was = typeof details.replaced_timezone === 'string' && details.replaced_timezone ? details.replaced_timezone : 'UTC';
		lines.push({ key: 'i2_cgm_replaced', n: replaced, vars: { tz: was } });
	}
	return lines;
}

function zoneLine(zone: unknown): CgmLine {
	return typeof zone === 'string' && zone ? { key: 'i2_cgm_tz', vars: { tz: zone } } : { key: 'i2_cgm_tz_utc' };
}

/** What a CGM export document is, from its flags (`flags.cgm_csv`); null for any other document. */
export interface CgmDoc {
	/** The vendor's provider code: 'libreview' | 'dexcom_clarity'. */
	vendor: string;
	/** The lines a viewer who may read wearables sees: the readings the file holds, its sensors, its zone. */
	lines: CgmLine[] | null;
}

export function cgmDoc(flags: unknown): CgmDoc | null {
	if (!flags || typeof flags !== 'object') return null;
	const d = (flags as Record<string, unknown>).cgm_csv;
	if (!d || typeof d !== 'object') return null;
	const c = d as Record<string, unknown>;
	const vendor = typeof c.vendor === 'string' ? c.vendor : '';
	// without read:wearables the server sends the vendor only
	if (!('held' in c) && !('readings' in c) && !('devices' in c)) return { vendor, lines: null };
	const devices = Array.isArray(c.devices) ? c.devices.filter((x): x is string => typeof x === 'string') : [];
	// who may not open every file of the household gets no count of the readings (issue 682)
	const lines: CgmLine[] = 'held' in c || 'readings' in c ? [{ key: 'i2_cgm_held', n: num('held' in c ? c.held : c.readings) }] : [];
	if (devices.length) lines.push({ key: 'i2_cgm_devices', n: devices.length, vars: { names: devices.join(', ') } });
	lines.push(zoneLine(c.timezone));
	return { vendor, lines };
}

/** A wearables tile's device, as GET /wearables/summary sends it. */
export interface TileDevice {
	source_id: number;
	provider: string;
	device: string | null;
	/** The end of the device's own id (a sensor serial), or null. */
	device_id?: string | null;
}

/**
 * The device id each tile shows, by source: only where two tiles would read the same name and vendor
 * (two sensors of one kind, one export each), so they can be told apart.
 */
export function tileIds(devices: TileDevice[]): Record<number, string> {
	const label = (d: TileDevice) => `${d.provider}\u0000${d.device ?? ''}`;
	const count = new Map<string, number>();
	for (const d of devices) count.set(label(d), (count.get(label(d)) ?? 0) + 1);
	const out: Record<number, string> = {};
	for (const d of devices) if ((count.get(label(d)) ?? 0) > 1 && d.device_id) out[d.source_id] = d.device_id;
	return out;
}

/** What a CGM summary says of the readings its figures count and the Low and High marks they leave out. */
export interface CgmCounts {
	readings: number;
	outside_range?: { below: number | null; above: number | null; exports_not_counted: number } | null;
}

/** Whether the summary's days hold a Low or High mark. */
export const cgmMarked = (g: CgmCounts): boolean => num(g.outside_range?.below) + num(g.outside_range?.above) > 0;

/** Whether a summary without a reading still has something to say: known marks, or files nobody counted. */
export const cgmSays = (g: CgmCounts): boolean => cgmMarked(g) || num(g.outside_range?.exports_not_counted) > 0;

/** The day `last` of the older report the card reads instead, only when the window has no reading and no
 * known mark: marks of these days are never hidden behind older ones. */
export const cgmOlderEnd = (g: CgmCounts | null, last: string | null): string | null =>
	g && g.readings === 0 && !cgmMarked(g) ? last : null;

/**
 * The lines under the CGM figures: how many readings they count, how many marks they leave out, and
 * how many files may hold marks nobody counted. A count the server does not know is never shown as 0,
 * and "none" is said only when every file is counted.
 */
export function cgmCounted(g: CgmCounts): CgmLine[] {
	const lines: CgmLine[] = [{ key: 'h1_cgm_n', n: g.readings }];
	const out = g.outside_range;
	if (!out) return lines;
	if (cgmMarked(g)) {
		if (out.below != null) lines.push({ key: 'h1_cgm_out_low', n: out.below });
		if (out.above != null) lines.push({ key: 'h1_cgm_out_high', n: out.above });
	} else if (out.exports_not_counted === 0) {
		lines.push({ key: 'h1_cgm_out_none' });
	}
	if (out.exports_not_counted > 0) lines.push({ key: 'h1_cgm_out_unknown', n: out.exports_not_counted });
	return lines;
}

/** What the CGM card shows for the time with readings: the percent, whole, and whether it is shown as
 * "below" 70 %. A summary the server found under 70 % never rounds up to the 70 % it missed (69.99 % is
 * "< 70 %", not "70 %"), so the figure and the "less than 70 %" note always agree. */
export function wearShown(g: { wear_fraction: number; valid: boolean; invalid_reason?: string | null }): {
	pct: number;
	below: boolean;
} {
	const pct = Math.round(g.wear_fraction * 100);
	if (!g.valid && g.invalid_reason === 'insufficient_wear' && pct >= 70) return { pct: 70, below: true };
	return { pct, below: false };
}

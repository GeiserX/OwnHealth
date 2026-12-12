import type { MarkerRow, ObservationOut, Status, TrendPoint } from '../api/types.ts';
import { niceStep } from './axis.ts';
import { unitLabel } from './format.ts';
import { displayComparator } from './manual_entry.ts';

const reading = /^([<>]=?|[≤≥])?\s*([+−-]?(?:\d+[.,]?\d*|[.,]\d+)(?:e[+-]?\d+)?)(?:\s+(.+))?$/i;
function parse(text: string) {
	const match = reading.exec(text.trim());
	if (!match) return null;
	const decimal = match[2].replace(',', '.').replace('−', '-');
	return { value: Number(decimal), comparator: displayComparator(match[1]), unit: unitLabel(match[3]), precision: decimal.split('.')[1]?.split(/e/i)[0].length ?? 0 };
}

// Preserve meaningful trailing zeroes from the report only for the same quantity.
// Calculated changes get six significant figures to avoid floating-point subtraction noise.
export function quantity(value: number, lang: string, printed = ''): string {
	const source = parse(printed);
	const digits = source?.value === value ? Math.min(20, source.precision) : 0;
	return new Intl.NumberFormat(lang, Math.abs(value) > 0 && Math.abs(value) < 1e-15
		? { notation: 'scientific', maximumSignificantDigits: 17 }
		: { minimumFractionDigits: digits, maximumFractionDigits: 30 }).format(value);
}
export function clinicalText(text: string | number, lang: string) {
	if (typeof text === 'number') return quantity(text, lang);
	const source = parse(text);
	return source && !source.unit ? source.comparator + quantity(source.value, lang, text) : text;
}
export function deltaText(value: number, lang: string) {
	return quantity(Number(value.toPrecision(6)), lang);
}

export function canonicalReading(row: Record<string, unknown>, lang: string) {
	if (row.value_canonical == null || !Number.isFinite(Number(row.value_canonical))) return '';
	const value = Number(row.value_canonical);
	const unit = unitLabel(String(row.unit_canonical ?? ''));
	const cmp = displayComparator(String(row.value_cmp ?? row.comparator ?? ''));
	const printed = parse(String(row.printed_value ?? ''));
	if (printed?.value === value && printed.comparator === cmp && unit === unitLabel(String(row.printed_unit ?? ''))) return '';
	return [cmp + quantity(value, lang, String(row.value_canonical)), unit].filter(Boolean).join(' ');
}

export function observation(o: ObservationOut | TrendPoint, lang: string, marker?: MarkerRow) {
	const trend = 'ref_low' in o;
	const printed = trend ? o.printed : o.printed.value;
	const originalUnit = trend ? parse(printed)?.unit : unitLabel(o.printed.unit);
	const unit = unitLabel(o.unit);
	const value = o.value == null ? printed : displayComparator(o.comparator) + quantity(o.value, lang, printed);
	const flag = trend ? o.flag : o.interpretation;
	const matching = marker && marker.src && marker.src === o.src && marker.date === o.date && (trend || marker.alias_group === o.alias_group);
	// A daily rules assessment can also describe another observation. A conflicting
	// normal assessment must never conceal the actual lab flag.
	const assessment = (matching ? marker.status : undefined) ?? (trend ? o.status : undefined);
	const status: Status | undefined = assessment === 'nodata' || (flag && flag !== 'N' && assessment === 'ok') ? undefined : assessment;
	const low = trend ? o.ref_low : null;
	const high = trend ? o.ref_high : null;
	const raw = (trend ? o.range : o.printed.range) ?? '';
	const hasBounds = low != null || high != null;
	const converted = !!originalUnit && originalUnit !== unit;
	const bound = (n: number) => quantity(n, lang);
	const cmp = displayComparator(raw.trim().match(/^([<>]=?|[≤≥])/)?.[1]);
	const range = low != null && high != null ? bound(low) + '–' + bound(high)
		: high != null ? (cmp === '≤' ? '≤' : '<') + ' ' + bound(high)
		: low != null ? (cmp === '≥' ? '≥' : '>') + ' ' + bound(low)
		: raw ? [raw, originalUnit].filter(Boolean).join(' ') : '—';
	return { src: o.src, date: o.date, value, unit, originalUnit, printed, status, flag, range, hasBounds, converted };
}

export function signedAxis(values: number[]) {
	const lo = Math.min(...values);
	const hi = Math.max(...values);
	const step = niceStep(Math.max((hi - lo || Math.abs(hi) || 1) / 4, Math.abs(hi) * Number.EPSILON));
	const y0 = Math.floor(lo / step - 0.5) * step;
	const y1 = Math.ceil(hi / step + 0.3) * step;
	const ticks = Array.from({length: Math.round((y1 - y0) / step) + 1}, (_, i) => Number(((Math.round(y0 / step) + i) * step).toPrecision(15)));
	return {y0, y1, ticks};
}

export function exactLines(points: Pick<TrendPoint, 'comparator'>[], xy: [number,number][]) {
	const lines: string[][] = [[]];
	points.forEach((point, i) => {
		if (point.comparator) lines.push([]);
		else lines[lines.length - 1].push(xy[i].join(','));
	});
	return lines.filter(line => line.length > 1).map(line => line.join(' '));
}

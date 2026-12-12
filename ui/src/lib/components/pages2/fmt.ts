// Formatting helpers for the lane I-ui-2 pages.
import { relativeTime } from '#lib/logic/calendar';
import { i18n, t } from '#lib/i18n/index.svelte';
import { intlLocale } from '#lib/i18n/langs';

/** '2026-11-07' from an ISO date-time. */
export const day = (v: string | null | undefined): string => (v ? v.slice(0, 10) : '—');

/** '07:12:04' today, '11-06 22:10' on another day (the mockup's audit format), in local time. */
export function stamp(iso: string, now = new Date()): string {
	const d = new Date(iso);
	const pad = (n: number) => String(n).padStart(2, '0');
	const same = d.toDateString() === now.toDateString();
	return same
		? `${pad(d.getHours())}:${pad(d.getMinutes())}:${pad(d.getSeconds())}`
		: `${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

/** '4 min ago', 'yesterday', or the date. */
export function ago(iso: string | null | undefined, now = new Date()): string {
	if (!iso) return t('i2_never');
	return relativeTime(iso, now, i18n.lang);

}

/** Thousands with the language's separator: 1,840 / 1.840. */
export const int = (n: number | null | undefined): string =>
	n == null ? '—' : new Intl.NumberFormat(intlLocale(i18n.lang), { useGrouping: 'always' } as Intl.NumberFormatOptions).format(n);

/** Text of an untrusted field, for display as plain text (Svelte escapes it). */
export const plain = (v: { text: string } | string | null | undefined): string => (v == null ? '' : typeof v === 'string' ? v : v.text);

/** The compact size label used for files in review and inbox attachments. */
export const fileSize = (n: number): string =>
	n >= 1048576 ? `${(n / 1048576).toFixed(1)} MB` : `${Math.max(1, Math.round(n / 1024))} KB`;

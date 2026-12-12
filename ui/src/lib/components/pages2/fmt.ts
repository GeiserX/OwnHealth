import { formatInstant, relativeTime } from '#lib/logic/calendar';
import { sizeLabel } from '#lib/logic/people';
// Formatting helpers for the lane I-ui-2 pages.
import { i18n, t } from '#lib/i18n/index.svelte';
import { intlLocale } from '#lib/i18n/langs';

/** '2026-11-07' from an ISO date-time. */
export const day = (v: string | null | undefined): string => (v ? v.slice(0, 10) : '—');

export const stamp = (iso: string) => formatInstant(iso, intlLocale(i18n.lang));
export function ago(iso: string | null | undefined, now = new Date()): string {
	return iso ? relativeTime(iso, now, intlLocale(i18n.lang)) : t('i2_never');
}

/** Thousands with the language's separator: 1,840 / 1.840. */
export const int = (n: number | null | undefined): string =>
	n == null ? '—' : new Intl.NumberFormat(intlLocale(i18n.lang), { useGrouping: 'always' } as Intl.NumberFormatOptions).format(n);

/** Text of an untrusted field, for display as plain text (Svelte escapes it). */
export const plain = (v: { text: string } | string | null | undefined): string => (v == null ? '' : typeof v === 'string' ? v : v.text);

/** The compact size label used for files in review and inbox attachments. */
export const fileSize = (n: number) => sizeLabel(n, intlLocale(i18n.lang));

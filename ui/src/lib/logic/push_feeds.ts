// Pure helpers for the push feeds on the Connections screen (PushFeeds.svelte). No Svelte, no fetch:
// tests/push_feeds.test.ts runs them under node. The rules are core::feeds on the server.

/** The source kinds that send by themselves on a schedule (core::feeds::FEED_KINDS). */
export const FEED_KINDS: readonly string[] = ['health_auto_export'];
/** The interval the select suggests, marked as such. A feed without one opens no notice. */
export const SUGGESTED_HOURS = 36;
/** The bounds the server takes. */
export const MIN_HOURS = 6;
export const MAX_HOURS = 720;
const CHOICES = [6, 12, 24, SUGGESTED_HOURS, 48, 72, 168, 336, 720];

/** The interval a feed names; null when nobody set one, and for a stored value the server reads as not set. */
export function expectedHours(config: Record<string, unknown> | null | undefined): number | null {
	const h = config?.expected_hours;
	return typeof h === 'number' && Number.isInteger(h) && h >= MIN_HOURS && h <= MAX_HOURS ? h : null;
}

/** The intervals the select offers, with the feed's own when it was set to another value through the API. */
export function hourChoices(current: number | null): number[] {
	return current == null || CHOICES.includes(current) ? CHOICES : [...CHOICES, current].sort((a, b) => a - b);
}

/** The config to save: the server replaces it as a whole, so every other key stays. Null removes the interval. */
export function withExpected(config: Record<string, unknown> | null | undefined, hours: number | null): Record<string, unknown> {
	const { expected_hours: _, ...rest } = config ?? {};
	return hours == null ? rest : { ...rest, expected_hours: hours };
}

/** '36 hours' or '7 days', in the reader's language. */
export function hoursText(hours: number, locale: string): string {
	const days = hours >= 48 && hours % 24 === 0;
	return new Intl.NumberFormat(locale, { style: 'unit', unit: days ? 'day' : 'hour', unitDisplay: 'long' }).format(days ? hours / 24 : hours);
}

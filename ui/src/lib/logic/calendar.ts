import { todayIso } from './people.ts';

export function localTime(instant: string | null): string {
	if (!instant) return '';
	const date = new Date(instant);
	return new Date(date.getTime() - date.getTimezoneOffset() * 60_000).toISOString().slice(0, 16);
}

// The offsets on either side of a clock change need not differ by an hour.
// Round-trip each candidate so gaps produce none and folds produce two.
export function occurrences(local: string): string[] {
	if (!local) return [];
	const wall = Date.parse(local + 'Z');
	if (!Number.isFinite(wall)) return [];
	const offsets = new Set([-1, 0, 1].map(i => new Date(wall + i * 86400000).getTimezoneOffset()));
	return Array.from(offsets, offset => new Date(wall + offset * 60000).toISOString())
		.filter(iso => localTime(iso) === local).sort();
}

export function offsetLabel(iso: string) {
	const minutes = -new Date(iso).getTimezoneOffset();
	return 'UTC' + (minutes < 0 ? '−' : '+') + String(Math.floor(Math.abs(minutes) / 60)).padStart(2,'0') +
		':' + String(Math.abs(minutes) % 60).padStart(2,'0');
}

export function appointmentTime(local: string, original: string | null, choice = '') {
	if (!local) return null;
	const options = occurrences(local);
	if (original && local === localTime(original) && (!options.includes(choice) || Date.parse(choice) === Math.floor(Date.parse(original)/60000)*60000)) return original;
	return options.length === 1 ? options[0] : options.includes(choice) ? choice : null;
}

export function relativeTime(iso: string, now: Date, lang: string) {
	const time = new Date(iso);
	const date = todayIso(time);
	const days = (Date.parse(todayIso(now)) - Date.parse(date)) / 86400000;
	const rtf = new Intl.RelativeTimeFormat(lang, { numeric: 'auto' });
	if (days === 1) return rtf.format(-1, 'day');
	if (days !== 0) return date;
	const seconds = Math.max(0, (now.getTime() - time.getTime()) / 1000);
	if (seconds < 60) return rtf.format(0, 'second');
	if (seconds < 3600) return rtf.format(-Math.floor(seconds / 60), 'minute');
	return rtf.format(-Math.floor(seconds / 3600), 'hour');
}

// An ISO day has no offset. An instant is always displayed in the reader's zone.
export function formatInstant(value: string, locale: string): string {
	const dateOnly = /^\d{4}-\d\d-\d\d$/.test(value);
	const date = new Date(value);
	if (!Number.isFinite(date.getTime())) return '—';
	return new Intl.DateTimeFormat(locale, dateOnly
		? { dateStyle: 'medium', timeZone: 'UTC' }
		: { dateStyle: 'medium', timeStyle: 'medium' }).format(date);
}

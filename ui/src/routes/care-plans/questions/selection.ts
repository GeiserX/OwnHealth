import type { QuestionSource } from '../../../lib/api/visit-questions.ts';

/** What a preview was made from. The order of ticking does not count: the sheet keeps the list's order. */
export const sheetKey = (lang: string, picked: readonly string[]): string => [lang, ...[...picked].sort()].join('|');

/** The picked questions the list still has. */
export function stillListed(picked: readonly string[], sources: readonly QuestionSource[]): string[] {
	const listed = new Set(sources.flatMap((source) => source.questions.map((question) => question.id)));
	return picked.filter((id) => listed.has(id));
}

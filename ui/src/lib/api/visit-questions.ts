// The questions sheet for a visit (server routes/visit_questions.rs). Only ids travel: the server reads
// the texts again for the preview and for the PDF.
import type { Lang } from '#lib/i18n/langs';
import { get, p, post, requestBlob } from './core';
import type { IsoDateTime, Uuid } from './types';

export interface VisitQuestion {
	id: string;
	text: string;
}

/** An appointment's preparation text or a visit preparation note, and its questions, one per written line. */
export interface QuestionSource {
	kind: 'appointment' | 'note';
	id: Uuid;
	title: string | null;
	/** When the appointment starts, or when the note was written. */
	at: IsoDateTime;
	sensitivity: string[];
	questions: VisitQuestion[];
}

export interface VisitQuestions {
	items: QuestionSource[];
	/** Questions one sheet holds. */
	max: number;
}

/** Every text of the sheet, as it prints. */
export interface QuestionSheet {
	lang: Lang;
	title: string;
	person: string;
	prepared: string;
	notice: string;
	unprintable: string | null;
	questions: string[];
	pages: number;
	/** The PDF this preview stands for. */
	sha256: string;
}

export const listVisitQuestions = (slug: string, appointment: Uuid | null) =>
	get<VisitQuestions>(`${p(slug)}/visit-questions`, { appointment_id: appointment });
export const previewVisitQuestions = (slug: string, body: { ids: string[]; lang: Lang }) =>
	post<QuestionSheet>(`${p(slug)}/visit-questions/preview`, body);
/** Needs a fresh step-up (withStepUp). `sha256` is the preview's: a sheet that changed since is refused. */
export const printVisitQuestions = (slug: string, body: { ids: string[]; lang: Lang; sha256: string }) =>
	requestBlob('POST', `${p(slug)}/visit-questions.pdf`, body, `ownhealth-visit-questions-${slug}.pdf`);

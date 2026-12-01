import { get, p, post } from './core';
import type { IsoDate, IsoDateTime, Lifecycle, Uuid } from './types';

export const APPOINTMENT_STATUSES = ['planned', 'completed', 'cancelled'] as const;
export const SUPPLEMENT_DECISIONS = ['planned', 'taking', 'paused', 'stopped', 'declined'] as const;

interface AppointmentFields {
	title: string;
	starts_at: IsoDateTime;
	ends_at: IsoDateTime | null;
	appointment_status: (typeof APPOINTMENT_STATUSES)[number];
	provider: string | null;
	location: string | null;
	prep: string | null;
}

interface SupplementPlanFields {
	name: string;
	decision: (typeof SUPPLEMENT_DECISIONS)[number];
	dose_text: string | null;
	schedule_text: string | null;
	reason_text: string | null;
	starts_on: IsoDate | null;
	ends_on: IsoDate | null;
}

interface Version {
	id: Uuid;
	status: Lifecycle;
	status_reason: string | null;
	supersedes: Uuid | null;
	recorded_at: IsoDateTime;
	effective_at: IsoDateTime | null;
	sensitivity: string[];
}

export interface Appointment extends AppointmentFields, Version {
	kind: 'appointment';
	visit_id: Uuid | null;
}

export interface SupplementPlan extends SupplementPlanFields, Version {
	kind: 'supplement_plan';
	course_id: Uuid | null;
}

type Entries = { appointment: Appointment; supplement_plan: SupplementPlan };
export type CarePlan = Entries[keyof Entries];
export type CarePlanKind = CarePlan['kind'];

type LinkChange<K extends string> = ({ [P in K]?: Uuid | null } & { keep_link?: never }) | ({ [P in K]?: never } & { keep_link: true });
type EditFields = { effective_at?: IsoDateTime | null; reason?: string };
export type AppointmentEdit = AppointmentFields & EditFields & LinkChange<'visit_id'>;
export type SupplementPlanEdit = SupplementPlanFields & EditFields & LinkChange<'course_id'>;
type Input = { appointment: AppointmentEdit; supplement_plan: SupplementPlanEdit };

const paths = { appointment: 'appointments', supplement_plan: 'supplement-plans' };
const path = (profile: string, kind: CarePlanKind) => p(profile) + '/' + paths[kind];

export const listCarePlans = <K extends CarePlanKind>(profile: string, kind: K) =>
	get<{ items: Entries[K][] }>(path(profile, kind), { history: true });

export const saveCarePlan = <K extends CarePlanKind>(profile: string, kind: K, body: Input[K], previous?: Uuid) =>
	post<Entries[K]>(path(profile, kind) + (previous ? '/' + previous + '/correct' : ''), body);

export const retractCarePlan = (profile: string, kind: CarePlanKind, id: Uuid, reason: string) =>
	post<CarePlan>(path(profile, kind) + '/' + id + '/retract', { reason });

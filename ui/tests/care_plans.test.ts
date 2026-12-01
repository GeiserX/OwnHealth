import assert from 'node:assert/strict';
import test from 'node:test';
import type { Appointment, SupplementPlan } from '../src/lib/api/care-plans.ts';
import type { RecordOut } from '../src/lib/api/types.ts';
import { appointmentTime, linkChange, linkTargets, localTime, splitVersions, targetDate } from '../src/routes/care-plans/care-plans.ts';

const version = {
	id: 'sample',
	status: 'current',
	status_reason: null,
	supersedes: null,
	recorded_at: '2030-01-01T10:00:00Z',
	effective_at: null,
	sensitivity: []
} as const;
const appointment: Appointment = {
	...version,
	sensitivity: [],
	kind: 'appointment',
	title: 'Synthetic appointment',
	starts_at: '2030-01-04T08:30:46Z',
	ends_at: null,
	appointment_status: 'planned',
	provider: null,
	location: null,
	prep: null,
	visit_id: null
};
const supplement: SupplementPlan = {
	...version,
	sensitivity: [],
	kind: 'supplement_plan',
	name: 'Synthetic supplement',
	decision: 'taking',
	dose_text: null,
	schedule_text: null,
	reason_text: null,
	starts_on: null,
	ends_on: null,
	course_id: null
};
function medication(id: string, type: string, status: RecordOut['status'] = 'current'): RecordOut {
	return { ...version, kind: 'medication', title: id, detail: { kind: type }, status, id, src: 'manual' };
}

test('appointment status and version status group independently', () => {
	const completed = { ...appointment, id: 'completed', appointment_status: 'completed' } as const;
	const cancelled = { ...appointment, id: 'cancelled', appointment_status: 'cancelled' } as const;
	const retracted = { ...supplement, status: 'retracted' } as const;
	const superseded = { ...appointment, status: 'superseded' } as const;
	const later = { ...appointment, id: 'later', starts_at: '2030-01-05T08:30:00Z' };
	const hidden = { ...supplement, status: 'provisional' } as const;
	assert.deepEqual(splitVersions([later, appointment, completed, cancelled, supplement, retracted, superseded, hidden]), {
		planned: [appointment, later],
		completed: [completed],
		cancelled: [cancelled],
		plans: [supplement],
		history: [retracted, superseded]
	});
});

test('course picking offers only current supplements and resolves earlier visible course names', () => {
	const current = medication('Synthetic current course', 'supplement');
	const previous = medication('Synthetic previous course', 'supplement', 'superseded');
	const medicine = medication('Synthetic medication', 'medication');
	const provisional = medication('Synthetic draft', 'supplement', 'provisional');
	const records = [current, previous, medicine, provisional];
	const targets = linkTargets('supplement_plan', records);
	assert.deepEqual(targets.current, [current]);
	assert.equal(targets.byId.get(previous.id)?.title, previous.title);
	assert.equal(targets.byId.size, 2);
	assert.deepEqual(linkTargets('appointment', records).current, []);
});

test('corrections keep an unchanged link even if the API withheld it', () => {
	const linked = { ...supplement, course_id: 'course-a' };
	assert.deepEqual(linkChange('course_id', '', supplement), { keep_link: true });
	assert.deepEqual(linkChange('course_id', 'course-a', linked), { keep_link: true });
	assert.deepEqual(linkChange('course_id', '', linked), { course_id: null });
	assert.deepEqual(linkChange('course_id', 'course-b', linked), { course_id: 'course-b' });
	assert.deepEqual(linkChange('visit_id', 'visit-a', null), { visit_id: 'visit-a' });
});

test('an unchanged appointment time retains its exact instant, and edited times use browser wall time', () => {
	assert.equal(appointmentTime(localTime(appointment.starts_at), appointment.starts_at), appointment.starts_at);
	assert.equal(appointmentTime('2030-01-04T08:31', appointment.starts_at), new Date(2030, 0, 4, 8, 31).toISOString());
	assert.equal(appointmentTime('', null), null);
});

test('a visit picker shows the local date and a course date stays on its calendar day', () => {
	const previousTz = process.env.TZ;
	process.env.TZ = 'Europe/Madrid';
	try {
		const visit: RecordOut = {
			...version, kind: 'visit', title: 'Synthetic visit',
			detail: { period_start: '2027-02-12T23:30:00Z' }, src: 'manual'
		};
		const course = medication('Synthetic course', 'supplement');
		course.detail.started = '2027-02-12';
		assert.equal(targetDate(visit, 'en-GB'), '13 Feb 2027');
		assert.equal(targetDate(course, 'en-GB'), '2027-02-12');
	} finally {
		if (previousTz === undefined) delete process.env.TZ;
		else process.env.TZ = previousTz;
	}
});

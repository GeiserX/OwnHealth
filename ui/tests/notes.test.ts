import assert from 'node:assert/strict';
import test from 'node:test';
import type { Directive, NoteSummary } from '../src/lib/api/notes.ts';
import { changedSources, diffCounts, groupNotes, lineDiff, mergeSources, splitDirectives } from '../src/lib/logic/notes.ts';

test('a comparison keeps shared lines and marks what changed', () => {
	const before = 'Synthetic summary\nTakes nothing daily\nNo allergies';
	const after = 'Synthetic summary\nTakes a synthetic tablet daily\nNo allergies\nNew line';
	assert.deepEqual(lineDiff(before, after), [
		{ op: 'same', text: 'Synthetic summary' },
		{ op: 'removed', text: 'Takes nothing daily' },
		{ op: 'added', text: 'Takes a synthetic tablet daily' },
		{ op: 'same', text: 'No allergies' },
		{ op: 'added', text: 'New line' }
	]);
	assert.deepEqual(diffCounts(lineDiff(before, after)!), { added: 2, removed: 1 });
});

test('identical versions compare with no changes, and every line survives the comparison', () => {
	const text = 'a\nb\nc';
	assert.deepEqual(diffCounts(lineDiff(text, text)!), { added: 0, removed: 0 });
	const diff = lineDiff('x\ny\nz', 'y\nw\nz\nq')!;
	assert.deepEqual(diff.filter((l) => l.op !== 'added').map((l) => l.text), ['x', 'y', 'z']);
	assert.deepEqual(diff.filter((l) => l.op !== 'removed').map((l) => l.text), ['y', 'w', 'z', 'q']);
});

test('a long body left unchanged compares with no changes', () => {
	// 2001 lines of "x" fit the 24000-character limit and pass the comparison's work limit squared.
	const body = Array.from({ length: 2001 }, () => 'x').join('\n');
	const diff = lineDiff(body, body);
	assert.ok(diff);
	assert.deepEqual(diffCounts(diff), { added: 0, removed: 0 });
	assert.equal(diff.length, 2001);
});

test('two long bodies too large to compare report no changed lines', () => {
	const before = Array.from({ length: 2001 }, (_, i) => 'a' + i).join('\n');
	const after = Array.from({ length: 2001 }, (_, i) => 'b' + i).join('\n');
	assert.equal(lineDiff(before, after), null);
});

test('a correction sends its citations only when they changed', () => {
	const many = Array.from({ length: 25 }, (_, i) => 'src_' + i);
	assert.equal(changedSources(many, [...many]), undefined);
	assert.deepEqual(changedSources(many, many.slice(1)), many.slice(1));
	assert.deepEqual(changedSources(['src_a', 'src_b'], ['src_b', 'src_a']), ['src_b', 'src_a']);
	assert.deepEqual(changedSources([], ['src_a']), ['src_a']);
});

const note = (id: string, kind: string, written_at: string, status: NoteSummary['status'] = 'current'): NoteSummary => ({
	id,
	kind,
	title: null,
	written_at,
	author_kind: 'person',
	lang: null,
	visit_id: null,
	appointment_id: null,
	relative_ids: [],
	quote_count: 0,
	status,
	status_reason: null,
	supersedes: null,
	sensitivity: [],
	src: 'src_synthetic',
	recorded_at: written_at
});

test('the current state and the narrative open first; older versions stay in history', () => {
	const state = note('s', 'current_state', '2030-01-02T00:00:00Z');
	const oldState = note('s0', 'current_state', '2030-01-01T00:00:00Z', 'superseded');
	const narrative = note('n', 'profile_narrative', '2029-12-01T00:00:00Z');
	const prep = note('p', 'visit_prep', '2030-01-03T00:00:00Z');
	const brief = note('b', 'doctor_brief', '2030-01-04T00:00:00Z');
	assert.deepEqual(groupNotes([oldState, prep, state, narrative, brief]), {
		currentState: state,
		narrative,
		others: [brief, prep],
		retracted: []
	});
	assert.deepEqual(groupNotes([oldState]), { currentState: null, narrative: null, others: [], retracted: [] });
});

test('retracted notes stay listed, newest first, apart from the current ones', () => {
	const kept = note('k', 'note', '2030-01-01T00:00:00Z');
	const gone = note('g', 'note', '2030-01-02T00:00:00Z', 'retracted');
	const goneState = note('gs', 'current_state', '2030-01-03T00:00:00Z', 'retracted');
	const replaced = note('r', 'note', '2030-01-04T00:00:00Z', 'superseded');
	assert.deepEqual(groupNotes([gone, kept, replaced, goneState]), {
		currentState: null,
		narrative: null,
		others: [kept],
		retracted: [goneState, gone]
	});
});

test('directives split into active, retired and history', () => {
	const base: Directive = {
		id: 'a',
		title: 'Synthetic preference',
		body: 'Synthetic text',
		directive_status: 'active',
		effective_on: null,
		author_kind: 'person',
		lifecycle: 'current',
		status_reason: null,
		supersedes: null,
		sensitivity: [],
		src: 'src_synthetic',
		recorded_at: '2030-01-01T00:00:00Z'
	};
	const retired = { ...base, id: 'r', directive_status: 'retired' } as const;
	const old = { ...base, id: 'o', lifecycle: 'superseded' } as const;
	const gone = { ...base, id: 'g', lifecycle: 'retracted' } as const;
	assert.deepEqual(splitDirectives([base, retired, old, gone]), { active: [base], retired: [retired], history: [old, gone] });
});

test('sources keep their order and drop repeats and blanks', () => {
	assert.deepEqual(mergeSources(['src_a', 'src_b'], [' src_b', 'src_c', '']), ['src_a', 'src_b', 'src_c']);
});

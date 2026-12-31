import assert from 'node:assert/strict';
import test from 'node:test';
import { jobQueries, jobSettled } from '../src/lib/logic/poll.ts';

test('job queries request every id exactly once within the 200 job limit', () => {
	const ids = Array.from({ length: 451 }, (_, i) => i + 1);
	const queries = jobQueries(ids);
	assert.deepEqual(queries.map((query) => query.limit), [200, 200, 51]);
	assert.deepEqual(queries.flatMap((query) => query.ids.split(',').map(Number)), ids);
	assert.deepEqual(jobQueries([7]), [{ ids: '7', limit: 1 }]);
	assert.deepEqual(jobQueries([]), []);
});

test('only done and dead are final answers of a job: failed can still become either', () => {
	const settled = ['queued', 'running', 'failed', 'done', 'dead'].filter((state) => jobSettled({ state }));
	assert.deepEqual(settled, ['done', 'dead']);
	assert.equal(jobSettled(undefined), false);
});

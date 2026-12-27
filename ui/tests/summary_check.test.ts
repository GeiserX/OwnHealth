// The notice beside an open doctor summary: which answer counts, how often the page asks, and that the
// notice leaves with the PDF it is about.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { summaryCheck } from '../src/lib/logic/summary_check.ts';

const settle = () => new Promise((r) => setImmediate(r));

/** A check with a clock and answers the test gives by hand. */
function bench() {
	let time = 0;
	const asked: { held: string; answer: (outdated: boolean) => void; fail: () => void }[] = [];
	const shown: boolean[] = [];
	const waiting = new Map<number, { f: () => void; at: number }>();
	let id = 0;
	const check = summaryCheck<string>({
		ask: (held) => new Promise((answer, reject) => asked.push({ held, answer, fail: () => reject(new Error('offline')) })),
		show: (outdated) => shown.push(outdated),
		gap: 100,
		same: 10,
		now: () => time,
		timers: {
			set: (f, ms) => {
				waiting.set(++id, { f, at: time + ms });
				return id;
			},
			clear: (h) => waiting.delete(h as number)
		}
	});
	const pass = (ms: number) => {
		time += ms;
		for (const [h, w] of [...waiting])
			if (w.at <= time) {
				waiting.delete(h);
				w.f();
			}
	};
	return { check, asked, shown, waiting, pass };
}

test('nothing is asked with no summary on the page, and coming back to one asks about it', async () => {
	const b = bench();
	b.check.wake();
	assert.equal(b.asked.length, 0);
	b.check.hold('first');
	assert.equal(b.asked.length, 0, 'a new summary is not asked about by itself');
	b.check.wake();
	assert.deepEqual(b.asked.map((a) => a.held), ['first']);
	b.asked[0].answer(true);
	await settle();
	assert.deepEqual(b.shown, [true]);
	b.pass(1000);
	assert.equal(b.asked.length, 1, 'there is no loop');
});

test('a slow answer about a summary that left is never shown', async () => {
	const b = bench();
	// the profile changed
	b.check.hold('alex');
	b.check.wake();
	b.check.drop();
	b.asked[0].answer(true);
	await settle();
	assert.deepEqual(b.shown, []);
	// the summary was made again
	b.check.hold('old');
	b.check.wake();
	b.check.hold('new');
	b.asked[1].answer(true);
	await settle();
	assert.deepEqual(b.shown, []);
	// the control: the new one gets its own answer, with no wait for the old one's turn
	b.check.wake();
	assert.equal(b.asked[2].held, 'new');
	b.asked[2].answer(false);
	await settle();
	assert.deepEqual(b.shown, [false]);
});

test('coming back again and again asks once per gap', async () => {
	const b = bench();
	b.check.hold('first');
	b.check.wake();
	b.asked[0].answer(false);
	await settle();
	for (let i = 0; i < 5; i++) {
		b.pass(10);
		b.check.wake();
	}
	assert.equal(b.asked.length, 1);
	assert.equal(b.waiting.size, 1);
	b.pass(49);
	assert.equal(b.asked.length, 1);
	b.pass(1);
	assert.equal(b.asked.length, 2);
});

test('a return during a question asks once more, since the answer under way may be older', async () => {
	const b = bench();
	b.check.hold('first');
	b.check.wake();
	b.pass(10);
	b.check.wake();
	b.asked[0].answer(false);
	await settle();
	assert.equal(b.asked.length, 1);
	b.pass(90);
	assert.equal(b.asked.length, 2);
	b.asked[1].answer(true);
	await settle();
	assert.deepEqual(b.shown, [false, true]);
	b.pass(1000);
	assert.equal(b.asked.length, 2);
});

test('the two events of one return ask once, before and after the answer', async () => {
	const b = bench();
	b.check.hold('first');
	// the page becomes visible and gets the focus, with the answer still under way
	b.check.wake();
	b.pass(9);
	b.check.wake();
	b.asked[0].answer(false);
	await settle();
	assert.equal(b.waiting.size, 0, 'no second question waits');
	b.pass(1000);
	assert.equal(b.asked.length, 1);
	// the answer is there before the second event
	b.check.wake();
	b.asked[1].answer(false);
	await settle();
	b.check.wake();
	assert.equal(b.waiting.size, 0);
	b.pass(1000);
	assert.equal(b.asked.length, 2);
	// the control: a return of its own is asked about
	b.check.wake();
	assert.equal(b.asked.length, 3);
});

test('a question that waits for its turn leaves with its summary', async () => {
	const b = bench();
	b.check.hold('first');
	b.check.wake();
	b.asked[0].answer(false);
	await settle();
	b.pass(10);
	b.check.wake();
	assert.equal(b.waiting.size, 1);
	b.check.drop();
	assert.equal(b.waiting.size, 0);
	b.pass(1000);
	assert.equal(b.asked.length, 1);
});

test('a failed question says nothing, and the next return asks again', async () => {
	const b = bench();
	b.check.hold('first');
	b.check.wake();
	b.asked[0].fail();
	await settle();
	assert.deepEqual(b.shown, []);
	b.pass(100);
	b.check.wake();
	b.asked[1].answer(true);
	await settle();
	assert.deepEqual(b.shown, [true]);
});

const page = readFileSync(new URL('../src/routes/summary/+page.svelte', import.meta.url), 'utf8');

test('the notice leaves with the PDF: a change of profile and a new summary both go through drop()', () => {
	const drop = page.match(/function drop\(\) \{([\s\S]*?)\n\t\}/)?.[1] ?? '';
	assert.match(drop, /check\.drop\(\);/);
	assert.match(drop, /stale = false;/);
	assert.match(page, /void prof\?\.slug;[\s\S]*?return drop;/);
	assert.match(page, /if \(prof\?\.slug !== slug\) return;\s+drop\(\);\s+pdf = [^\n]*\n\s+if \(print\) check\.hold\(\{ slug, print \}\);/);
});

test('the notice is text in a live region, and the button is outside it', () => {
	assert.match(page, /<div role="status">\{#if stale\}<div class="banner">\{t\('sum_stale'\)\}<\/div>\{\/if\}<\/div>/);
	assert.match(page, /\{#if stale\}<button class="btn remake" onclick=\{remake\} disabled=\{busy\}>\{t\('sum_remake'\)\}<\/button>\{\/if\}/);
});

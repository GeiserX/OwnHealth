// Forms speak the app's language (walkthrough W21, W50) and fill in only what they should (W11, W17).
// Every form validates through the appForm action: the browser's own bubbles ("Please fill out this
// field.") follow the browser's language, not the app's. Every text field says what the browser may
// fill in or save: a household name saved as the login, or a share PIN saved as the site's password,
// came from fields that said nothing.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync, readdirSync, statSync } from 'node:fs';
import { join, relative } from 'node:path';
import { fieldMessage, fillVars, messageText, type FieldFacts } from '../src/lib/logic/validation.ts';
import { LANGS } from '../src/lib/i18n/tables.ts';
import { dict } from '../src/lib/i18n/dict.ts';

const root = join(import.meta.dirname, '..', 'src');
function svelteFiles(dir: string): string[] {
	return readdirSync(dir).flatMap((n) => {
		const p = join(dir, n);
		return statSync(p).isDirectory() ? svelteFiles(p) : n.endsWith('.svelte') ? [p] : [];
	});
}
const sources = svelteFiles(root).map((p) => ({ file: relative(root, p), src: readFileSync(p, 'utf8') }));

/** Every start tag named `names` in a Svelte source, whole: a `>` inside quotes or `{…}` (an arrow
 *  function in an attribute) does not end it. */
function tags(src: string, names: string[]): { name: string; text: string; line: number }[] {
	const out: { name: string; text: string; line: number }[] = [];
	const re = new RegExp(`<(${names.join('|')})(?=[\\s/>])`, 'g');
	for (let m = re.exec(src); m; m = re.exec(src)) {
		let i = m.index + m[0].length;
		let depth = 0;
		let quote = '';
		for (; i < src.length; i++) {
			const c = src[i];
			if (quote) {
				if (c === quote) quote = '';
			} else if (depth > 0) {
				if (c === '{') depth++;
				else if (c === '}') depth--;
				else if (c === '"' || c === "'" || c === '`') {
					// a string inside an expression: skip it whole
					const end = src.indexOf(c, i + 1);
					i = end < 0 ? src.length : end;
				}
			} else if (c === '{') depth++;
			else if (c === '"') quote = c;
			else if (c === '>') break;
		}
		out.push({ name: m[1], text: src.slice(m.index, i + 1), line: src.slice(0, m.index).split('\n').length });
	}
	return out;
}

const NOT_TEXT = /\btype="(checkbox|radio|file|hidden|range|color|date|datetime-local|time|month|submit|button)"/;
function formsWithout(src: string): number[] {
	return tags(src, ['form'])
		.filter((x) => !/\suse:appForm\b/.test(x.text))
		.map((x) => x.line);
}
function fieldsWithoutAutocomplete(src: string): number[] {
	return tags(src, ['input', 'textarea'])
		.filter((x) => !NOT_TEXT.test(x.text) && !/\sautocomplete=/.test(x.text))
		.map((x) => x.line);
}

test('every form validates with the app’s own words (the appForm action)', () => {
	let forms = 0;
	const missing: string[] = [];
	for (const { file, src } of sources) {
		forms += tags(src, ['form']).length;
		for (const line of formsWithout(src)) missing.push(`${file}:${line}`);
	}
	assert.deepEqual(missing, []);
	assert.ok(forms >= 30, `only ${forms} forms found: the scan is broken`);
});

test('control: a form without the action, and one whose arrow function holds a >, are both read whole', () => {
	const src = '<form class="x" onsubmit={(e) => save(e)}>\n<input bind:value={a} />\n</form>\n<form use:appForm onsubmit={() => 1}></form>';
	assert.deepEqual(formsWithout(src), [1]);
	assert.deepEqual(fieldsWithoutAutocomplete(src), [2]);
	assert.deepEqual(fieldsWithoutAutocomplete('<input oninput={() => (x = 1)} autocomplete="off" />'), []);
	assert.deepEqual(fieldsWithoutAutocomplete('<input type="checkbox" bind:checked={c} />'), []);
});

test('every text field says what the browser may fill in', () => {
	const missing: string[] = [];
	for (const { file, src } of sources) for (const line of fieldsWithoutAutocomplete(src)) missing.push(`${file}:${line}`);
	assert.deepEqual(missing, []);
});

test('a password field is a login password or a secret the password manager leaves alone', () => {
	for (const { file, src } of sources) {
		for (const x of tags(src, ['input']).filter((x) => /type="password"/.test(x.text))) {
			const ac = /autocomplete="([^"]+)"/.exec(x.text)?.[1];
			if (ac === 'current-password' || ac === 'new-password') continue;
			// a secret for another service (a mailbox, a PDF, an OAuth client): never offered for saving
			assert.equal(ac, 'off', `${file}:${x.line}`);
			assert.match(x.text, /data-1p-ignore/, `${file}:${x.line}`);
		}
	}
});

test('the login name is the field the browser saves with the password (W11)', () => {
	const login = sources.find((s) => s.file.endsWith('LoginScreen.svelte'))!.src;
	const fields = tags(login, ['input']).map((x) => x.text);
	const setupName = fields.find((x) => x.includes('f.display_name'))!;
	const household = fields.find((x) => x.includes('f.household_name'))!;
	const loginName = fields.find((x) => x.includes('login.name'))!;
	assert.match(setupName, /autocomplete="username"/);
	assert.match(loginName, /autocomplete="username"/);
	assert.match(household, /autocomplete="off"/);
	assert.equal(fields.filter((x) => /autocomplete="username"/.test(x)).length, 2);
	// an invite sets only a password: a hidden field names the login it belongs to
	const enroll = sources.find((s) => s.file === join('routes', 'enroll', '+page.svelte'))!.src;
	assert.match(enroll, /<input type="text" autocomplete="username" value=\{s\.display_name\} readonly hidden \/>/);
});

const facts = (over: Partial<FieldFacts> & { validity?: Partial<FieldFacts['validity']> }): FieldFacts => ({
	tag: 'input',
	type: 'text',
	value: '',
	min: '',
	max: '',
	step: '',
	minLength: -1,
	maxLength: -1,
	custom: '',
	hint: null,
	title: '',
	...over,
	validity: {
		valueMissing: false,
		typeMismatch: false,
		patternMismatch: false,
		tooShort: false,
		tooLong: false,
		rangeUnderflow: false,
		rangeOverflow: false,
		stepMismatch: false,
		badInput: false,
		customError: false,
		...over.validity
	}
});

test('each browser check gets its own message', () => {
	assert.equal(fieldMessage(facts({})), null);
	assert.deepEqual(fieldMessage(facts({ validity: { valueMissing: true } })), { key: 'fv_required' });
	assert.deepEqual(fieldMessage(facts({ tag: 'select', type: 'select', validity: { valueMissing: true } })), { key: 'fv_required_choice' });
	assert.deepEqual(fieldMessage(facts({ type: 'checkbox', validity: { valueMissing: true } })), { key: 'fv_required_check' });
	assert.deepEqual(fieldMessage(facts({ type: 'file', validity: { valueMissing: true } })), { key: 'fv_required_file' });
	// a format error names the format: the field's hint, else its title, else a generic line
	assert.deepEqual(fieldMessage(facts({ hint: 'fv_rsid', title: 'x', validity: { patternMismatch: true } })), { key: 'fv_rsid' });
	assert.deepEqual(fieldMessage(facts({ title: ' Two letters, like ES ', validity: { patternMismatch: true } })), { text: 'Two letters, like ES' });
	assert.deepEqual(fieldMessage(facts({ validity: { patternMismatch: true } })), { key: 'fv_format' });
	assert.deepEqual(fieldMessage(facts({ type: 'email', validity: { typeMismatch: true } })), { key: 'fv_email' });
	assert.deepEqual(fieldMessage(facts({ type: 'url', validity: { typeMismatch: true } })), { key: 'fv_url' });
	assert.deepEqual(fieldMessage(facts({ value: 'abcdé', minLength: 12, validity: { tooShort: true } })), { key: 'fv_too_short', vars: { n: 12, len: 5 } });
	// the count uses minlength's own unit (UTF-16 code units): five emoji and a letter are 11, not 6
	assert.deepEqual(fieldMessage(facts({ value: '😀😀😀😀😀a', minLength: 12, validity: { tooShort: true } })), { key: 'fv_too_short', vars: { n: 12, len: 11 } });
	assert.deepEqual(fieldMessage(facts({ maxLength: 80, validity: { tooLong: true } })), { key: 'fv_too_long', vars: { n: 80 } });
	assert.deepEqual(fieldMessage(facts({ type: 'number', min: '1', validity: { rangeUnderflow: true } })), { key: 'fv_min', vars: { min: '1' } });
	assert.deepEqual(fieldMessage(facts({ type: 'number', max: '365', validity: { rangeOverflow: true } })), { key: 'fv_max', vars: { max: '365' } });
	assert.deepEqual(fieldMessage(facts({ type: 'date', min: '1900-01-01', validity: { rangeUnderflow: true } })), { key: 'fv_min_date', vars: { min: '1900-01-01' } });
	assert.deepEqual(fieldMessage(facts({ type: 'date', max: '2026-12-11', validity: { rangeOverflow: true } })), { key: 'fv_max_date', vars: { max: '2026-12-11' } });
	assert.deepEqual(fieldMessage(facts({ type: 'number', validity: { stepMismatch: true } })), { key: 'fv_whole' });
	assert.deepEqual(fieldMessage(facts({ type: 'number', step: '0.5', validity: { stepMismatch: true } })), { key: 'fv_step', vars: { step: '0.5' } });
	assert.deepEqual(fieldMessage(facts({ type: 'number', validity: { badInput: true } })), { key: 'fv_number' });
	assert.deepEqual(fieldMessage(facts({ type: 'date', validity: { badInput: true } })), { key: 'fv_date' });
	// the app's own message (setCustomValidity) wins: it is already in the reader's language
	assert.deepEqual(fieldMessage(facts({ custom: 'Escribe un número.', validity: { customError: true, valueMissing: true } })), { text: 'Escribe un número.' });
	// one set by its key (setFieldError) is looked up when it shows, so it follows the page's language
	assert.deepEqual(fieldMessage(facts({ custom: 'Write a number.', customKey: 'err_decimal', validity: { customError: true } })), { key: 'err_decimal' });
	// a key left from an error that was cleared says nothing
	assert.equal(fieldMessage(facts({ customKey: 'err_decimal' })), null);
});

test('a web address may start with http:// as well as https:// (a service on the own network), in every language', () => {
	for (const l of LANGS) {
		const text = (l.table as Record<string, string>).fv_url ?? '';
		assert.match(text, /http:\/\//, `${l.code}: ${text}`);
		assert.match(text, /https:\/\//, `${l.code}: ${text}`);
	}
});

test('a passcode received with a health link is masked, and the password manager leaves it alone', () => {
	const shc = sources.find((s) => s.file.endsWith('ShcPanel.svelte'))!.src;
	const passcode = tags(shc, ['input']).find((x) => x.text.includes('id="shl-passcode"'))!.text;
	assert.match(passcode, /type="password"/);
	assert.match(passcode, /autocomplete="off"/);
	assert.match(passcode, /data-1p-ignore/);
});

test('every message is in every language, and the Spanish one is not English', () => {
	const src = readFileSync(join(root, 'lib', 'logic', 'validation.ts'), 'utf8');
	const keys = [...new Set([...src.matchAll(/'(fv_[a-z_]+)'/g)].map((m) => m[1])), 'fv_rsid'];
	assert.ok(keys.length >= 16, keys.join(' '));
	for (const k of keys) {
		for (const l of LANGS) assert.ok(((l.table as Record<string, string>)[k] ?? '').trim(), `${l.code}: ${k}`);
		assert.notEqual((dict.es as Record<string, string>)[k], (dict.en as Record<string, string>)[k], k);
	}
	const es = (k: string) => (dict.es as Record<string, string>)[k];
	assert.equal(messageText({ key: 'fv_required' }, es), 'Rellena este campo.');
	assert.equal(messageText({ key: 'fv_too_short', vars: { n: 12, len: 5 } }, es), 'Escribe al menos 12 caracteres (ahora 5).');
	assert.equal(messageText({ key: 'fv_rsid' }, es), 'Escribe un rsID: rs seguido de números, por ejemplo rs4244285.');
	assert.equal(messageText({ text: 'as is' }, es), 'as is');
	assert.equal(fillVars('{a} and {b}', { a: 1 }), '1 and {b}');
});

test('the rsID lookup says the format it wants', () => {
	const genome = sources.find((s) => s.file === join('routes', 'genome', '+page.svelte'))!.src;
	const rsid = tags(genome, ['input']).find((x) => x.text.includes('id="rsid"'))!.text;
	assert.match(rsid, /pattern="rs\\d\+"/);
	assert.match(rsid, /data-hint="fv_rsid"/);
});

// A new profile's country comes from the browser's region, never a fixed default; it is picked by name.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { browserCountry, countryName, countryOptions, COUNTRY_CODES } from '../src/lib/logic/country.ts';

test('the first browser language with a region names the country', () => {
	assert.equal(browserCountry(['en-US', 'en']), 'US');
	assert.equal(browserCountry(['de', 'de-AT']), 'AT');
	assert.equal(browserCountry(['pt-BR']), 'BR');
});

test('a bare language or no language gives no guess, so Spain is never the default', () => {
	assert.equal(browserCountry(['en']), '');
	assert.equal(browserCountry([]), '');
	assert.equal(browserCountry(undefined), '');
	assert.equal(browserCountry(['not a tag']), '');
});

test('a region that is not a country (es-419) gives no guess', () => {
	assert.equal(browserCountry(['es-419']), '');
});

test('countries are named and sorted in the reader language', () => {
	assert.equal(countryName('ES', 'en-GB'), 'Spain');
	assert.equal(countryName('DE', 'es-ES'), 'Alemania');
	const opts = countryOptions('en-GB');
	assert.equal(opts.length, COUNTRY_CODES.length);
	const names = opts.map((o) => o.name);
	assert.deepEqual(names, [...names].sort(new Intl.Collator('en-GB').compare));
});

test('a stored code the list lacks stays selectable', () => {
	assert.ok(countryOptions('en-GB', 'XK').some((o) => o.code === 'XK'));
	assert.ok(!countryOptions('en-GB', 'ES').some((o, i, a) => a.findIndex((x) => x.code === o.code) !== i));
});

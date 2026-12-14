import test from 'node:test';
import assert from 'node:assert/strict';

import { indexByDeclaredName } from '../out/inline_values.js';

const index = (...names) => {
	const map = indexByDeclaredName(names.map((name) => ({ name, summary: name })));
	return (declared) => map.get(declared)?.summary;
};

test('finds nested signals by declared name at any depth', () => {
	const get = index('req', 'alu__s1_result', 'core__alu__acc');
	assert.equal(get('req'), 'req');
	assert.equal(get('s1_result'), 'alu__s1_result');
	assert.equal(get('acc'), 'core__alu__acc');
	assert.equal(get('alu__s1_result'), 'alu__s1_result');
});

test('keeps leading underscores in the declared name', () => {
	const get = index('alu___reg_0');
	assert.equal(get('_reg_0'), 'alu___reg_0');
	assert.equal(get('reg_0'), undefined);
});

test('prefers a top-level signal regardless of order', () => {
	assert.equal(index('u0__acc', 'acc')('acc'), 'acc');
	assert.equal(index('acc', 'u0__acc')('acc'), 'acc');
});

test('shows no value when several instances share the name', () => {
	const get = index('u0__acc', 'u1__acc', 'u2__acc');
	assert.equal(get('acc'), undefined);
	assert.equal(get('u1__acc'), 'u1__acc');
});

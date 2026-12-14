import test from 'node:test';
import assert from 'node:assert/strict';

import { buildInlineValueIndex } from '../out/inline_values.js';

const build = (entries) => {
	const idx = buildInlineValueIndex(
		entries.map(([module, scopePath, name, summary]) => ({
			module,
			scopePath,
			name,
			summary,
		})),
	);
	return (mod, name) => idx.get(mod, name)?.summary;
};

test('resolves signals per source module without collisions across modules', () => {
	const get = build([
		['Top', [], 'req', 'top_req'],
		['PipelinedAlu', ['alu'], 'req', 'alu_req'],
		['PipelinedAlu', ['alu'], 's1_result', '42'],
		['PipelinedAlu', ['alu'], '_reg_0', '1'],
		['PipelinedAlu', ['alu'], 'inner__sum', '99'],
	]);
	assert.equal(get('Top', 'req'), 'top_req');
	assert.equal(get('PipelinedAlu', 'req'), 'alu_req');
	assert.equal(get('PipelinedAlu', 's1_result'), '42');
	assert.equal(get('PipelinedAlu', '_reg_0'), '1');
	assert.equal(get('PipelinedAlu', 'inner__sum'), '99');
	assert.equal(get('Top', 's1_result'), undefined);
});

test('resolves same-named signals in distinct single-instance submodules', () => {
	const get = build([
		['ModA', ['a'], 'count', '10'],
		['ModB', ['b'], 'count', '20'],
	]);
	assert.equal(get('ModA', 'count'), '10');
	assert.equal(get('ModB', 'count'), '20');
});

test('suppresses overlay when multiple instances share the same source module', () => {
	const get = build([
		['Top', [], 'out', '32'],
		['LeafStage', ['core', 'u0'], 'acc', '11'],
		['LeafStage', ['core', 'u1'], 'acc', '21'],
	]);
	assert.equal(get('Top', 'out'), '32');
	assert.equal(get('LeafStage', 'acc'), undefined);
});

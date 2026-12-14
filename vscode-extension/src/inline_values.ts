export interface SignalInlineValue {
	/** Declared signal or port name inside its module (e.g. `req`, `s1_result`). */
	name: string;
	/** Source module name owning this declaration (e.g. `Top`, `PipelinedAlu`). */
	module: string;
	/** Instance path from root to this scope (empty for top-level module). */
	scopePath: string[];
	summary: string;
	isBubble?: boolean;
	kind?: string;
}

export interface InlineValueIndex {
	get(moduleName: string, declaredName: string): SignalInlineValue | undefined;
	readonly size: number;
}

/**
 * Indexes simulated signals by `(sourceModule, declaredName)` using the `.neowave` module hierarchy.
 *
 * - Signals in different modules never collide even when they share a declared name
 *   (e.g. `Top.req` and `PipelinedAlu.req`, or `ModA.count` and `ModB.count`).
 * - If a module has multiple instances in the design (e.g. `u0` and `u1` of `LeafStage`),
 *   no single value is right for its source declarations, so lookups for that module return `undefined`.
 */
export function buildInlineValueIndex(values: SignalInlineValue[]): InlineValueIndex {
	const instancesByModule = new Map<string, Set<string>>();
	for (const v of values) {
		const instKey = v.scopePath.join('.');
		let insts = instancesByModule.get(v.module);
		if (!insts) {
			insts = new Set();
			instancesByModule.set(v.module, insts);
		}
		insts.add(instKey);
	}

	const byModuleAndName = new Map<string, Map<string, SignalInlineValue>>();
	let total = 0;
	for (const v of values) {
		const insts = instancesByModule.get(v.module);
		if (!insts || insts.size !== 1) {
			continue;
		}
		let modMap = byModuleAndName.get(v.module);
		if (!modMap) {
			modMap = new Map();
			byModuleAndName.set(v.module, modMap);
		}
		if (!modMap.has(v.name)) {
			total++;
		}
		modMap.set(v.name, v);
	}

	return {
		get(moduleName: string, declaredName: string): SignalInlineValue | undefined {
			return byModuleAndName.get(moduleName)?.get(declaredName);
		},
		size: total,
	};
}

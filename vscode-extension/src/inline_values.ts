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

export interface InlineAnnotation {
	/** Zero-based line of the declaration. */
	line: number;
	/** Declared name of the signal. */
	name: string;
	/** Text to show after the line, e.g. `[UnionPipe c=4] = .Valid(-15)`. */
	text: string;
	isBubble: boolean;
}

/** Finds the declarations in `.neo` source that have a value in `index`. */
export function annotateSource(
	lines: readonly string[],
	index: InlineValueIndex,
	cycle: number,
	sourceLabel?: string,
): InlineAnnotation[] {
	// Track enclosing module declaration so values are scoped to the exact source module.
	const modRe = /^\s*(?:pub\s+)?module\s+([A-Za-z_][A-Za-z0-9_]*)\b/;
	const topItemRe = /^\s*(?:pub\s+)?(?:fn|struct|enum|union|interface)\s+/;
	// Match Neo declarations: `input foo:`, `output bar:`, `reg s1:`, `logic x =`, `let y =`, `wire z:`
	const declRe = /^\s*(?:pub\s+)?(?:input|output|reg|logic|let|wire)\s+([A-Za-z_][A-Za-z0-9_]*)\b/;
	const prefix = sourceLabel ? `[${sourceLabel} c=${cycle}]` : `[c=${cycle}]`;
	const out: InlineAnnotation[] = [];
	let currentModule: string | undefined;

	lines.forEach((text, line) => {
		const modMatch = modRe.exec(text);
		if (modMatch) {
			currentModule = modMatch[1];
			return;
		}
		if (topItemRe.test(text)) {
			currentModule = undefined;
			return;
		}
		const name = declRe.exec(text)?.[1];
		const val = currentModule && name ? index.get(currentModule, name) : undefined;
		if (!name || !val) {
			return;
		}
		const summary = val.summary.length > 72 ? val.summary.slice(0, 69) + '…' : val.summary;
		out.push({ line, name, text: `${prefix} = ${summary}`, isBubble: Boolean(val.isBubble) });
	});
	return out;
}

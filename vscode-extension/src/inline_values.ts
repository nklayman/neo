export interface SignalInlineValue {
	name: string;
	summary: string;
	isBubble?: boolean;
	kind?: string;
}

/**
 * Indexes simulated signals by the name they are declared with in `.neo` source.
 *
 * The simulator flattens the instance tree, so register `acc` of instance `u0` is named
 * `u0__acc`. Such a signal is also indexed by its declared name (`acc`), unless:
 * - a top-level signal has that name, which then takes precedence; or
 * - several nested signals share it (e.g. two instances of one module). No single value is
 *   right for that declaration, so it gets none.
 */
export function indexByDeclaredName(values: SignalInlineValue[]): Map<string, SignalInlineValue> {
	const nested = new Map<string, SignalInlineValue | undefined>();
	for (const v of values) {
		// Split at the start of the last run of underscores: `alu___reg_0` declares `_reg_0`.
		const leaf = /^.*[^_]__(.+)$/.exec(v.name)?.[1];
		if (leaf !== undefined) {
			nested.set(leaf, nested.has(leaf) ? undefined : v);
		}
	}

	const index = new Map<string, SignalInlineValue>();
	for (const [leaf, v] of nested) {
		if (v) {
			index.set(leaf, v);
		}
	}
	for (const v of values) {
		index.set(v.name, v);
	}
	return index;
}

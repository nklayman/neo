export interface FolderRef {
	readonly uri: string;
}

export interface LspRelativePatternFilter {
	readonly scheme: 'file';
	readonly language: 'neo';
	readonly pattern: {
		readonly baseUri: string;
		readonly pattern: string;
	};
}

export interface ToolingSettings {
	readonly enable: boolean;
	readonly binaryPath: string;
	readonly options: Record<string, unknown>;
}

/**
 * Normalizes a directory URI string so it always ends with `/` and uses
 * consistent lowercase Windows drive letters for reliable prefix comparisons.
 */
export function normalizeFolderUri(uri: string): string {
	let normalized = uri.replace(/^file:\/\/\/([A-Za-z])(?:%3A|:)\//, (_m, drive: string) => {
		return `file:///${drive.toLowerCase()}:/`;
	});
	if (!normalized.endsWith('/')) {
		normalized += '/';
	}
	return normalized;
}

/**
 * Returns the outermost enclosing folder from [allFolders] that contains
 * [target], or [target] itself if none encloses it.
 */
export function findOutermostFolder<T extends FolderRef>(
	target: T,
	allFolders: readonly T[],
): T {
	const targetNorm = normalizeFolderUri(target.uri);
	const sorted = [...allFolders].sort(
		(a, b) => normalizeFolderUri(a.uri).length - normalizeFolderUri(b.uri).length,
	);
	for (const candidate of sorted) {
		const candidateNorm = normalizeFolderUri(candidate.uri);
		if (targetNorm.startsWith(candidateNorm)) {
			return candidate;
		}
	}
	return target;
}

/**
 * Builds an LSP RelativePattern document filter scoped to [folderUri] that is
 * safe on Windows paths and paths containing glob metacharacters.
 */
export function buildFolderDocumentSelector(folderUri: string): LspRelativePatternFilter {
	return {
		scheme: 'file',
		language: 'neo',
		pattern: {
			baseUri: folderUri,
			pattern: '**/*',
		},
	};
}

/**
 * Builds an LSP RelativePattern document filter scoped to a single loose file
 * outside any workspace folder. Decodes percent-encoded URI segments and
 * escapes glob metacharacters so filenames with spaces or `[...]` match reliably.
 */
export function buildSingleFileDocumentSelector(fileUri: string): LspRelativePatternFilter {
	const lastSlash = fileUri.lastIndexOf('/');
	const baseUri = lastSlash >= 0 ? fileUri.slice(0, lastSlash + 1) : fileUri;
	const rawName = lastSlash >= 0 ? fileUri.slice(lastSlash + 1) : fileUri;
	let decodedName = rawName;
	try {
		decodedName = decodeURIComponent(rawName);
	} catch {
		decodedName = rawName;
	}
	const escapedName = decodedName.replace(/[*?[\]{}]/g, '\\$&');
	return {
		scheme: 'file',
		language: 'neo',
		pattern: {
			baseUri,
			pattern: escapedName,
		},
	};
}

export function resolveToolingSettings(raw: {
	readonly enable?: unknown;
	readonly binaryPath?: unknown;
	readonly options?: unknown;
}): ToolingSettings {
	const enable = typeof raw.enable === 'boolean' ? raw.enable : true;
	const binaryPath =
		typeof raw.binaryPath === 'string' && raw.binaryPath.trim().length > 0
			? raw.binaryPath.trim()
			: 'neo';
	const options =
		raw.options !== null && typeof raw.options === 'object' && !Array.isArray(raw.options)
			? (raw.options as Record<string, unknown>)
			: {};
	return { enable, binaryPath, options };
}

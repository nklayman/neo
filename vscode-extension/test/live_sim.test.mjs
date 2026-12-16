import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import Module from 'node:module';
import { createRequire } from 'node:module';

const createdPanels = [];
const infoMessages = [];
let nextSaveUri;
let saveDialogCalls = 0;

async function waitFor(predicate, timeoutMs = 3000) {
	const deadline = Date.now() + timeoutMs;
	while (!predicate()) {
		if (Date.now() >= deadline) {
			throw new Error('Timed out waiting for test condition');
		}
		await new Promise((r) => setTimeout(r, 10));
	}
}

const originalLoad = Module._load;
Module._load = function (request, parent, isMain) {
	if (request === 'vscode') {
		return {
			ViewColumn: { Beside: 2 },
			Uri: {
				file(fsPath) {
					return { fsPath, scheme: 'file', toString: () => `file://${fsPath}` };
				},
			},
			window: {
				createWebviewPanel(viewType, title) {
					let messageHandler;
					let disposeHandler;
					let isDisposed = false;
					const posted = [];
					const panel = {
						viewType,
						title,
						posted,
						disposeCalls: 0,
						webview: {
							html: '',
							onDidReceiveMessage(cb) {
								messageHandler = cb;
								return {
									dispose() {
										messageHandler = undefined;
									},
								};
							},
							postMessage(msg) {
								posted.push(msg);
								return Promise.resolve(true);
							},
						},
						onDidDispose(cb) {
							disposeHandler = cb;
							return {
								dispose() {
									disposeHandler = undefined;
								},
							};
						},
						async emitMessage(msg) {
							await messageHandler?.(msg);
						},
						dispose() {
							if (isDisposed) {
								return;
							}
							isDisposed = true;
							this.disposeCalls += 1;
							disposeHandler?.();
						},
					};
					createdPanels.push(panel);
					return panel;
				},
				showSaveDialog: async () => {
					saveDialogCalls += 1;
					return nextSaveUri;
				},
				showInformationMessage(msg) {
					infoMessages.push(msg);
					return Promise.resolve(undefined);
				},
			},
		};
	}
	return originalLoad.call(this, request, parent, isMain);
};

const require = createRequire(import.meta.url);
const { LiveSimSession } = require('../out/live_sim.js');
const { Uri } = require('vscode');

const SIM_SCRIPT = `
const fs = require('fs');
const path = require('path');
const readline = require('readline');

const targetFile = process.argv[2];
const scenario = path.basename(targetFile, '.neo');
const dir = path.dirname(targetFile);

const rl = readline.createInterface({ input: process.stdin });
rl.on('line', (line) => {
  const req = JSON.parse(line);
  if (req.cmd === 'quit') {
    process.exit(0);
  }
  if (scenario === 'epipe') {
    process.stdout.write(JSON.stringify({ ok: true, cycle: 0 }) + '\\n');
    rl.close();
    process.stdin.destroy();
    setTimeout(() => process.exit(0), 500);
    return;
  }
  if (scenario === 'exit0') {
    const countFile = path.join(dir, 'exit0.count');
    const prev = fs.existsSync(countFile) ? Number(fs.readFileSync(countFile, 'utf8')) : 0;
    fs.writeFileSync(countFile, String(prev + 1));
    if (prev === 0) {
      process.exit(0);
    }
    process.stdout.write(JSON.stringify({ ok: true, respawned: true, cmd: req.cmd }) + '\\n');
    return;
  }
  if (scenario === 'stderr') {
    process.stderr.write('simulated crash on stderr\\n');
    process.exit(2);
  }
  if (scenario === 'rpc') {
    const logFile = path.join(dir, 'rpc.log');
    fs.appendFileSync(logFile, JSON.stringify(req) + '\\n');
    if (req.cmd === 'step' || req.cmd === 'reset') {
      process.stdout.write(JSON.stringify({
        ok: true,
        cycle: req.cmd === 'reset' ? 0 : 1,
        frames: [{ c: req.cmd === 'reset' ? 0 : 1, d: [] }],
      }) + '\\n');
      return;
    }
    process.stdout.write(JSON.stringify({ ok: true }) + '\\n');
  }
});
`;

function makeSession(binaryPath, neoPath, onDispose) {
	const overlays = {
		clearedWith: [],
		update() {},
		clear(owner) {
			this.clearedWith.push(owner);
		},
	};
	const log = { info() {}, warn() {}, error() {} };
	const session = new LiveSimSession(binaryPath, Uri.file(neoPath), overlays, log, onDispose);
	const panel = createdPanels.at(-1);
	return { session, panel, overlays };
}

test('LiveSimSession rejects pending RPC on unexpected exit 0 and respawns on next RPC', async () => {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'neo-live-sim-'));
	fs.writeFileSync(path.join(tmpDir, 'sim'), SIM_SCRIPT, 'utf8');
	const { session, panel } = makeSession(process.execPath, path.join(tmpDir, 'exit0.neo'));
	try {
		await assert.rejects(session.sendRpc({ cmd: 'info' }), /Process exited with code 0/);
		assert.equal(panel.posted.filter((m) => m.type === 'error').length, 0);
		assert.equal(session.proc, undefined);

		const resp = await session.sendRpc({ cmd: 'step', cycles: 1 });
		assert.equal(resp.ok, true);
		assert.equal(resp.respawned, true);
	} finally {
		session.dispose();
		fs.rmSync(tmpDir, { recursive: true, force: true });
	}
});

test('LiveSimSession rejects with stderr detail and posts error banner on non-zero exit', async () => {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'neo-live-sim-'));
	fs.writeFileSync(path.join(tmpDir, 'sim'), SIM_SCRIPT, 'utf8');
	const { session, panel } = makeSession(process.execPath, path.join(tmpDir, 'stderr.neo'));
	try {
		await assert.rejects(session.sendRpc({ cmd: 'info' }), /simulated crash on stderr/);
		const errors = panel.posted.filter((m) => m.type === 'error');
		assert.equal(errors.length, 1);
		assert.match(errors[0].message, /simulated crash on stderr/);
		assert.equal(session.proc, undefined);
	} finally {
		session.dispose();
		fs.rmSync(tmpDir, { recursive: true, force: true });
	}
});

test('LiveSimSession handles ENOENT spawn failure cleanly without duplicate close errors', async () => {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'neo-live-sim-'));
	const missingBin = path.join(tmpDir, 'missing-neo-binary');
	const { session, panel } = makeSession(missingBin, path.join(tmpDir, 'missing.neo'));
	try {
		await assert.rejects(session.sendRpc({ cmd: 'info' }), /ENOENT/);
		// Allow any pending close event to settle.
		await new Promise((r) => setTimeout(r, 20));
		assert.equal(session.proc, undefined);
		const errors = panel.posted.filter((m) => m.type === 'error');
		assert.equal(errors.length, 1);
		assert.match(errors[0].message, /ENOENT/);
	} finally {
		session.dispose();
		fs.rmSync(tmpDir, { recursive: true, force: true });
	}
});

test('LiveSimSession handles closed stdin / EPIPE without throwing uncaught stream errors', async () => {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'neo-live-sim-'));
	fs.writeFileSync(path.join(tmpDir, 'sim'), SIM_SCRIPT, 'utf8');
	const { session } = makeSession(process.execPath, path.join(tmpDir, 'epipe.neo'));
	try {
		const first = await session.sendRpc({ cmd: 'info' });
		assert.equal(first.ok, true);
		await new Promise((r) => setTimeout(r, 30));
		await assert.rejects(session.sendRpc({ cmd: 'step', cycles: 1 }), /EPIPE|closed|not running|exited|destroyed/i);
	} finally {
		session.dispose();
		fs.rmSync(tmpDir, { recursive: true, force: true });
	}
});

test('LiveSimSession.dispose is idempotent, disposes panel once, and invokes onDispose once', () => {
	let disposeCallbacks = 0;
	const { session, panel, overlays } = makeSession(process.execPath, '/tmp/dispose.neo', () => {
		disposeCallbacks += 1;
	});
	session.dispose();
	session.dispose();
	assert.equal(panel.disposeCalls, 1);
	assert.equal(disposeCallbacks, 1);
	assert.equal(overlays.clearedWith.length, 1);
	assert.equal(overlays.clearedWith[0], session);

	let panelCloseCallbacks = 0;
	const second = makeSession(process.execPath, '/tmp/dispose2.neo', () => {
		panelCloseCallbacks += 1;
	});
	second.panel.dispose();
	assert.equal(second.panel.disposeCalls, 1);
	assert.equal(panelCloseCallbacks, 1);
	assert.equal(second.overlays.clearedWith[0], second.session);
});

test('LiveSimSession handles step, reset, saveNeoWave, and exportVcd messages consistently', async () => {
	const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'neo-live-sim-'));
	fs.writeFileSync(path.join(tmpDir, 'sim'), SIM_SCRIPT, 'utf8');
	infoMessages.length = 0;
	saveDialogCalls = 0;
	const { session, panel } = makeSession(process.execPath, path.join(tmpDir, 'rpc.neo'));
	try {
		await panel.emitMessage({ type: 'step', cycles: 3 });
		await waitFor(() => panel.posted.filter((m) => m.type === 'liveAppendFrames').length === 1);
		await panel.emitMessage({ type: 'reset', cycles: 2 });
		await waitFor(() => panel.posted.filter((m) => m.type === 'liveAppendFrames').length === 2);

		nextSaveUri = undefined;
		await panel.emitMessage({ type: 'saveNeoWave' });
		await waitFor(() => saveDialogCalls === 1);
		await panel.emitMessage({ type: 'exportVcd' });
		await waitFor(() => saveDialogCalls === 2);

		nextSaveUri = Uri.file(path.join(tmpDir, 'out.neowave'));
		await panel.emitMessage({ type: 'saveNeoWave' });
		await waitFor(() => infoMessages.length === 1);
		nextSaveUri = Uri.file(path.join(tmpDir, 'out.vcd'));
		await panel.emitMessage({ type: 'exportVcd' });
		await waitFor(() => infoMessages.length === 2);

		const appended = panel.posted.filter((m) => m.type === 'liveAppendFrames');
		assert.deepEqual(appended, [
			{ type: 'liveAppendFrames', cycle: 1, frames: [{ c: 1, d: [] }] },
			{ type: 'liveAppendFrames', cycle: 0, frames: [{ c: 0, d: [] }] },
		]);

		const rpcLines = fs
			.readFileSync(path.join(tmpDir, 'rpc.log'), 'utf8')
			.trim()
			.split('\n')
			.map((l) => JSON.parse(l));
		assert.deepEqual(rpcLines, [
			{ cmd: 'step', cycles: 3 },
			{ cmd: 'reset', cycles: 2 },
			{ cmd: 'export', format: 'neowave', path: path.join(tmpDir, 'out.neowave') },
			{ cmd: 'export', format: 'vcd', path: path.join(tmpDir, 'out.vcd') },
		]);

		assert.deepEqual(infoMessages, [
			'Saved waveform to out.neowave',
			'Exported VCD to out.vcd',
		]);
	} finally {
		session.dispose();
		fs.rmSync(tmpDir, { recursive: true, force: true });
	}
});

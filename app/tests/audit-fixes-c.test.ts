import test from 'node:test';
import assert from 'node:assert/strict';
import {ABI, EngineError, STATUS, type ErrorDetail, type LuaEngine} from '@stormcat-works/storm-lua-engine';
import {MappedExecution} from '../shared/mapped-execution.js';
import {PlaygroundSession} from '../shared/session.js';
import {RuntimeClient, type RuntimeWorkerLike} from '../web/runtime-client.js';
import type {Artifact, ValidateMap} from '../shared/source-map.js';

function makeArtifact(): {artifact: Artifact; validate: ValidateMap} {
  const code = 'function onTick()\n  while true do end\nend';
  const artifact: Artifact = {
    kind: 'storm-lua-artifact',
    version: 1,
    code,
    map: JSON.stringify({
      version: 3,
      sources: ['main.lua'],
      sourcesContent: [code],
      names: [],
      mappings: '',
    }),
  };
  const validate: ValidateMap = () => ({
    version: 1,
    integrity: 'test-integrity-1',
    compilation: {environment: 'game', hostBindings: []},
    sources: [{id: 0, name: 'main.lua', content: code}],
    origins: [],
    mappings: [],
    contexts: [],
    reasons: [],
    dispositions: [],
  } as unknown as ReturnType<ValidateMap>);
  return {artifact, validate};
}

test('W-03: MappedExecution preserves EngineError.detail.location and detail.stack fallback', async () => {
  let nextError: Error | undefined;
  const fakeVm = {
    load: () => 'completed',
    tick: () => {
      if (nextError) throw nextError;
      return 'completed';
    },
    stack: () => [],
    io: {
      inputNumbers: new Float64Array(32),
      inputBooleans: new Uint8Array(32),
      outputNumbers: new Float64Array(32),
      outputBooleans: new Uint8Array(32),
    },
    dispose: () => {},
  };
  const fakeEngine = {
    createVehicle: () => fakeVm,
  } as unknown as LuaEngine;

  const {artifact, validate} = makeArtifact();
  const exec = new MappedExecution(async () => fakeEngine, validate);
  const loaded = await exec.load(artifact);
  assert.equal(loaded.outcome, 'completed');

  // Case 1: timeout error with detail.location (no chunk name in message)
  const timeoutDetail: ErrorDetail = {
    stage: 'timeout',
    location: {chunk: loaded.chunk, line: 2},
    stack: [{level: 0, source: loaded.chunk, line: 2, functionName: 'onTick'}],
  };
  nextError = new EngineError(
    STATUS.lua,
    'max execution time exceeded (1000ms). stopped at line 2',
    timeoutDetail,
  );
  const r1 = exec.operate(loaded.artifact, 'tick');
  assert.equal(r1.outcome, 'error');
  const errLocs1 = r1.locations.filter(l => l.kind === 'error');
  assert.equal(errLocs1.length, 1);
  assert.equal(errLocs1[0]!.chunk, loaded.chunk);
  assert.equal(errLocs1[0]!.line, 2);

  // Case 2: error("boom", 0) with detail.location
  const err0Detail: ErrorDetail = {
    stage: 'runtime',
    location: {chunk: loaded.chunk, line: 2},
    stack: [{level: 0, source: '=[C]', line: -1, functionName: 'error'}],
  };
  nextError = new EngineError(STATUS.lua, 'boom', err0Detail);
  const r2 = exec.operate(loaded.artifact, 'tick');
  const errLocs2 = r2.locations.filter(l => l.kind === 'error');
  assert.equal(errLocs2.length, 1);
  assert.equal(errLocs2[0]!.line, 2);

  // Case 3: detail.location is null, falls back to first positive-line frame in detail.stack
  const stackFallbackDetail: ErrorDetail = {
    stage: 'runtime',
    location: null,
    stack: [
      {level: 0, source: '=[C]', line: -1, functionName: 'error'},
      {level: 1, source: loaded.chunk, line: 3, functionName: 'onTick'},
    ],
  };
  nextError = new EngineError(STATUS.lua, 'plain error', stackFallbackDetail);
  const r3 = exec.operate(loaded.artifact, 'tick');
  const errLocs3 = r3.locations.filter(l => l.kind === 'error');
  assert.equal(errLocs3.length, 1);
  assert.equal(errLocs3[0]!.chunk, loaded.chunk);
  assert.equal(errLocs3[0]!.line, 3);

  // Case 4: no detail at all -> falls back to regex match in message
  nextError = new Error(loaded.chunk.slice(1) + ':2: attempt to index nil');
  const r4 = exec.operate(loaded.artifact, 'tick');
  const errLocs4 = r4.locations.filter(l => l.kind === 'error');
  assert.equal(errLocs4.length, 1);
  assert.equal(errLocs4[0]!.line, 2);

  exec.dispose();
});

class MockWorker extends EventTarget implements RuntimeWorkerLike {
  terminated = false;
  posted: unknown[] = [];
  postMessage(message: unknown): void {
    this.posted.push(message);
  }
  terminate(): void {
    this.terminated = true;
  }
}

test('W-05: RuntimeClient rejects requests after dispose/error and invokes onDispose once', async () => {
  const worker = new MockWorker();
  let disposeCount = 0;
  const client = new RuntimeClient(worker, () => {
    disposeCount += 1;
  });

  const inFlight = client.request({op: 'tick'});
  const errEvent = new Event('error');
  Object.defineProperty(errEvent, 'message', {value: 'worker crashed'});
  worker.dispatchEvent(errEvent);

  await assert.rejects(() => inFlight, /worker crashed/);
  assert.equal(client.disposed, true);
  assert.equal(worker.terminated, true);
  assert.equal(disposeCount, 1);

  // Subsequent request must reject immediately rather than hanging
  const postedBefore = worker.posted.length;
  await assert.rejects(() => client.request({op: 'tick'}), /終了/);
  assert.equal(worker.posted.length, postedBefore);

  // Calling dispose again is a no-op
  client.dispose();
  assert.equal(disposeCount, 1);
});

test('W-06: PlaygroundSession caps addon gameTicks at i32 max (2147483647)', async () => {
  const mockModuleSource = [
    'export default async function init() {',
    '  const memory = new WebAssembly.Memory({initial: 2});',
    '  const bytes = new Uint8Array(memory.buffer);',
    '  const encoder = new TextEncoder();',
    '  let respLen = 0;',
    '  const respOffset = 16384;',
    '  const writeResp = (v) => { const e = encoder.encode(JSON.stringify(v)); bytes.set(e, respOffset); respLen = e.length; };',
    '  return {',
    '    wasmMemory: memory,',
    '    HEAPU8: bytes,',
    '    _sle_abi_version: () => ' + ABI.abiVersion + ',',
    '    _sle_capabilities: () => ' + ABI.capabilities + ',',
    '    _sle_error_status: () => 0,',
    '    _sle_error_ptr: () => 0,',
    '    _sle_error_len: () => 0,',
    '    _sle_alloc: () => 1024,',
    '    _sle_dealloc: () => 0,',
    '    _sle_response_ptr: () => respOffset,',
    '    _sle_response_len: () => respLen,',
    '    _sle_new_addon: () => 1,',
    '    _sle_mode: () => 2,',
    '    _sle_addon: () => { writeResp(null); return 0; },',
    '    _sle_drain_log_records: () => { writeResp([]); return 0; },',
    '    _sle_dispose: () => 0,',
    '  };',
    '}',
  ].join('\n');
  const moduleUrl = 'data:text/javascript;base64,' + Buffer.from(mockModuleSource, 'utf8').toString('base64');

  const session = new PlaygroundSession({
    runtime: {moduleUrl},
    compiler: {},
    raster: {},
  });

  await session.execute({op: 'createAddon', id: 'a1'});
  for (const gameTicks of [0, -1, -2147483648, 2147483647]) {
    const ok = await session.execute({op: 'tick', id: 'a1', gameTicks});
    assert.deepEqual(ok, {outcome: 'completed'});
  }

  await assert.rejects(
    () => session.execute({op: 'tick', id: 'a1', gameTicks: 2147483648}),
    /2147483647/,
  );
  await assert.rejects(
    () => session.execute({op: 'tick', id: 'a1', gameTicks: -2147483649}),
    /-2147483648/,
  );
  await assert.rejects(
    () => session.execute({op: 'tick', id: 'a1', count: 0}),
    /1〜4096/,
  );

  session.dispose();
});

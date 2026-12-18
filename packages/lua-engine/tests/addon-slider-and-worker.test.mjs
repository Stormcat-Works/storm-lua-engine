import {test} from 'node:test';
import assert from 'node:assert/strict';
import {Bridge} from '../dist/bridge.js';
import {AddonVm, ABI} from '../dist/index.js';
import {CompilerWorkerClient, serveCompiler} from '../dist/compiler-worker.js';
import {numberBits} from '../dist/properties.js';

function addonBackend(propertiesJson) {
  const memory = {buffer: new ArrayBuffer(65536)};
  const bytes = new Uint8Array(memory.buffer);
  const encoder = new TextEncoder();
  let respLen = 0;
  const respOffset = 16384;
  const functions = {
    abi_version: () => ABI.abiVersion,
    capabilities: () => ABI.capabilities,
    mode: () => 2,
    error_status: () => 0,
    alloc: (len) => (len <= 8192 ? 1024 : 0),
    dealloc: () => 0,
    addon: (_handle, _ptr, _len) => {
      const encoded = encoder.encode(JSON.stringify(propertiesJson));
      bytes.set(encoded, respOffset);
      respLen = encoded.length;
      return 0;
    },
    response_ptr: () => respOffset,
    response_len: () => respLen,
    error_ptr: () => 0,
    error_len: () => 0,
    dispose: () => 0,
  };
  return {memory, functions};
}

test('W-01: AddonVm.menuProperties decodes NaN, +/-Infinity, -0.0, and finite slider bits losslessly', () => {
  const payload = [
    {
      kind: 'slider',
      label: Array.from(new TextEncoder().encode('special')),
      minBits: numberBits(Number.NaN),
      maxBits: numberBits(Number.POSITIVE_INFINITY),
      incrementBits: numberBits(Number.NEGATIVE_INFINITY),
      defaultBits: numberBits(-0),
    },
    {
      kind: 'slider',
      label: Array.from(new TextEncoder().encode('finite')),
      minBits: numberBits(1.5),
      maxBits: numberBits(10.25),
      incrementBits: numberBits(0.5),
      defaultBits: numberBits(2.0),
    },
    {
      kind: 'slider',
      label: Array.from(new TextEncoder().encode('legacy')),
      min: 0,
      max: 100,
      increment: 1,
      default: 50,
    },
  ];
  const vm = new AddonVm(new Bridge(addonBackend(payload)), 1, undefined, () => {});
  const props = vm.menuProperties();
  assert.equal(props.length, 3);

  assert.equal(props[0].kind, 'slider');
  assert.ok(Number.isNaN(props[0].min));
  assert.equal(props[0].max, Number.POSITIVE_INFINITY);
  assert.equal(props[0].increment, Number.NEGATIVE_INFINITY);
  assert.ok(Object.is(props[0].default, -0));

  assert.equal(props[1].kind, 'slider');
  assert.equal(props[1].min, 1.5);
  assert.equal(props[1].max, 10.25);
  assert.equal(props[1].increment, 0.5);
  assert.equal(props[1].default, 2.0);

  assert.equal(props[2].kind, 'slider');
  assert.equal(props[2].min, 0);
  assert.equal(props[2].max, 100);
  assert.equal(props[2].increment, 1);
  assert.equal(props[2].default, 50);
});

test('W-01: AddonVm.menuProperties still rejects null or malformed slider fields', () => {
  const nullSlider = [
    {kind: 'slider', label: [97], min: null, max: 1, increment: 1, default: 0},
  ];
  const vm1 = new AddonVm(new Bridge(addonBackend(nullSlider)), 1, undefined, () => {});
  assert.throws(() => vm1.menuProperties(), TypeError);

  const badBits = [
    {
      kind: 'slider',
      label: [97],
      minBits: 'not-16-hex',
      maxBits: numberBits(1),
      incrementBits: numberBits(1),
      defaultBits: numberBits(0),
    },
  ];
  const vm2 = new AddonVm(new Bridge(addonBackend(badBits)), 1, undefined, () => {});
  assert.throws(() => vm2.menuProperties(), TypeError);
});

function createPairedEndpoints() {
  class Endpoint extends EventTarget {
    peer = null;
    postMessage(data) {
      queueMicrotask(() => {
        if (!this.peer) return;
        const ev = new Event('message');
        Object.defineProperty(ev, 'data', {value: data});
        this.peer.dispatchEvent(ev);
      });
    }
  }
  const a = new Endpoint();
  const b = new Endpoint();
  a.peer = b;
  b.peer = a;
  return [a, b];
}

test('W-04: CompilerWorkerClient exposes buildComponent and posts buildComponent operation', async () => {
  const [clientEnd, serverEnd] = createPairedEndpoints();
  const received = [];
  serverEnd.addEventListener('message', (event) => {
    received.push(event.data);
    serverEnd.postMessage({
      protocol: event.data.protocol,
      id: event.data.id,
      ok: true,
      value: {ok: true, code: '-- component', diagnostics: []},
    });
  });

  const client = new CompilerWorkerClient(clientEnd);
  assert.equal(typeof client.buildComponent, 'function');
  const project = {entry: 'main', modules: {main: 'function onTick() end'}};
  const result = await client.buildComponent(project, {environment: 'game', metadataTag: 'studio'});
  assert.equal(result.ok, true);
  assert.equal(result.code, '-- component');
  assert.equal(received.length, 1);
  assert.equal(received[0].operation, 'buildComponent');
  assert.deepEqual(received[0].args, [project, {environment: 'game', metadataTag: 'studio'}]);
  client.dispose();
});

test('W-04: serveCompiler clears rejected loadCompiler promise so subsequent requests retry', async () => {
  const [clientEnd, serverEnd] = createPairedEndpoints();
  let calls = 0;
  const options = {
    get moduleUrl() {
      calls += 1;
      return new URL('./nonexistent-compiler-module-' + calls + '.mjs', import.meta.url).href;
    },
  };
  const stop = serveCompiler(serverEnd, options);
  const client = new CompilerWorkerClient(clientEnd);

  await assert.rejects(() => client.passIds(), /nonexistent-compiler-module-1/);
  await assert.rejects(() => client.passIds(), /nonexistent-compiler-module-2/);
  assert.equal(calls, 2);

  client.dispose();
  stop();
});

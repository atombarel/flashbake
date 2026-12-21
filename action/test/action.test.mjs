import assert from 'node:assert/strict';
import { existsSync, mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { buildArgs } from '../build.mjs';
import { splitList } from '../lib.mjs';
import { assetName, bundledVersion, checksumFor, normalizeVersion, prepareRuntime } from '../setup.mjs';

const args = (inputs) => {
  const dir = mkdtempSync(join(tmpdir(), 'flashbake-action-test-'));
  const result = buildArgs((name) => inputs[name] ?? '', dir);
  return { ...result, dir, flags: result.args.slice(1, -3), context: result.args.at(-1) };
};

test('lists split on lines, and on commas only where values have none', () => {
  assert.deepEqual(splitList('a, b\nc\n\n# note\n', { comma: true }), ['a', 'b', 'c']);
  assert.deepEqual(splitList('type=registry,ref=x\r\ntype=gha'), ['type=registry,ref=x', 'type=gha']);
});

test('inputs map to flashbake build flags', () => {
  const { flags, context } = args({
    context: 'app',
    file: 'app/Containerfile',
    tags: 'ghcr.io/o/a:1,ghcr.io/o/a:latest',
    platforms: 'linux/amd64\nlinux/arm64',
    'build-args': 'A=1,2\nB=x',
    'cache-from': 'type=registry,ref=ghcr.io/o/a:cache',
    'cache-to': 'type=gha,mode=max',
    push: 'true',
    load: 'false',
    'no-cache': 'TRUE',
    provenance: 'mode=max',
  });
  assert.equal(context, 'app');
  assert.deepEqual(flags, [
    '--tag=ghcr.io/o/a:1',
    '--tag=ghcr.io/o/a:latest',
    '--platform=linux/amd64',
    '--platform=linux/arm64',
    '--build-arg=A=1,2',
    '--build-arg=B=x',
    '--cache-from=type=registry,ref=ghcr.io/o/a:cache',
    '--cache-to=type=gha,mode=max',
    '--file=app/Containerfile',
    '--provenance=mode=max',
    '--push',
    '--no-cache',
  ]);
});

test('context defaults to the working directory and results go to files', () => {
  const { args: all, dir } = args({});
  assert.deepEqual(all, ['build', `--iidfile=${join(dir, 'iid')}`, `--metadata-file=${join(dir, 'metadata.json')}`, '.']);
});

test('inline secrets go to private files, never to the command line', () => {
  const { flags, masks, dir } = args({ secrets: 'npm=tok=en', 'secret-files': 'key=/k', 'secret-envs': 'gh=GH_TOKEN' });
  const src = join(dir, 'secret-0');
  assert.deepEqual(flags, [`--secret=id=npm,src=${src}`, '--secret=id=key,src=/k', '--secret=id=gh,env=GH_TOKEN']);
  assert.equal(readFileSync(src, 'utf8'), 'tok=en');
  assert.equal(statSync(src).mode & 0o777, 0o600);
  assert.deepEqual(masks, ['tok=en']);
});

test('invalid inputs are refused', () => {
  assert.throws(() => args({ push: 'yes please' }), /push must be true or false/);
  assert.throws(() => args({ secrets: 'novalue' }), /ID=VALUE/);
});

test('release assets and checksums', () => {
  assert.equal(assetName('linux', 'x64'), 'flashbake-linux-amd64');
  assert.equal(assetName('linux', 'arm64'), 'flashbake-linux-arm64');
  assert.throws(() => assetName('darwin', 'arm64'), /requires Linux/);
  assert.throws(() => assetName('win32', 'x64'), /requires Linux/);
  const hash = 'a'.repeat(64);
  assert.equal(checksumFor(`${hash}  flashbake-linux-amd64\n${'b'.repeat(64)}  install.sh\n`, 'flashbake-linux-amd64'), hash);
  assert.throws(() => checksumFor(`${hash}  other\n`, 'flashbake-linux-amd64'), /no single valid entry/);
});

test('versions', () => {
  assert.equal(normalizeVersion('v0.1.1'), '0.1.1');
  assert.equal(normalizeVersion('latest'), 'latest');
  assert.throws(() => normalizeVersion('0.1'), /Invalid/);
  assert.match(bundledVersion(), /^\d+\.\d+\.\d+/);
});

test('runtime detection never provisions a restricted host', (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'flashbake-test-'));
  const original = process.env.PATH;
  t.after(() => {
    process.env.PATH = original;
    rmSync(dir, { recursive: true, force: true });
  });
  const script = (name, body) => writeFileSync(join(dir, name), '#!/bin/sh\n' + body + '\n', { mode: 0o755 });
  for (const name of ['sudo', 'apt-get', 'sysctl']) script(name, 'echo called >> "$(dirname "$0")/called"');
  script('unshare', 'exit 1');
  script('flashbake', 'echo "[flashbake] runtime: crun" >&2');
  process.env.PATH = dir + ':/bin:/usr/bin';
  const binary = join(dir, 'flashbake');
  script('crun', 'exit 0');
  assert.equal(prepareRuntime(binary), 'crun');
  script('flashbake', 'exit 1');
  assert.equal(prepareRuntime(binary), 'none');
  assert.equal(existsSync(join(dir, 'called')), false);
});

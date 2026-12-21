// atombarel/flashbake/build: build a Dockerfile and push or export the image.
// Input names follow docker/build-push-action so workflows can switch over.
import { spawn, spawnSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { pathToFileURL } from 'node:url';
import * as core from './lib.mjs';
import { setup } from './setup.mjs';

const LISTS = {
  tags: { flag: 'tag', comma: true },
  platforms: { flag: 'platform', comma: true },
  'add-hosts': { flag: 'add-host', comma: true },
  labels: { flag: 'label' },
  annotations: { flag: 'annotation' },
  'build-args': { flag: 'build-arg' },
  'build-contexts': { flag: 'build-context' },
  outputs: { flag: 'output' },
  'cache-from': { flag: 'cache-from' },
  'cache-to': { flag: 'cache-to' },
  attests: { flag: 'attest' },
  ssh: { flag: 'ssh' },
  ulimit: { flag: 'ulimit' },
};
const VALUES = { file: 'file', target: 'target', network: 'network', 'shm-size': 'shm-size', provenance: 'provenance', sbom: 'sbom' };
const SWITCHES = ['push', 'load', 'pull', 'no-cache'];

function pair(item, input) {
  const at = item.indexOf('=');
  if (at < 1) throw new Error(`Each line of ${input} must be ID=VALUE`);
  return [item.slice(0, at), item.slice(at + 1)];
}

// Pure, so the tests can check it: `get(name)` returns an input's raw text.
export function buildArgs(get, secretDir) {
  const args = ['build'];
  const masks = [];
  for (const [name, { flag, comma }] of Object.entries(LISTS)) {
    for (const item of core.splitList(get(name), { comma })) args.push(`--${flag}=${item}`);
  }
  for (const [name, flag] of Object.entries(VALUES)) {
    const value = get(name).trim();
    if (value) args.push(`--${flag}=${value}`);
  }
  for (const name of SWITCHES) {
    const value = get(name).trim().toLowerCase();
    if (value && !['true', 'false'].includes(value)) throw new Error(`Input ${name} must be true or false`);
    if (value === 'true') args.push(`--${name}`);
  }
  core.splitList(get('secrets')).forEach((item, n) => {
    const [id, value] = pair(item, 'secrets');
    const src = join(secretDir, `secret-${n}`);
    writeFileSync(src, value, { mode: 0o600 });
    masks.push(value);
    args.push(`--secret=id=${id},src=${src}`);
  });
  for (const item of core.splitList(get('secret-files'))) {
    const [id, src] = pair(item, 'secret-files');
    args.push(`--secret=id=${id},src=${src}`);
  }
  for (const item of core.splitList(get('secret-envs'), { comma: true })) {
    const [id, env] = pair(item, 'secret-envs');
    args.push(`--secret=id=${id},env=${env}`);
  }
  args.push(`--iidfile=${join(secretDir, 'iid')}`, `--metadata-file=${join(secretDir, 'metadata.json')}`);
  args.push(get('context').trim() || '.');
  return { args, masks };
}

async function main() {
  const onPath = spawnSync('sh', ['-c', 'command -v flashbake'], { stdio: 'ignore' }).status === 0;
  if (!onPath) {
    core.info('Flashbake is not set up in this job; installing it first');
    await setup({ version: core.input('version'), cache: false });
  }
  const dir = mkdtempSync(join(process.env.RUNNER_TEMP || tmpdir(), 'flashbake-build-'));
  try {
    const { args, masks } = buildArgs((name) => core.input(name), dir);
    masks.forEach(core.setSecret);
    core.info(`$ flashbake ${args.join(' ')}`);
    const status = await new Promise((resolve, reject) => {
      spawn('flashbake', args, { stdio: 'inherit' }).on('error', reject).on('exit', (code, signal) => resolve(signal ?? code));
    });
    if (status !== 0) throw new Error(`flashbake build failed (${status})`);
    const read = (file) => {
      try {
        return readFileSync(join(dir, file), 'utf8').trim();
      } catch {
        return '';
      }
    };
    const metadata = read('metadata.json');
    const digest = metadata ? (JSON.parse(metadata)['containerimage.digest'] ?? '') : '';
    const imageid = read('iid');
    core.setOutput('imageid', imageid);
    core.setOutput('digest', digest);
    core.setOutput('metadata', metadata);
    const tags = core.splitList(core.input('tags'), { comma: true });
    core.summary(
      ['### Flashbake build', '', '| | |', '|---|---|', `| Digest | \`${digest || imageid}\` |`]
        .concat(tags.map((tag) => `| Tag | \`${tag}\` |`), [`| Pushed | ${core.input('push') === 'true' ? 'yes' : 'no'} |`, ''])
        .join('\n'),
    );
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? '').href) core.run(main);

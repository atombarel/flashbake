// atombarel/flashbake: install Flashbake and prepare the runner for RUN.
import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { chmodSync, existsSync, mkdirSync, readFileSync, renameSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { arch as cpu, platform, tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import * as core from './lib.mjs';

const REPOSITORY = 'atombarel/flashbake';
const RELEASES = `https://github.com/${REPOSITORY}/releases`;

// The version this copy of the action was released with, so that
// `uses: atombarel/flashbake@v0.2.0` installs Flashbake 0.2.0.
export function bundledVersion() {
  const manifest = readFileSync(fileURLToPath(new URL('../Cargo.toml', import.meta.url)), 'utf8');
  const pkg = manifest.split(/^\[/m).find((section) => section.startsWith('package]'));
  const match = pkg?.match(/^version\s*=\s*"([^"]+)"/m);
  if (!match) throw new Error('Cannot read the package version from Cargo.toml');
  return match[1];
}

export function assetName(os = platform(), machine = cpu()) {
  const system = { linux: 'linux', darwin: 'macos' }[os];
  const arch = { x64: 'amd64', arm64: 'arm64' }[machine];
  if (!system) throw new Error(`Flashbake runs on Linux and macOS runners, not ${os}`);
  if (!arch) throw new Error(`Flashbake has no release binary for ${machine}`);
  return `flashbake-${system}-${arch}`;
}

export function checksumFor(sums, name) {
  const lines = sums.split('\n').map((l) => l.trim().split(/\s+/)).filter(([, file]) => file === name);
  if (lines.length !== 1 || !/^[0-9a-f]{64}$/.test(lines[0][0])) {
    throw new Error(`SHA256SUMS has no single valid entry for ${name}`);
  }
  return lines[0][0];
}

export function normalizeVersion(version) {
  const v = version.replace(/^v/, '');
  if (v !== 'latest' && !/^\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?$/.test(v)) {
    throw new Error(`Invalid Flashbake version ${version}: use latest or a version such as 0.1.1`);
  }
  return v;
}

async function request(url, init = {}) {
  let last;
  for (let attempt = 1; attempt <= 4; attempt++) {
    try {
      const response = await fetch(url, { ...init, headers: { 'user-agent': 'flashbake-action', ...init.headers } });
      if (response.status < 500 && response.status !== 429) return response;
      last = new Error(`${url}: HTTP ${response.status}`);
    } catch (error) {
      last = error;
    }
    await new Promise((resolve) => setTimeout(resolve, 1000 * 2 ** attempt));
  }
  throw last;
}

async function download(url) {
  const response = await request(url);
  if (!response.ok) {
    const error = new Error(`${url}: HTTP ${response.status}`);
    error.status = response.status;
    throw error;
  }
  return Buffer.from(await response.arrayBuffer());
}

export async function latestVersion() {
  const response = await request(`${RELEASES}/latest`, { redirect: 'manual' });
  const tag = response.headers.get('location')?.match(/\/releases\/tag\/v([^/?#]+)$/)?.[1];
  if (!tag) throw new Error(`Cannot find the latest Flashbake release (HTTP ${response.status})`);
  return tag;
}

async function fetchRelease(version, name) {
  const base = `${RELEASES}/download/v${version}`;
  const sums = (await download(`${base}/SHA256SUMS`)).toString('utf8');
  const expected = checksumFor(sums, name);
  const binary = await download(`${base}/${name}`);
  const actual = createHash('sha256').update(binary).digest('hex');
  if (actual !== expected) throw new Error(`Checksum mismatch for ${name} ${version}: ${actual} != ${expected}`);
  return binary;
}

export async function install(requested) {
  const name = assetName();
  let version = normalizeVersion(requested || bundledVersion());
  if (version === 'latest') version = await latestVersion();
  const root = join(process.env.RUNNER_TOOL_CACHE || join(tmpdir(), 'flashbake-tools'), 'flashbake', version, name);
  const path = join(root, 'flashbake');
  if (existsSync(`${root}.complete`) && existsSync(path)) {
    core.info(`Flashbake ${version} found in the tool cache`);
    return { version, path };
  }
  let binary;
  try {
    binary = await fetchRelease(version, name);
  } catch (error) {
    // `uses: atombarel/flashbake@main` can be ahead of the last release.
    if (requested || error.status !== 404) throw error;
    const latest = await latestVersion();
    core.warning(`Flashbake ${version} is not released yet; installing ${latest}. Pin the action to a release tag.`);
    return install(latest);
  }
  mkdirSync(root, { recursive: true });
  const partial = `${path}.${process.pid}`;
  writeFileSync(partial, binary);
  chmodSync(partial, 0o755);
  const reported = spawnSync(partial, ['--version'], { encoding: 'utf8' }).stdout?.trim();
  if (reported !== `flashbake ${version}`) {
    rmSync(partial, { force: true });
    throw new Error(`Downloaded binary reports "${reported}", expected "flashbake ${version}"`);
  }
  renameSync(partial, path);
  writeFileSync(`${root}.complete`, '');
  core.info(`Installed Flashbake ${version} at ${path}`);
  return { version, path };
}

const ok = (cmd, args, options) => spawnSync(cmd, args, { stdio: 'ignore', ...options }).status === 0;
const has = (cmd) => ok('sh', ['-c', 'command -v "$1"', 'sh', cmd]);
const namespaces = () => ok('unshare', ['--user', '--mount', 'true']);

function privileged(args) {
  const command = process.getuid?.() === 0 ? args : ['sudo', '-n', ...args];
  core.info(`$ ${command.join(' ')}`);
  const result = spawnSync(command[0], command.slice(1), { stdio: 'inherit' });
  if (result.status !== 0) throw new Error(`${command.join(' ')} failed`);
}

// The sandboxed runtime runs each RUN in a crun container inside unprivileged
// user and mount namespaces. Hosted Ubuntu runners have the namespaces but
// AppArmor restricts them, and crun may be missing.
export function prepareRuntime() {
  if (platform() !== 'linux') {
    core.notice('Flashbake builds Dockerfiles without RUN on this runner. RUN needs a Linux runner.');
    return 'none';
  }
  const root = process.getuid?.() === 0;
  const sudo = root || ok('sudo', ['-n', 'true']);
  const missing = [['crun', 'crun'], ['newuidmap', 'uidmap']].filter(([cmd]) => !has(cmd)).map(([, pkg]) => pkg);
  if (missing.length && sudo && has('apt-get')) {
    core.group(`Install ${missing.join(' ')}`);
    try {
      privileged(['apt-get', 'update', '-qq']);
      privileged(['env', 'DEBIAN_FRONTEND=noninteractive', 'apt-get', 'install', '-y', '-qq', '--no-install-recommends', ...missing]);
    } finally {
      core.endGroup();
    }
  }
  if (!namespaces() && sudo) {
    const apparmor = '/proc/sys/kernel/apparmor_restrict_unprivileged_userns';
    if (existsSync(apparmor) && readFileSync(apparmor, 'utf8').trim() !== '0') {
      privileged(['sysctl', '-q', '-w', 'kernel.apparmor_restrict_unprivileged_userns=0']);
    }
  }
  if (namespaces() && has('crun')) return 'crun';
  core.warning(
    'Flashbake cannot start its RUN sandbox here: it needs crun and unprivileged user namespaces. ' +
      'Dockerfiles without RUN still build. In a disposable job container you trust, ' +
      'FLASHBAKE_RUNTIME=pod and FLASHBAKE_POD_EPHEMERAL=1 select the in-place runtime; read docs/pod-mode.md first.',
  );
  return 'none';
}

export function dockerShim(path) {
  const dir = join(process.env.RUNNER_TEMP || tmpdir(), 'flashbake-docker-shim');
  mkdirSync(dir, { recursive: true });
  rmSync(join(dir, 'docker'), { force: true });
  symlinkSync(path, join(dir, 'docker'));
  core.addPath(dir);
  core.info('docker build and docker buildx build now run Flashbake; other docker commands run Docker');
}

// JavaScript actions receive the cache service credentials, run steps do not.
// Export them so `--cache-to type=gha` also works from a run step.
export function exposeCache() {
  const { ACTIONS_RESULTS_URL: url, ACTIONS_RUNTIME_TOKEN: token } = process.env;
  if (!url || !token) return false;
  core.setSecret(token);
  core.exportVariable('ACTIONS_RESULTS_URL', url);
  core.exportVariable('ACTIONS_RUNTIME_TOKEN', token);
  return true;
}

let done;
// Shared with the build action, which calls it when Flashbake is not set up yet.
export async function setup({ version = '', runtime = true, shim = false, cache = true } = {}) {
  done ??= (async () => {
    const result = await install(version);
    core.addPath(dirname(result.path));
    result.runtime = runtime ? prepareRuntime() : 'skipped';
    if (shim) dockerShim(result.path);
    if (cache) exposeCache();
    core.exportVariable('FLASHBAKE_ACTION_VERSION', result.version);
    return result;
  })();
  return done;
}

async function main() {
  const result = await setup({
    version: core.input('version'),
    runtime: core.boolInput('prepare-runtime', true),
    shim: core.boolInput('docker-shim', false),
    cache: core.boolInput('gha-cache', true),
  });
  core.setOutput('version', result.version);
  core.setOutput('path', result.path);
  core.setOutput('runtime', result.runtime);
}

if (import.meta.url === pathToFileURL(process.argv[1] ?? '').href) core.run(main);

// Minimal replacement for @actions/core, so the actions run straight from the
// repository without node_modules or a bundling step.
import { appendFileSync } from 'node:fs';
import { randomUUID } from 'node:crypto';
import { EOL } from 'node:os';

export function input(name, fallback = '') {
  const value = process.env[`INPUT_${name.replace(/ /g, '_').toUpperCase()}`];
  return value === undefined || value.trim() === '' ? fallback : value.trim();
}

export function boolInput(name, fallback = false) {
  const value = input(name);
  if (value === '') return fallback;
  if (/^(true|yes|1|on)$/i.test(value)) return true;
  if (/^(false|no|0|off)$/i.test(value)) return false;
  throw new Error(`Input ${name} must be true or false, not ${value}`);
}

// Like docker/build-push-action: one item per line, and by default also one per
// comma. Values such as cache specs contain commas, so they split on lines only.
export function listInput(name, { comma = false } = {}) {
  return splitList(input(name), { comma });
}

export function splitList(text, { comma = false } = {}) {
  return text
    .split(comma ? /[\r\n,]+/ : /\r?\n/)
    .map((s) => s.trim())
    .filter((s) => s !== '' && !s.startsWith('#'));
}

function fileCommand(variable, name, value) {
  const file = process.env[variable];
  if (!file) return false;
  const delimiter = `ghadelimiter_${randomUUID()}`;
  appendFileSync(file, `${name}<<${delimiter}${EOL}${value}${EOL}${delimiter}${EOL}`);
  return true;
}

export function setOutput(name, value) {
  if (!fileCommand('GITHUB_OUTPUT', name, value)) console.log(`${name}=${value}`);
}

export function exportVariable(name, value) {
  process.env[name] = value;
  fileCommand('GITHUB_ENV', name, value);
}

export function setSecret(value) {
  if (value) console.log(`::add-mask::${value}`);
}

export function addPath(dir) {
  process.env.PATH = `${dir}:${process.env.PATH ?? ''}`;
  if (process.env.GITHUB_PATH) appendFileSync(process.env.GITHUB_PATH, `${dir}${EOL}`);
}

export function summary(markdown) {
  if (process.env.GITHUB_STEP_SUMMARY) appendFileSync(process.env.GITHUB_STEP_SUMMARY, markdown + EOL);
}

const escape = (s) => String(s).replace(/%/g, '%25').replace(/\r/g, '%0D').replace(/\n/g, '%0A');
export const info = (message) => console.log(message);
export const notice = (message) => console.log(`::notice::${escape(message)}`);
export const warning = (message) => console.log(`::warning::${escape(message)}`);
export const group = (title) => console.log(`::group::${title}`);
export const endGroup = () => console.log('::endgroup::');

export async function run(main) {
  try {
    await main();
  } catch (error) {
    console.log(`::error::${escape(error?.message ?? error)}`);
    process.exitCode = 1;
  }
}

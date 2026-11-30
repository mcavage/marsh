#!/usr/bin/env node
/**
 * Sync every Docker Compose version copy and SHA-256 release binary pin to
 * match the upstream version of `docker-compose-plugin` in
 * `packaging/svc-engine/Dockerfile` (checked by `tests/release/test_compose_pins.py`).
 *
 * When the upstream version already matches and its digests are present in
 * `tests/release/compose-release-digests.txt`, exits 0 without network calls.
 */
import { readFileSync, writeFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const DEFAULT_BASE_URL = 'https://github.com/docker/compose/releases/download';

function parseArgs(argv) {
  let root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
  let baseUrl = DEFAULT_BASE_URL;
  for (let i = 0; i < argv.length; i += 1) {
    if (argv[i] === '--root' && argv[i + 1]) {
      root = path.resolve(argv[i + 1]);
      i += 1;
    } else if (argv[i] === '--base-url' && argv[i + 1]) {
      baseUrl = argv[i + 1].replace(/\/+$/, '');
      i += 1;
    } else {
      throw new Error(`unknown argument: ${argv[i]}`);
    }
  }
  return { root, baseUrl };
}

function readUpstreamPin(engineText) {
  const matches = [...engineText.matchAll(/(?:^|[\s\\])docker-compose-plugin=(\S+)/g)];
  if (matches.length !== 1) {
    throw new Error(`expected one docker-compose-plugin pin in packaging/svc-engine/Dockerfile, found ${matches.length}`);
  }
  const debVersion = matches[0][1];
  const noEpoch = debVersion.includes(':') ? debVersion.split(':').slice(1).join(':') : debVersion;
  const dash = noEpoch.lastIndexOf('-');
  return dash === -1 ? noEpoch : noEpoch.slice(0, dash);
}

function parseDigestsFile(text) {
  const byPair = new Map();
  const seenDigests = new Set();
  for (const rawLine of text.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line || line.startsWith('#')) {
      continue;
    }
    const parts = line.split(/\s+/);
    if (parts.length !== 3) {
      throw new Error(`malformed compose-release-digests line: ${rawLine}`);
    }
    const [version, asset, digest] = parts;
    const key = `${version}\0${asset}`;
    if (byPair.has(key) || seenDigests.has(digest)) {
      throw new Error(`duplicate version/asset or digest in compose-release-digests: ${rawLine}`);
    }
    byPair.set(key, digest);
    seenDigests.add(digest);
  }
  return { byPair, seenDigests };
}

async function fetchSha256(baseUrl, version, asset) {
  const filename = `docker-compose-linux-${asset}`;
  const url = `${baseUrl}/v${version}/${filename}.sha256`;
  const response = await fetch(url, { signal: AbortSignal.timeout(30_000) });
  if (!response.ok) {
    throw new Error(`failed to fetch ${url}: HTTP ${response.status}`);
  }
  const body = (await response.text()).trim();
  const match = body.match(/^([0-9a-f]{64})(?:\s+\*?(?:\S+))?$/);
  if (!match) {
    throw new Error(`unexpected .sha256 content from ${url}: ${JSON.stringify(body)}`);
  }
  return match[1];
}

function replaceOnce(text, pattern, replacement, label) {
  const matches = [...text.matchAll(new RegExp(pattern.source, pattern.flags.includes('g') ? pattern.flags : `${pattern.flags}g`))];
  if (matches.length !== 1) {
    throw new Error(`${label}: expected 1 match for ${pattern}, found ${matches.length}`);
  }
  return text.replace(pattern, replacement);
}

function updateArmAmdDigests(text, version, armSha, amdSha, label) {
  let updated = replaceOnce(
    text,
    /^((?:ARG )?COMPOSE_VERSION=)\S+$/m,
    `$1${version}`,
    `${label} COMPOSE_VERSION`,
  );
  updated = replaceOnce(
    updated,
    /(arm64\)\s+arch=aarch64;(?:(?!;;).)*?\b(?:compose_)?sha=)([0-9a-f]{64})/s,
    `$1${armSha}`,
    `${label} arm64 digest`,
  );
  updated = replaceOnce(
    updated,
    /(amd64\)\s+arch=x86_64;(?:(?!;;).)*?\b(?:compose_)?sha=)([0-9a-f]{64})/s,
    `$1${amdSha}`,
    `${label} amd64 digest`,
  );
  return updated;
}

async function main() {
  const { root, baseUrl } = parseArgs(process.argv.slice(2));
  const read = (rel) => readFileSync(path.join(root, rel), 'utf8');
  const engineText = read('packaging/svc-engine/Dockerfile');
  const version = readUpstreamPin(engineText);

  const digestsPath = 'tests/release/compose-release-digests.txt';
  const digestsText = read(digestsPath);
  const { byPair, seenDigests } = parseDigestsFile(digestsText);

  let armSha = byPair.get(`${version}\0aarch64`);
  let amdSha = byPair.get(`${version}\0x86_64`);
  let appendDigests = false;
  if (!armSha && !amdSha) {
    [armSha, amdSha] = await Promise.all([
      fetchSha256(baseUrl, version, 'aarch64'),
      fetchSha256(baseUrl, version, 'x86_64'),
    ]);
    if (armSha === amdSha) {
      throw new Error(`aarch64 and x86_64 digests must differ for ${version}: ${armSha}`);
    }
    if (seenDigests.has(armSha) || seenDigests.has(amdSha)) {
      throw new Error(`fetched digest for ${version} already exists in ${digestsPath}`);
    }
    appendDigests = true;
  } else if (!armSha || !amdSha) {
    throw new Error(`${digestsPath} has only one architecture for ${version}`);
  }

  const updates = new Map();
  if (appendDigests) {
    const trailing = digestsText.endsWith('\n') ? '' : '\n';
    updates.set(
      digestsPath,
      `${digestsText}${trailing}${version} aarch64 ${armSha}\n${version} x86_64 ${amdSha}\n`,
    );
  }

  const composeShPath = 'packaging/image-base/docker-compose.sh';
  updates.set(composeShPath, updateArmAmdDigests(read(composeShPath), version, armSha, amdSha, composeShPath));

  const dockerCliPath = 'kits/marsh-docker-cli/marsh-docker-cli.dockerfile';
  updates.set(dockerCliPath, updateArmAmdDigests(read(dockerCliPath), version, armSha, amdSha, dockerCliPath));

  const yamlPath = 'kits/marsh-docker-cli/marsh-docker-cli.yaml';
  updates.set(
    yamlPath,
    replaceOnce(read(yamlPath), /(docker-compose-plugin@)[^"\s]+/, `$1${version}`, yamlPath),
  );

  const readmePath = 'kits/README.md';
  updates.set(
    readmePath,
    replaceOnce(
      read(readmePath),
      /(`\/usr\/local\/lib\/docker\/cli-plugins\/docker-compose`, v)[^)\s]+(\))/,
      `$1${version}$2`,
      readmePath,
    ),
  );

  const restorePath = 'crates/marsh-services/src/restore.rs';
  updates.set(
    restorePath,
    replaceOnce(
      read(restorePath),
      /(const COMPOSE_FALLBACK_VERSION: &str = ")[^"]+(";)/,
      `$1${version}$2`,
      restorePath,
    ),
  );

  let changed = 0;
  for (const [rel, next] of updates) {
    if (read(rel) !== next) {
      writeFileSync(path.join(root, rel), next, 'utf8');
      changed += 1;
    }
  }
  console.log(`sync-compose-pins: ${version} (${changed} file(s) updated)`);
}

await main();

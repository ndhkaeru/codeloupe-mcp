'use strict';

// Runs a native binary the way an MCP client does.
//
//   node smoke-binary.js <binary>
//   node smoke-binary.js <artifact directory> <target triple>

const assert = require('assert');
const fs = require('fs');
const os = require('os');
const path = require('path');
const readline = require('readline');
const { spawn, spawnSync } = require('child_process');
const { version } = require('../package.json');
const { extract, isArchive, listFiles, verifyChecksum } = require('./release-archive.js');

const TIMEOUT_MS = 60_000;

function binaryFromArtifacts(artifacts, triple, outputDir) {
  const archives = listFiles(artifacts).filter((file) => {
    const name = path.basename(file);
    return name.includes(triple) && isArchive(name);
  });
  assert.strictEqual(archives.length, 1, `expected one archive for ${triple}, got ${archives.join(', ') || 'none'}`);
  verifyChecksum(archives[0], fs.readFileSync(`${archives[0]}.sha256`, 'utf8'));
  extract(archives[0], outputDir);
  const binary = listFiles(outputDir).find((file) => /^codeloupe-mcp(\.exe)?$/.test(path.basename(file)));
  assert.ok(binary, `${path.basename(archives[0])} does not contain the binary`);
  return binary;
}

async function runSession(binary, home, workspace) {
  const child = spawn(binary, ['--workspace', workspace], {
    cwd: workspace,
    env: { ...process.env, HOME: home, USERPROFILE: home, LOCALAPPDATA: home, APPDATA: home },
    stdio: ['pipe', 'pipe', 'inherit'],
  });
  const exited = new Promise((resolve, reject) => {
    child.on('error', reject);
    child.on('exit', (code, signal) => resolve({ code, signal }));
  });
  const pending = new Map();
  readline.createInterface({ input: child.stdout }).on('line', (line) => {
    const message = JSON.parse(line);
    if (message.method === undefined) pending.get(message.id)?.(message);
  });
  let lastId = 0;
  const request = async (method, params) => {
    const id = ++lastId;
    const answer = new Promise((resolve) => pending.set(id, resolve));
    child.stdin.write(`${JSON.stringify({ jsonrpc: '2.0', id, method, params })}\n`);
    const message = await Promise.race([
      answer,
      exited.then(({ code, signal }) => {
        throw new Error(`the server ended during ${method}: code ${code}, signal ${signal}`);
      }),
    ]);
    assert.ok(message.result, `${method}: ${JSON.stringify(message)}`);
    return message.result;
  };
  const call = async (name, args) => {
    const result = await request('tools/call', { name, arguments: args });
    assert.notStrictEqual(result.isError, true, `${name}: ${JSON.stringify(result)}`);
    return JSON.parse(result.content[0].text);
  };

  const timer = setTimeout(() => {
    console.error(`the server did not finish within ${TIMEOUT_MS} ms`);
    child.kill('SIGKILL');
  }, TIMEOUT_MS);
  try {
    const { serverInfo } = await request('initialize', {
      protocolVersion: '2025-06-18',
      capabilities: {},
      clientInfo: { name: 'smoke-binary', version },
    });
    assert.strictEqual(serverInfo.version, version);
    child.stdin.write(`${JSON.stringify({ jsonrpc: '2.0', method: 'notifications/initialized' })}\n`);

    const { tools } = await request('tools/list', {});
    for (const name of ['text_search', 'get_symbols', 'edit_file']) {
      assert.ok(tools.some((tool) => tool.name === name), `${name} is missing`);
    }

    const file = path.join(workspace, 'main.rs');
    fs.writeFileSync(file, 'fn before() {}\n');
    const edited = await call('edit_file', {
      path: file, mode: 'find_replace', find: 'before', replace: 'after', expected_replacements: 1,
    });
    assert.ok(edited.sha256_after);
    assert.strictEqual(fs.readFileSync(file, 'utf8'), 'fn after() {}\n');
    assert.strictEqual((await call('text_search', { query: 'fn after', paths: [file] })).total_returned, 1);
    assert.match(JSON.stringify(await call('get_symbols', { path: file })), /"after"/);

    // Clients end the server by closing its input.
    child.stdin.end();
    assert.strictEqual((await exited).code, 0);
  } finally {
    clearTimeout(timer);
    child.kill();
    await exited.catch(() => {});
  }
}

async function main() {
  const [source, triple] = process.argv.slice(2);
  assert.ok(source, 'usage: smoke-binary.js <binary> | <artifact directory> <target triple>');
  const temporaryRoot = fs.mkdtempSync(path.join(fs.realpathSync(os.tmpdir()), 'codeloupe-mcp-smoke-'));
  try {
    const binary = triple
      ? binaryFromArtifacts(path.resolve(source), triple, path.join(temporaryRoot, 'archive'))
      : path.resolve(source);
    const printed = spawnSync(binary, ['--version'], { encoding: 'utf8', timeout: TIMEOUT_MS });
    if (printed.error) throw printed.error;
    assert.strictEqual(printed.stdout.trim(), `codeloupe-mcp ${version}`, printed.stderr);

    const home = path.join(temporaryRoot, 'home');
    const workspace = path.join(temporaryRoot, 'workspace');
    fs.mkdirSync(home);
    fs.mkdirSync(workspace);
    await runSession(binary, home, workspace);
    console.log(`smoke test passed on ${process.platform}-${process.arch}: ${path.basename(binary)} ${version}`);
  } finally {
    fs.rmSync(temporaryRoot, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 });
  }
}

main().catch((error) => {
  console.error(error.stack || error.message);
  process.exit(1);
});

'use strict';

const assert = require('assert');
const fs = require('fs');
const os = require('os');
const path = require('path');
const test = require('node:test');
const zlib = require('zlib');
const { extract } = require('./release-archive.js');

// A zip archive with one uncompressed file.
function zipWith(name, content) {
  const nameBytes = Buffer.from(name);
  const sizes = Buffer.alloc(12);
  sizes.writeUInt32LE(zlib.crc32(content), 0);
  sizes.writeUInt32LE(content.length, 4);
  sizes.writeUInt32LE(content.length, 8);
  const nameLength = Buffer.alloc(4);
  nameLength.writeUInt16LE(nameBytes.length, 0);
  // Version 2.0, no flags, stored, 1980-01-01 00:00.
  const common = Buffer.from([20, 0, 0, 0, 0, 0, 0, 0, 0x21, 0]);
  const local = Buffer.concat([Buffer.from('PK\x03\x04', 'latin1'), common, sizes, nameLength, nameBytes, content]);
  const central = Buffer.concat([
    Buffer.from('PK\x01\x02', 'latin1'), Buffer.from([20, 0]), common, sizes, nameLength, Buffer.alloc(14), nameBytes,
  ]);
  const end = Buffer.alloc(22);
  end.write('PK\x05\x06', 0, 'latin1');
  end.writeUInt16LE(1, 8);
  end.writeUInt16LE(1, 10);
  end.writeUInt32LE(central.length, 12);
  end.writeUInt32LE(local.length, 16);
  return Buffer.concat([local, central, end]);
}

// Steps of GitHub Actions on Windows run in PowerShell 7, whose module path made Windows
// PowerShell load an incompatible `Expand-Archive`.
test('extracts a zip archive when the module path holds a foreign archive module', () => {
  const root = fs.mkdtempSync(path.join(fs.realpathSync(os.tmpdir()), "codeloupe mcp 'zip' "));
  const modulePath = process.env.PSModulePath;
  try {
    const moduleDir = path.join(root, 'modules', 'Microsoft.PowerShell.Archive');
    fs.mkdirSync(moduleDir, { recursive: true });
    fs.writeFileSync(
      path.join(moduleDir, 'Microsoft.PowerShell.Archive.psm1'),
      "function Expand-Archive { throw 'foreign module' }\nExport-ModuleMember -Function Expand-Archive\n",
    );
    process.env.PSModulePath = [path.join(root, 'modules'), modulePath].filter(Boolean).join(path.delimiter);

    const archive = path.join(root, 'release.zip');
    fs.writeFileSync(archive, zipWith('codeloupe-mcp.exe', Buffer.from('binary')));
    const output = path.join(root, 'output');
    extract(archive, output);
    assert.strictEqual(fs.readFileSync(path.join(output, 'codeloupe-mcp.exe'), 'utf8'), 'binary');
  } finally {
    if (modulePath === undefined) delete process.env.PSModulePath;
    else process.env.PSModulePath = modulePath;
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test('reports a damaged zip archive', () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'codeloupe-mcp-zip-'));
  try {
    const archive = path.join(root, 'release.zip');
    fs.writeFileSync(archive, 'not a zip archive');
    assert.throws(() => extract(archive, path.join(root, 'output')));
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});

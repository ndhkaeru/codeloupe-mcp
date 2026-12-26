'use strict';

const crypto = require('crypto');
const fs = require('fs');
const path = require('path');
const { execFileSync } = require('child_process');

function listFiles(dir) {
  const out = [];
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) out.push(...listFiles(full));
    else out.push(full);
  }
  return out;
}

function isArchive(name) {
  return name.endsWith('.zip') || name.endsWith('.tar.xz') || name.endsWith('.tar.gz');
}

// `checksumText` is the content of the `.sha256` file that dist writes for every archive.
function verifyChecksum(archivePath, checksumText) {
  const expected = checksumText.trim().split(/\s+/)[0].toLowerCase();
  if (!/^[0-9a-f]{64}$/.test(expected)) {
    throw new Error(`Invalid SHA-256 file for ${path.basename(archivePath)}`);
  }
  const actual = crypto.createHash('sha256').update(fs.readFileSync(archivePath)).digest('hex');
  if (actual !== expected) {
    throw new Error(`SHA-256 mismatch for ${path.basename(archivePath)}: expected ${expected}, got ${actual}`);
  }
}

function extract(archivePath, outputDir) {
  fs.mkdirSync(outputDir, { recursive: true });
  if (archivePath.endsWith('.zip')) {
    if (process.platform === 'win32') {
      // The tar.exe of Windows reads zip archives. Expand-Archive of Windows PowerShell fails when
      // the caller runs in PowerShell 7, because it then loads the module of that version.
      const tar = path.join(process.env.SystemRoot || 'C:\\Windows', 'System32', 'tar.exe');
      execFileSync(tar, ['-xf', path.resolve(archivePath), '-C', path.resolve(outputDir)], { stdio: 'inherit' });
    } else {
      execFileSync('unzip', ['-q', archivePath, '-d', outputDir], { stdio: 'inherit' });
    }
    return;
  }
  execFileSync('tar', ['-xf', path.basename(archivePath), '-C', path.resolve(outputDir)], {
    // GNU tar reads the colon of a Windows drive as a remote host.
    cwd: path.dirname(archivePath),
    stdio: 'inherit',
  });
}

module.exports = { extract, isArchive, listFiles, verifyChecksum };

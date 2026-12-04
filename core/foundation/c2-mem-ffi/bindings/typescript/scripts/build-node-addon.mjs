import { spawnSync } from 'node:child_process';
import { copyFileSync, mkdirSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { createRequire } from 'node:module';

import { runCargo } from './cargo-tools.mjs';
import { nativeLibraryName } from './platform.mjs';

const scriptDir = dirname(fileURLToPath(import.meta.url));
const packageRoot = resolve(scriptDir, '..');
const crateRoot = resolve(packageRoot, '..', '..');
const source = resolve(packageRoot, 'native', 'node_c2_mem_ffi_loader.c');
const distNative = resolve(packageRoot, 'dist', 'native');
const output = resolve(distNative, 'c2_mem_ffi_node.node');
const c2MemFfiInclude = resolve(crateRoot, 'include');
const require = createRequire(import.meta.url);
const nodeApiHeaders = require('node-api-headers');
const nodeApiInclude = nodeApiHeaders.include_dir;

mkdirSync(distNative, { recursive: true });

let metadata;
try {
  runCargo([
    'build',
    '--manifest-path',
    resolve(crateRoot, 'Cargo.toml'),
  ], {
    stdio: 'inherit',
  });
  metadata = runCargo([
    'metadata',
    '--manifest-path',
    resolve(crateRoot, 'Cargo.toml'),
    '--format-version=1',
    '--no-deps',
  ]);
} catch (error) {
  console.error(error.message);
  process.exit(1);
}

const targetDirectory = JSON.parse(metadata.stdout).target_directory;
const libraryName = nativeLibraryName();
copyFileSync(resolve(targetDirectory, 'debug', libraryName), resolve(distNative, libraryName));

if (process.platform === 'win32') {
  const msvcMachines = { x64: 'X64', arm64: 'ARM64', ia32: 'X86' };
  const machine = msvcMachines[process.arch];
  if (!machine) {
    console.error(`Unsupported Windows architecture for MSVC Node-API build: ${process.arch}`);
    process.exit(1);
  }
  const buildDir = resolve(packageRoot, 'build', 'node-api');
  mkdirSync(buildDir, { recursive: true });
  const nodeApiLib = resolve(buildDir, 'node_api.lib');
  const objFile = resolve(buildDir, 'node_c2_mem_ffi_loader.obj');
  const implibFile = resolve(buildDir, 'c2_mem_ffi_node.lib');

  const runMsvc = (tool, args) => {
    const result = spawnSync(tool, args, {
      cwd: packageRoot,
      stdio: 'inherit',
    });
    if (result.error) {
      if (result.error.code === 'ENOENT') {
        console.error(
          `MSVC ${tool} not found on PATH; run from a Visual Studio Developer shell for ${process.arch}.`,
        );
      } else {
        console.error(result.error.message);
      }
      process.exit(1);
    }
    if (result.status !== 0) {
      console.error(`${tool} failed with exit ${result.status}`);
      process.exit(result.status ?? 1);
    }
  };

  runMsvc('lib.exe', [
    '/NOLOGO',
    `/DEF:${nodeApiHeaders.def_paths.node_api_def}`,
    `/MACHINE:${machine}`,
    `/OUT:${nodeApiLib}`,
  ]);
  runMsvc('cl.exe', [
    '/nologo',
    '/std:c11',
    '/O2',
    '/LD',
    '/MD',
    '/we4133',
    '/DBUILDING_NODE_EXTENSION',
    '/DNAPI_VERSION=10',
    `/I${nodeApiInclude}`,
    `/I${c2MemFfiInclude}`,
    `/Fo:${objFile}`,
    `/Fe:${output}`,
    source,
    '/link',
    `/MACHINE:${machine}`,
    `/IMPLIB:${implibFile}`,
    nodeApiLib,
  ]);
  process.exit(0);
}

const cc = process.env.CC || 'cc';
const args = [
  '-std=c11',
  '-Werror=incompatible-pointer-types',
  '-O2',
  '-fPIC',
  '-shared',
  `-I${nodeApiInclude}`,
  `-I${c2MemFfiInclude}`,
  '-DBUILDING_NODE_EXTENSION',
  '-DNAPI_VERSION=10',
  source,
  '-o',
  output,
];

if (process.platform === 'darwin') {
  args.splice(4, 0, '-undefined', 'dynamic_lookup');
} else {
  args.push('-ldl');
}

const result = spawnSync(cc, args, {
  cwd: packageRoot,
  stdio: 'inherit',
});

if (result.error) {
  console.error(result.error.message);
  process.exit(1);
}
process.exit(result.status ?? 1);

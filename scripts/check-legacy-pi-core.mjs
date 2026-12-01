#!/usr/bin/env node

import { execFile } from "node:child_process";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

import {
  expandRequiredCells,
  loadManifest,
} from "../conformance/legacy-pi-core/drivers/manifest.mjs";

const execFileAsync = promisify(execFile);
const repositoryRoot = resolve(fileURLToPath(new URL("..", import.meta.url)));
const defaultManifest = join(repositoryRoot, "conformance", "legacy-pi-core", "manifest.json");
const runDriver = join(repositoryRoot, "conformance", "legacy-pi-core", "drivers", "run.mjs");

const COMMANDS = new Set(["validate", "baseline", "capture", "formal"]);
const VALUE_FLAGS = new Set([
  "--manifest",
  "--legacy-dir",
  "--rust-cli",
  "--node-cli",
  "--native-binding",
  "--receipt-dir",
]);
const REPEATABLE_FLAGS = new Set(["--scenario", "--group"]);

function parseArguments(argv) {
  const command = argv[0];
  if (!COMMANDS.has(command)) {
    throw new Error("First argument must be validate, baseline, capture, or formal");
  }
  const values = Object.create(null);
  const scenarios = [];
  const groups = [];
  for (let index = 1; index < argv.length; index += 1) {
    const flag = argv[index];
    if (!VALUE_FLAGS.has(flag) && !REPEATABLE_FLAGS.has(flag)) {
      throw new Error(`Unknown argument ${flag}`);
    }
    const value = argv[index + 1];
    if (value === undefined || value.startsWith("--")) {
      throw new Error(`${flag} requires a value`);
    }
    if (flag === "--scenario") {
      scenarios.push(value);
    } else if (flag === "--group") {
      groups.push(value);
    } else {
      if (Object.hasOwn(values, flag)) {
        throw new Error(`Duplicate argument ${flag}`);
      }
      values[flag] = value;
    }
    index += 1;
  }
  return {
    command,
    manifestPath: resolve(values["--manifest"] ?? defaultManifest),
    values,
    scenarios,
    groups,
  };
}

async function runSingleScenario(mode, manifestPath, scenarioId, values, receiptDir) {
  const forwarded = [
    runDriver,
    mode,
    "--manifest",
    manifestPath,
    "--scenario",
    scenarioId,
    "--receipt-dir",
    receiptDir,
  ];
  for (const flag of ["--legacy-dir", "--rust-cli", "--node-cli", "--native-binding"]) {
    if (Object.hasOwn(values, flag)) {
      forwarded.push(flag, values[flag]);
    }
  }
  try {
    const result = await execFileAsync(process.execPath, forwarded, {
      cwd: repositoryRoot,
      encoding: "utf8",
    });
    if (result.stdout) process.stdout.write(result.stdout);
    if (result.stderr) process.stderr.write(result.stderr);
    return 0;
  } catch (error) {
    if (error.stdout) process.stdout.write(error.stdout);
    if (error.stderr) process.stderr.write(error.stderr);
    return typeof error.code === "number" ? error.code : 2;
  }
}

async function main(argv) {
  const { command, manifestPath, values, scenarios, groups } = parseArguments(argv);
  const manifest = await loadManifest(manifestPath);
  const requiredCells = expandRequiredCells(manifest);

  if (command === "validate") {
    process.stdout.write(`${JSON.stringify({
      valid: true,
      manifestPath,
      oracleCommit: manifest.legacy.commit,
      definitions: manifest.scenarios.length,
      requiredCells: requiredCells.length,
    })}\n`);
    return 0;
  }

  const selected = new Set(scenarios);
  for (const group of groups) {
    const matches = manifest.scenarios.filter((scenario) => scenario.group === group);
    if (matches.length === 0) {
      throw new Error(`Unknown group ${group}`);
    }
    for (const scenario of matches) selected.add(scenario.id);
  }
  if (selected.size === 0) {
    throw new Error(`${command} requires at least one --scenario or --group`);
  }
  if (!Object.hasOwn(values, "--receipt-dir")) {
    throw new Error(`${command} requires --receipt-dir`);
  }

  const ordered = [...selected];
  const baseReceiptDir = resolve(values["--receipt-dir"]);
  let exitCode = 0;
  for (const scenarioId of ordered) {
    const targetReceiptDir = ordered.length === 1
      ? baseReceiptDir
      : join(baseReceiptDir, scenarioId);
    const code = await runSingleScenario(
      command,
      manifestPath,
      scenarioId,
      values,
      targetReceiptDir,
    );
    if (code !== 0 && exitCode === 0) exitCode = code;
  }
  return exitCode;
}

try {
  process.exitCode = await main(process.argv.slice(2));
} catch (error) {
  const message = error instanceof Error ? error.message : String(error);
  process.stderr.write(`check-legacy-pi-core: ${message}\n`);
  process.exitCode = 2;
}

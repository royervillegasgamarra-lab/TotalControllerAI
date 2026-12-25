#!/usr/bin/env node
/**
 * Runs cargo on this project with as many jobs as the free memory allows now.
 *
 *   node scripts/cargo.mjs test --workspace
 *
 * With 8 GB that means 1-3 jobs; with more memory it goes up by itself to every CPU, and 500 MB
 * are always left to the rest of the system. Same rule as `build_jobs` in exo-system.
 * `TOTALCONTROLLER_BUILD_JOBS=N` decides instead. Run one at a time.
 *
 * `test` is two works, and what is free changes from one to the other: first everything is
 * compiled, and then the memory is looked at again to decide how the tests go. Several of them
 * start a compiler of their own, so below 1500 MB they go one after another.
 * `RUST_TEST_THREADS=N` decides instead.
 */
import { spawnSync } from "node:child_process";
import { availableParallelism, freemem } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const RESERVE_MB = 500;
const MB_PER_JOB = 400;
/** The same as `ramQueueBelowMb`. */
const QUEUE_BELOW_MB = 1500;

export function jobsFor(freeMb, cpus) {
  return Math.min(Math.max(Math.floor((freeMb - RESERVE_MB) / MB_PER_JOB), 1), Math.max(cpus, 1));
}

/** What cargo is called with, in order: compiling the tests goes apart from running them. */
export function stepsFor(args) {
  if (args[0] !== "test" || args.includes("--no-run")) return [args];
  const end = args.indexOf("--");
  const own = end < 0 ? args.slice(1) : args.slice(1, end);
  return [["test", "--no-run", ...own], args];
}

function run(args) {
  const freeMb = Math.floor(freemem() / 1024 / 1024);
  const asked = Number(process.env.TOTALCONTROLLER_BUILD_JOBS);
  const jobs = asked || jobsFor(freeMb, availableParallelism());
  const runsTests = args[0] === "test" && !args.includes("--no-run");
  const queue = runsTests && freeMb < QUEUE_BELOW_MB && !process.env.RUST_TEST_THREADS;
  const how = `${jobs} jobs${queue ? ", tests one by one" : ""}`;
  console.error(`[cargo] ${args.slice(0, 2).join(" ")}: ${freeMb} MB free, ${how}`);
  const done = spawnSync("cargo", args, {
    cwd: join(dirname(fileURLToPath(import.meta.url)), "..", "rust-exoskeleton"),
    // The environment wins over `jobs` in .cargo/config.toml.
    env: {
      ...process.env,
      CARGO_BUILD_JOBS: String(jobs),
      ...(queue && { RUST_TEST_THREADS: "1" }),
    },
    stdio: "inherit",
  });
  if (done.error) console.error(`[cargo] ${done.error.message}`);
  return done.status ?? 1;
}

if (process.argv[1] && fileURLToPath(import.meta.url) === process.argv[1]) {
  let status = 0;
  for (const args of stepsFor(process.argv.slice(2))) {
    status = run(args);
    if (status !== 0) break;
  }
  process.exit(status);
}

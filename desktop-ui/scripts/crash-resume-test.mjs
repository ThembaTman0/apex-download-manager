#!/usr/bin/env node
// Crash-resume test: proves a download survives being killed at random
// moments and still finishes byte-for-byte correct.
//
// 1. Serves a deterministic file (Range + ETag, throttled) on 127.0.0.1.
// 2. Runs Apex in portable mode from a temp folder, built with the
//    `crash-test` feature so it adds/resumes the test URL at startup.
// 3. Force-kills it (no clean shutdown) at random points, N times.
// 4. Lets it finish, then checks the SHA-256 and that no .adm temp is left.
//
// Build first:  cd src-tauri; cargo build --features crash-test
// Run:          node scripts/crash-resume-test.mjs [--kills 8] [--size-mb 256]
//               [--rate-mb 6] [--exe path] [--seed n] [--flaky-if-range]
//               [--max-conns n] [--expired-link] [--h2] [--slow-end]
// #74 check:    --kills 0 --max-conns 2 --size-mb 256 --rate-mb 2 [--second]
// Quit any running Apex first: single-instance would hand the test off to it.

import { createServer } from "node:http";
import { createSecureServer } from "node:http2";
import { createHash } from "node:crypto";
import { spawn, execFileSync } from "node:child_process";
import { mkdtempSync, copyFileSync, writeFileSync, existsSync, readdirSync, statSync, createReadStream, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, dirname } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const args = Object.fromEntries(
  process.argv.slice(2).reduce((acc, a, i, all) => {
    if (a.startsWith("--")) acc.push([a.slice(2), all[i + 1]]);
    return acc;
  }, []),
);
// --flaky-if-range: answer the resume check (Range: bytes=0-0 + If-Range) with
// a full 200 for the SAME file, like a CDN edge that ignores If-Range. Apex
// must keep its progress instead of starting over after every kill.
const FLAKY = process.argv.includes("--flaky-if-range");
let flakyAnswers = 0;
let fromZero = 0;
// --max-conns N: like a file host's free tier (#74), serve at most N data
// connections at once and answer any extra one with 503. Apex must drop the
// refused connections and finish on the ones that work. Combine with
// --kills 0 for a plain run; kills still work on top of it.
const MAX_CONNS = args["max-conns"] ? Number(args["max-conns"]) : 0;
let activeConns = 0;
let refused = 0;
// --second (with --max-conns): after the file completes, download it again
// from the same host under another URL. Apex should remember the host's
// limit and start the second one at that many connections, so it is
// (almost) never refused.
const SECOND = process.argv.includes("--second");
// --expired-link: after the first kill the link "expires" for one run and
// answers everything with a sign-in page (200, text/html), then works again,
// like a link the user renewed. Apex must keep its progress and must not save
// the page as the file.
const EXPIRED = process.argv.includes("--expired-link");
let expired = false;
let pagesServed = 0;
// --h2: serve over HTTP/2, like most big hosts. Requests that share an HTTP
// client share one TCP connection there without any sign of it, so this counts
// the real ones. Needs openssl, for a certificate that only this run trusts.
const H2 = process.argv.includes("--h2");
const DEFAULT_CONNECTIONS = 8; // Apex's setting when it was never changed
const busy = new Map(); // TCP connection -> data requests it is serving
let mostBusy = 0;
// --slow-end: once half of the file is out, two connections drop to 10 KB/s
// and a third goes silent. The others must fetch those pieces too, instead of
// leaving the download at 99% until the slowest one is done.
const SLOW_END = process.argv.includes("--slow-end");
const weak = new Map(); // response -> "slow" or "silent"
const KILLS = Number(args.kills ?? 8);
const SIZE = Number(args["size-mb"] ?? 256) * 1024 * 1024;
const RATE = Number(args["rate-mb"] ?? 6) * 1024 * 1024; // bytes/s, all connections
let seed = Number(args.seed ?? Date.now() % 1e9);
const exeName = process.platform === "win32" ? "apex-download-manager.exe" : "apex-download-manager";
const EXE = args.exe ?? join(here, "..", "src-tauri", "target", "debug", exeName);
const ETAG = '"apex-crash-v1"';
const BLOCK = 64 * 1024;

// Seeded PRNG for kill timing, printed so a failure can be replayed.
const rand = () => ((seed = (seed * 1103515245 + 12345) % 2 ** 31) / 2 ** 31);

// Block k's bytes depend only on k, so any range can be generated on demand.
function block(k) {
  const buf = Buffer.allocUnsafe(BLOCK);
  let x = (k * 2654435761 + 1) >>> 0 || 1;
  for (let i = 0; i < BLOCK; i += 4) {
    x ^= x << 13; x >>>= 0; x ^= x >>> 17; x ^= x << 5; x >>>= 0;
    buf.writeUInt32LE(x, i);
  }
  return buf;
}

function expectedHash() {
  const h = createHash("sha256");
  for (let off = 0; off < SIZE; off += BLOCK) {
    const b = block(off / BLOCK);
    h.update(off + BLOCK > SIZE ? b.subarray(0, SIZE - off) : b);
  }
  return h.digest("hex");
}

// Global throttle so each run lasts long enough for kills to land mid-transfer.
let sent = 0;
let t0 = Date.now(); // reset when the server starts listening
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
async function throttle(n) {
  sent += n;
  const due = (sent / RATE) * 1000 - (Date.now() - t0);
  if (due > 0) await sleep(due);
}

async function serve(req, res) {
  if (!req.url.startsWith("/blob.bin")) return res.writeHead(404).end();
  if (expired) {
    pagesServed++;
    res.writeHead(200, { "Content-Type": "text/html; charset=utf-8" });
    return res.end("<!DOCTYPE html><title>Sign in</title><p>This link has expired.");
  }
  let start = 0, end = SIZE - 1, partial = false;
  const range = req.headers.range?.match(/^bytes=(\d+)-(\d*)$/);
  const ifRange = req.headers["if-range"];
  const flakyCheck = FLAKY && ifRange && req.headers.range === "bytes=0-0";
  if (flakyCheck) flakyAnswers++;
  // A real data request for the start of the file (not a 1-byte probe or
  // check). The first run makes one; every progress reset makes another.
  if (range && Number(range[1]) === 0 && req.headers.range !== "bytes=0-0") fromZero++;
  if (range && !flakyCheck && (!ifRange || ifRange === ETAG)) {
    start = Number(range[1]);
    end = range[2] ? Math.min(Number(range[2]), SIZE - 1) : SIZE - 1;
    if (start > end) return res.writeHead(416, { "Content-Range": `bytes */${SIZE}` }).end();
    partial = true;
  }
  const headers = {
    "Content-Type": "application/octet-stream",
    "Content-Length": end - start + 1,
    "Accept-Ranges": "bytes",
    ETag: ETAG,
  };
  if (partial) headers["Content-Range"] = `bytes ${start}-${end}/${SIZE}`;
  // Probes and 1-byte checks never count against the host's connection cap.
  const counted = MAX_CONNS > 0 && req.method !== "HEAD" && end - start > 0;
  if (counted && activeConns >= MAX_CONNS) {
    refused++;
    return res.writeHead(503, { "Retry-After": "5" }).end("Too many connections");
  }
  res.writeHead(partial ? 206 : 200, headers);
  if (req.method === "HEAD") return res.end();
  let closed = false;
  if (counted) {
    activeConns++;
    res.once("close", () => activeConns--);
  }
  res.on("close", () => (closed = true));
  if (H2 && end > start) {
    const tcp = req.stream.session;
    busy.set(tcp, (busy.get(tcp) ?? 0) + 1);
    mostBusy = Math.max(mostBusy, busy.size);
    res.once("close", () => (busy.get(tcp) > 1 ? busy.set(tcp, busy.get(tcp) - 1) : busy.delete(tcp)));
  }
  let off = start;
  while (off <= end && !closed) {
    if (SLOW_END && sent > SIZE / 2 && weak.size < 3 && !weak.has(res)) {
      weak.set(res, weak.size < 2 ? "slow" : "silent");
    }
    if (weak.get(res) === "silent") {
      await sleep(100);
      continue;
    }
    const k = Math.floor(off / BLOCK);
    let b = block(k).subarray(off - k * BLOCK, Math.min(BLOCK, end - k * BLOCK + 1));
    if (weak.has(res)) {
      b = b.subarray(0, 2048);
      await sleep(200);
    }
    if (!res.write(b)) {
      await new Promise((r) => {
        const done = () => { res.off("drain", done); res.off("close", done); r(); };
        res.on("drain", done).on("close", done);
      });
    }
    off += b.length;
    await throttle(b.length);
  }
  res.end();
}

// A certificate for 127.0.0.1, made on the spot. Apex is told to trust it
// through SSL_CERT_FILE; nothing is installed on the computer.
function makeCert(dir) {
  const path = (name) => join(dir, name);
  writeFileSync(path("tls.cnf"), "[req]\nprompt=no\ndistinguished_name=dn\nx509_extensions=ext\n[dn]\nCN=Apex crash test\n[ext]\nsubjectAltName=IP:127.0.0.1\nbasicConstraints=critical,CA:FALSE\n");
  execFileSync("openssl", ["req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2", "-config", path("tls.cnf"), "-keyout", path("tls.key"), "-out", path("tls.pem")], { stdio: "ignore" });
  return path;
}

// Only Apex itself; its WebView2 processes end on their own. Never use
// `taskkill /T` here: it finds children by process number alone, and Windows
// reuses those, so it can close programs that have nothing to do with this.
function kill(child) {
  if (child.exitCode === null) child.kill("SIGKILL");
}

function sha256File(path) {
  return new Promise((resolve, reject) => {
    const h = createHash("sha256");
    createReadStream(path).on("data", (d) => h.update(d)).on("end", () => resolve(h.digest("hex"))).on("error", reject);
  });
}

async function main() {
  if (!existsSync(EXE)) throw new Error(`No Apex build at ${EXE}. Run: cargo build --features crash-test`);
  console.log(`seed ${seed}, ${KILLS} kills, ${SIZE / 1048576} MB at ${RATE / 1048576} MB/s`);
  const want = expectedHash();

  const work = mkdtempSync(join(tmpdir(), "apex-crash-"));
  const tls = H2 ? makeCert(work) : null;
  const server = H2
    ? createSecureServer({ key: readFileSync(tls("tls.key")), cert: readFileSync(tls("tls.pem")) }, serve)
    : createServer(serve);
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  t0 = Date.now();
  const url = `${H2 ? "https" : "http"}://127.0.0.1:${server.address().port}/blob.bin`;

  const exe = join(work, exeName);
  copyFileSync(EXE, exe);
  writeFileSync(join(work, "portable"), "");
  const out = join(work, "out");
  const target = join(out, "blob.bin");
  const urls = SECOND ? `${url} ${url}?second` : url;
  const env = { ...process.env, APEX_CRASH_TEST_URL: urls, APEX_CRASH_TEST_DIR: out };
  if (H2) env.SSL_CERT_FILE = tls("tls.pem");
  const launch = () => spawn(exe, ["--minimized"], { env, stdio: "ignore" });

  let kills = 0;
  for (let i = 0; i < KILLS && !existsSync(target); i++) {
    const child = launch();
    if ((FLAKY || EXPIRED) && i === 0) {
      // Apex first saves progress about 1.5 s into a transfer. These modes
      // check that saved progress is kept, so the first kill has to come
      // after that; an earlier one rightly starts over. The plain run still
      // covers kills that land before the first save.
      const until = Date.now() + 30_000;
      while (sent === 0 && Date.now() < until) await sleep(50);
      await sleep(3000 + rand() * 2000);
    } else {
      await sleep(1500 + rand() * 3000);
    }
    if (existsSync(target)) { kill(child); break; }
    const before = sent;
    kill(child);
    await new Promise((r) => (child.exitCode !== null ? r() : child.once("exit", r)));
    kills++;
    console.log(`kill ${kills}: ~${(before / 1048576).toFixed(1)} MB served so far`);
    await sleep(300);
    if (EXPIRED && i === 0) {
      expired = true;
      const visit = launch();
      const until = Date.now() + 20_000;
      while (pagesServed === 0 && Date.now() < until) await sleep(50);
      await sleep(3000); // time to go wrong: reset, or save the page
      kill(visit);
      await new Promise((r) => (visit.exitCode !== null ? r() : visit.once("exit", r)));
      expired = false;
      console.log(`expired link: ${pagesServed} sign-in pages served`);
      if (existsSync(target)) { server.close(); console.error("FAIL: the sign-in page was saved as the file\nwork dir kept: " + work); process.exit(1); }
      await sleep(300);
    }
  }

  const child = launch();
  const deadline = Date.now() + (SIZE / RATE) * 1000 * 3 + 60_000;
  while (!existsSync(target) && Date.now() < deadline) await sleep(250);
  const waited = (Date.now() - t0 - (SIZE / RATE) * 1000) / 1000;
  const refusedFirst = refused;
  let second = null;
  if (SECOND && existsSync(target)) {
    const until = Date.now() + (SIZE / RATE) * 1000 * 3 + 60_000;
    const done2 = () => readdirSync(out).find((f) => f !== "blob.bin" && !f.endsWith(".adm"));
    while (!(second = done2()) && Date.now() < until) await sleep(250);
  }
  await sleep(1000); // let the completion write settle
  kill(child);
  server.close();

  const fail = (msg) => { console.error(`FAIL: ${msg}\nwork dir kept: ${work}`); process.exit(1); };
  if (!existsSync(target)) fail("the download never completed");
  if (kills === 0 && KILLS > 0) fail("no kill landed mid-download; lower --rate-mb or raise --size-mb");
  if (MAX_CONNS > 0) {
    console.log(`connection cap ${MAX_CONNS}: ${refused} extra connections refused with 503`);
    if (refused === 0) fail("the connection cap was never exercised");
  }
  if (SECOND) {
    if (!second) fail("the second download never completed");
    const again = refused - refusedFirst;
    console.log(`second download from the same host: ${again} connections refused`);
    if (again > 2) fail(`the host limit was not remembered: ${again} refusals on the second download`);
    if (statSync(join(out, second)).size !== SIZE) fail("second file has the wrong size");
    if ((await sha256File(join(out, second))) !== want) fail("second file SHA-256 mismatch");
  }
  const leftovers = readdirSync(out).filter((f) => f.endsWith(".adm"));
  if (leftovers.length) fail(`temp file left behind: ${leftovers.join(", ")}`);
  if (statSync(target).size !== SIZE) fail(`size ${statSync(target).size}, expected ${SIZE}`);
  const got = await sha256File(target);
  if (got !== want) fail(`SHA-256 mismatch\n  want ${want}\n  got  ${got}`);

  if (FLAKY) {
    // Each progress reset makes Apex ask for the start of the file again.
    console.log(`flaky If-Range answers: ${flakyAnswers}, downloads started from byte 0: ${fromZero}, served ${((sent / SIZE) * 100).toFixed(0)}% of the file size`);
    if (flakyAnswers === 0) fail("the resume check was never exercised");
    if (fromZero > 1) fail(`started from byte 0 ${fromZero} times: progress was thrown away on resume`);
  }
  if (EXPIRED) {
    console.log(`downloads started from byte 0: ${fromZero}, served ${((sent / SIZE) * 100).toFixed(0)}% of the file size`);
    if (pagesServed === 0) fail("the expired link was never visited");
    if (fromZero > 1) fail(`started from byte 0 ${fromZero} times: an expired link threw the progress away`);
  }
  if (SLOW_END) {
    const served = (sent / SIZE) * 100;
    console.log(`three bad connections: finished ${waited.toFixed(1)} s later than the server could, served ${served.toFixed(0)}% of the file size`);
    if (weak.size < 3) fail("the bad connections were never exercised; raise --size-mb");
    if (waited > 20) fail("the download waited for a slow or silent connection");
    // Every kill loses what wasn't saved yet, so this needs a run without any.
    if (kills === 0 && served > 115) fail("too much of the file was fetched twice");
  }
  if (H2) {
    console.log(`most TCP connections carrying data at once: ${mostBusy}`);
    const expected = Math.min(DEFAULT_CONNECTIONS, MAX_CONNS || Infinity);
    if (mostBusy < expected) fail(`only ${mostBusy} real connections, expected ${expected}`);
  }
  console.log(`PASS: survived ${kills} kills, SHA-256 ${got}`);
  rmSync(work, { recursive: true, force: true });
}

main().catch((e) => { console.error(e); process.exit(1); });

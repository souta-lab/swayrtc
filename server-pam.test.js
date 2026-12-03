import { expect, test } from "bun:test";
import { existsSync } from "node:fs";
import { copyFile, mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

const ACCOUNT = "swayrtc-pam-test";
const PASSWORD = "test-password-should-stay-private";
const LOGIN_MAX_FAILURES = 5;

async function readPort(child) {
  const reader = child.stdout.getReader();
  const decoder = new TextDecoder();
  const timer = setTimeout(() => child.kill("SIGKILL"), 3000);
  let output = "";
  try {
    while (true) {
      const { done, value } = await reader.read();
      if (done) throw new Error("Server exited before reporting its listening port");
      output += decoder.decode(value, { stream: true });
      const match = output.match(/listening on http:\/\/127\.0\.0\.1:(\d+) /);
      if (match) return Number(match[1]);
    }
  } finally {
    clearTimeout(timer);
    reader.releaseLock();
  }
}

async function withServer(check, preload) {
  const cwd = await mkdtemp(join(tmpdir(), "swayrtc-pam-"));
  try {
    await copyFile(new URL("./server.ts", import.meta.url), join(cwd, "server.ts"));
    await mkdir(join(cwd, ".secrets"));
    await writeFile(join(cwd, ".secrets/host-token"), "test-host-token");
    const args = ["run"];
    if (preload) {
      await writeFile(join(cwd, "pam-fixture.js"), preload);
      args.push("--preload", "./pam-fixture.js");
    }
    const child = Bun.spawn([process.execPath, ...args, "server.ts"], {
      cwd,
      env: { PORT: "0", BIND: "127.0.0.1", SWAYRTC_ACCOUNT: ACCOUNT },
      stdout: "pipe",
      stderr: "pipe",
    });
    const stderr = new Response(child.stderr).text();
    let output;
    try {
      const port = await readPort(child);
      await check(() => fetch(`http://127.0.0.1:${port}/api/login`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ username: ACCOUNT, password: PASSWORD }),
        signal: AbortSignal.timeout(2000),
      }));
    } finally {
      child.kill("SIGKILL");
      await child.exited;
      output = await stderr;
    }
    return output;
  } finally {
    await rm(cwd, { recursive: true, force: true });
  }
}

test.skipIf(existsSync("/usr/bin/pamtester"))(
  "missing pamtester returns 503 on every attempt and logs each spawn failure",
  async () => {
    const attempts = LOGIN_MAX_FAILURES + 1;
    const stderr = await withServer(async (login) => {
      for (let attempt = 0; attempt < attempts; attempt++) {
        const response = await login();
        expect(response.status).toBe(503);
        expect(await response.json()).toEqual({ error: "Authentication unavailable" });
      }
    });

    const lines = stderr.trimEnd().split("\n");
    expect(lines).toHaveLength(attempts);
    for (const line of lines) expect(line).toMatch(/^\[pam\] spawn: .*ENOENT/);
    expect(stderr).not.toContain(PASSWORD);
  },
  10_000,
);

test("nonzero pamtester exit returns 401 and counts toward lockout", async () => {
  // Substitute only the PAM command in the child server, leaving the OS untouched.
  const preload = `
    const spawn = Bun.spawn;
    Bun.spawn = (command, options) => spawn.call(Bun,
      command[0] === "/usr/bin/pamtester"
        ? [process.execPath, "-e", "await Bun.stdin.text(); process.exit(1);"]
        : command,
      options,
    );
  `;
  const stderr = await withServer(async (login) => {
    for (let attempt = 0; attempt < LOGIN_MAX_FAILURES; attempt++) {
      const response = await login();
      expect(response.status).toBe(401);
      expect(await response.text()).toBe('{"error":"Wrong password"}');
    }
    const response = await login();
    expect(response.status).toBe(429);
    expect(await response.json()).toEqual({ error: "Too many attempts" });
  }, preload);
  expect(stderr).toBe("");
}, 10_000);

test("hanging pamtester returns 503 via the timeout path and never counts toward lockout", async () => {
  // Substitute pamtester with a process that stays alive and never reads
  // stdin, and shrink only the server's 10s PAM timer so the test does not
  // wait PAM_TIMEOUT_MS of real time. The log line still reports 10000 ms.
  const preload = `
    const spawn = Bun.spawn;
    const realSetTimeout = globalThis.setTimeout;
    globalThis.setTimeout = (fn, delay, ...rest) =>
      realSetTimeout(fn, delay === 10_000 ? 50 : delay, ...rest);
    Bun.spawn = (command, options) => spawn.call(Bun,
      command[0] === "/usr/bin/pamtester"
        ? [process.execPath, "-e", "setInterval(() => {}, 1000);"]
        : command,
      options,
    );
  `;
  const attempts = LOGIN_MAX_FAILURES + 1;
  const stderr = await withServer(async (login) => {
    for (let attempt = 0; attempt < attempts; attempt++) {
      const response = await login();
      expect(response.status).toBe(503);
      expect(await response.json()).toEqual({ error: "Authentication unavailable" });
    }
  }, preload);

  const lines = stderr.trimEnd().split("\n");
  expect(lines).toHaveLength(attempts);
  for (const line of lines) expect(line).toBe("[pam] timeout: pamtester exceeded 10000 ms");
  expect(stderr).not.toContain(PASSWORD);
}, 10_000);

test("stdin failure returns 503 via the stdin path and never counts toward lockout", async () => {
  // Hand the server a fake child whose stdin write throws synchronously, so
  // pamAuthenticate takes its stdin infrastructure branch. Only the error
  // name is logged for non-spawn failures, never the message or password.
  const preload = `
    const spawn = Bun.spawn;
    Bun.spawn = (command, options) => {
      if (command[0] === "/usr/bin/pamtester") {
        return {
          stdin: {
            write() { throw new TypeError("simulated stdin failure"); },
            end() {},
          },
          exited: Promise.resolve(1),
          exitCode: 1,
          kill() {},
        };
      }
      return spawn.call(Bun, command, options);
    };
  `;
  const attempts = LOGIN_MAX_FAILURES + 1;
  const stderr = await withServer(async (login) => {
    for (let attempt = 0; attempt < attempts; attempt++) {
      const response = await login();
      expect(response.status).toBe(503);
      expect(await response.json()).toEqual({ error: "Authentication unavailable" });
    }
  }, preload);

  const lines = stderr.trimEnd().split("\n");
  expect(lines).toHaveLength(attempts);
  for (const line of lines) expect(line).toBe("[pam] stdin: TypeError");
  expect(stderr).not.toContain(PASSWORD);
  expect(stderr).not.toContain("simulated stdin failure");
}, 10_000);

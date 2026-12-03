import { expect, test } from "bun:test";
import { chmod, copyFile, mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

// Pins the audit group F fixes in capture-sway.sh:
//   C-1: the swayrtc-probe consultation is bounded by a timeout, so a hung
//        probe cannot wedge capture startup silently. An invalid
//        SWAYRTC_PROBE_TIMEOUT (non-numeric, zero, negative) must not
//        defeat that bound: it falls back to the default, out loud.
//   C-2: the qsv wf-recorder fallback runs with pipefail and preserves
//        wf-recorder's stderr, so a capture failure is neither masked by
//        ffmpeg's exit status nor stripped of its diagnostic.

async function writeExe(path, body) {
  await writeFile(path, body);
  await chmod(path, 0o755);
}

async function setup({ probe, native }) {
  const root = await mkdtemp(join(tmpdir(), "swayrtc-capture-"));
  await copyFile(new URL("./capture-sway.sh", import.meta.url), join(root, "capture-sway.sh"));
  const release = join(root, "native", "target", "release");
  await mkdir(release, { recursive: true });
  if (probe !== undefined) await writeExe(join(release, "swayrtc-probe"), probe);
  if (native !== undefined) await writeExe(join(release, "swayrtc-capture"), native);
  return root;
}

async function runCapture(root, env) {
  const child = Bun.spawn(["bash", join(root, "capture-sway.sh")], {
    cwd: root,
    env: {
      ...process.env,
      // A readable stand-in device makes run_gated exec directly instead
      // of re-exec'ing through `sg render`, which the test box lacks.
      SWAYRTC_VA_DEVICE: "/dev/null",
      ...env,
    },
    stdout: "pipe",
    stderr: "pipe",
  });
  const killer = setTimeout(() => child.kill("SIGKILL"), 20000);
  try {
    const [stdout, stderr, exitCode] = await Promise.all([
      new Response(child.stdout).text(),
      new Response(child.stderr).text(),
      child.exited,
    ]);
    return { stdout, stderr, exitCode };
  } finally {
    clearTimeout(killer);
  }
}

test("C-1: a hung swayrtc-probe times out and capture continues without a plan", async () => {
  const root = await setup({
    probe: "#!/bin/sh\nsleep 30\n",
    native: "#!/bin/sh\necho fake-native-ran >&2\nexit 0\n",
  });
  try {
    const started = Date.now();
    const { stderr, exitCode } = await runCapture(root, { SWAYRTC_PROBE_TIMEOUT: "1" });
    const elapsed = Date.now() - started;
    expect(exitCode).toBe(0);
    expect(elapsed).toBeLessThan(15000);
    expect(stderr).toContain("swayrtc-probe timed out after 1s");
    expect(stderr).toContain("fake-native-ran");
  } finally {
    await rm(root, { recursive: true, force: true });
  }
}, 25000);

test("C-1: a healthy swayrtc-probe still supplies the plan", async () => {
  const root = await setup({
    probe: "#!/bin/sh\nprintf 'SWAYRTC_PLAN_STRATEGY=cpu\\nSWAYRTC_PLAN_ENCODER=x264\\n'\n",
    native: "#!/bin/sh\necho fake-native-ran >&2\nexit 0\n",
  });
  try {
    const { stderr, exitCode } = await runCapture(root, {});
    expect(exitCode).toBe(0);
    expect(stderr).toContain("auto plan: cpu (encoder: x264)");
    expect(stderr).toContain("fake-native-ran");
  } finally {
    await rm(root, { recursive: true, force: true });
  }
}, 25000);

test("C-1: a non-numeric SWAYRTC_PROBE_TIMEOUT falls back to the default and the probe still runs", async () => {
  const root = await setup({
    probe: "#!/bin/sh\nprintf 'SWAYRTC_PLAN_STRATEGY=cpu\\nSWAYRTC_PLAN_ENCODER=x264\\n'\n",
    native: "#!/bin/sh\necho fake-native-ran >&2\nexit 0\n",
  });
  try {
    const { stderr, exitCode } = await runCapture(root, { SWAYRTC_PROBE_TIMEOUT: "abc" });
    expect(exitCode).toBe(0);
    // Without validation, timeout(1) itself fails with status 125 and the
    // script misreports that as the probe exiting with status 125.
    expect(stderr).toContain("invalid SWAYRTC_PROBE_TIMEOUT 'abc'; using default 5s");
    expect(stderr).not.toContain("exited with status 125");
    expect(stderr).toContain("auto plan: cpu (encoder: x264)");
    expect(stderr).toContain("fake-native-ran");
  } finally {
    await rm(root, { recursive: true, force: true });
  }
}, 25000);

test("C-1: a non-numeric SWAYRTC_PROBE_TIMEOUT still bounds a hung probe at the default", async () => {
  const root = await setup({
    probe: "#!/bin/sh\nsleep 30\n",
    native: "#!/bin/sh\necho fake-native-ran >&2\nexit 0\n",
  });
  try {
    const started = Date.now();
    const { stderr, exitCode } = await runCapture(root, { SWAYRTC_PROBE_TIMEOUT: "abc" });
    const elapsed = Date.now() - started;
    expect(exitCode).toBe(0);
    expect(elapsed).toBeLessThan(15000);
    expect(stderr).toContain("invalid SWAYRTC_PROBE_TIMEOUT 'abc'; using default 5s");
    expect(stderr).toContain("swayrtc-probe timed out after 5s");
    expect(stderr).toContain("fake-native-ran");
  } finally {
    await rm(root, { recursive: true, force: true });
  }
}, 25000);

test("C-1: SWAYRTC_PROBE_TIMEOUT=0 does not disable the probe bound", async () => {
  const root = await setup({
    probe: "#!/bin/sh\nsleep 30\n",
    native: "#!/bin/sh\necho fake-native-ran >&2\nexit 0\n",
  });
  try {
    const started = Date.now();
    const { stderr, exitCode } = await runCapture(root, { SWAYRTC_PROBE_TIMEOUT: "0" });
    const elapsed = Date.now() - started;
    expect(exitCode).toBe(0);
    // timeout(1) treats 0 as "no limit", so without validation this probe
    // would hang capture startup for its full 30s sleep (and forever for
    // a truly hung probe); the harness kill would fire at 20s instead.
    expect(elapsed).toBeLessThan(15000);
    expect(stderr).toContain("invalid SWAYRTC_PROBE_TIMEOUT '0'; using default 5s");
    expect(stderr).toContain("swayrtc-probe timed out after 5s");
    expect(stderr).toContain("fake-native-ran");
  } finally {
    await rm(root, { recursive: true, force: true });
  }
}, 25000);

test("C-2: qsv fallback surfaces a wf-recorder failure (pipefail) and its stderr", async () => {
  const root = await setup({});
  try {
    const bin = join(root, "fakebin");
    await mkdir(bin);
    await writeExe(join(bin, "wf-recorder"), "#!/bin/sh\necho wf-recorder-boom-diagnostic >&2\nexit 3\n");
    await writeExe(join(bin, "ffmpeg"), "#!/bin/sh\ncat >/dev/null\nexit 0\n");
    const { stderr, exitCode } = await runCapture(root, {
      SWAYRTC_ENCODER: "qsv",
      PATH: `${bin}:${process.env.PATH}`,
    });
    // Without pipefail the pipeline would report ffmpeg's 0.
    expect(exitCode).not.toBe(0);
    // Without stderr preservation this diagnostic would be lost to /dev/null.
    expect(stderr).toContain("wf-recorder-boom-diagnostic");
  } finally {
    await rm(root, { recursive: true, force: true });
  }
}, 25000);

test("C-2: qsv fallback passes frames through when both sides succeed", async () => {
  const root = await setup({});
  try {
    const bin = join(root, "fakebin");
    await mkdir(bin);
    await writeExe(join(bin, "wf-recorder"), "#!/bin/sh\nprintf 'frame-bytes'\nexit 0\n");
    await writeExe(join(bin, "ffmpeg"), "#!/bin/sh\ncat\nexit 0\n");
    const { stdout, exitCode } = await runCapture(root, {
      SWAYRTC_ENCODER: "qsv",
      PATH: `${bin}:${process.env.PATH}`,
    });
    expect(exitCode).toBe(0);
    expect(stdout).toContain("frame-bytes");
  } finally {
    await rm(root, { recursive: true, force: true });
  }
}, 25000);

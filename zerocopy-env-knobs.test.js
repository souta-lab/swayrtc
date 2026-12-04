// Pins the zero-copy C pipelines' env-knob defence (q-hobby-repos-0074).
//
// capture-sway.sh validates SWAYRTC_QP / SWAYRTC_GOP before exporting
// them, but SWAYRTC_BITRATE_KBPS never passes through the shell, and the
// C binaries can be run without the shell in front of them. Their old
// atoi(getenv(...)) reads turned non-numeric input into 0 silently:
// "abc" QP looked like a deliberate QP 0, GOP 0 meant an infinite GOP,
// and a 0/negative bitrate was handed to the encoder as-is. The C side
// now validates for itself via native/gpu/env-knobs.h; this test
// compiles and runs the header's unit test, and statically pins that
// both binaries route all three knobs through it (no atoi left).
// q-hobby-repos-0075 extends the same treatment to capture's string knob
// SWAYRTC_RC (only "vbr"/"cqp" valid; typos used to silently become VBR)
// and to the SWAYRTC_TIMING flag (presence-only check made "0" mean on).
import { describe, expect, test } from "bun:test";
import { execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const root = import.meta.dir;
const gpuDir = join(root, "native", "gpu");

describe("zerocopy env knobs (C side)", () => {
  test("env-knobs.h validation behaviour", () => {
    const dir = mkdtempSync(join(tmpdir(), "swayrtc-env-knobs-"));
    const bin = join(dir, "env-knobs.test");
    execFileSync("cc", ["-std=c11", "-Wall", "-Wextra", "-Werror",
      "-o", bin, join(gpuDir, "env-knobs.test.c")]);
    const out = execFileSync(bin, { encoding: "utf8" });
    expect(out).toContain("env-knobs.test: PASS");
  });

  test("both binaries read QP/GOP/BITRATE_KBPS through the validated helper", () => {
    for (const file of ["zerocopy-capture.c", "zerocopy-encode.c"]) {
      const src = readFileSync(join(gpuDir, file), "utf8");
      for (const knob of ["SWAYRTC_QP", "SWAYRTC_GOP", "SWAYRTC_BITRATE_KBPS"]) {
        expect(src).toContain(`swayrtc_env_knob(`);
        expect(src).toContain(`"${knob}"`);
      }
      // No unvalidated numeric env read may come back.
      expect(src).not.toContain("atoi");
    }
  });

  test("capture also validates SWAYRTC_VBV (was the last atoi in the file)", () => {
    const src = readFileSync(join(gpuDir, "zerocopy-capture.c"), "utf8");
    expect(src).toContain(`"SWAYRTC_VBV", 500000, 1, INT_MAX`);
  });

  test("capture validates the SWAYRTC_RC string knob (typos no longer silently mean VBR)", () => {
    const src = readFileSync(join(gpuDir, "zerocopy-capture.c"), "utf8");
    expect(src).toContain(`swayrtc_env_rc_is_cqp(`);
    // The unvalidated direct read must not come back.
    expect(src).not.toContain(`getenv("SWAYRTC_RC")`);
  });

  test("capture reads SWAYRTC_TIMING through the flag helper (\"0\" is off)", () => {
    const src = readFileSync(join(gpuDir, "zerocopy-capture.c"), "utf8");
    expect(src).toContain(`swayrtc_env_flag("SWAYRTC_TIMING")`);
    // The presence-only check must not come back.
    expect(src).not.toContain(`getenv("SWAYRTC_TIMING")`);
  });
});

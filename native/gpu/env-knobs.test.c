// Unit test for env-knobs.h: pins the invalid-value behaviour of the
// zero-copy encoder knobs. Plain C, no VA/Wayland dependencies, so it
// runs anywhere cc does:  cc -o env-knobs.test env-knobs.test.c && ./env-knobs.test
// The invalid cases print the fallback diagnostic on stderr by design.
#define _POSIX_C_SOURCE 200809L // setenv/unsetenv under -std=c11
#include <stdio.h>
#include <stdlib.h>

#include "env-knobs.h"

static int failures = 0;

static void check(const char *name, const char *raw, int fallback,
                  int min, int max, int want) {
    if (raw) setenv(name, raw, 1); else unsetenv(name);
    int got = swayrtc_env_knob("env-knobs.test", name, fallback, min, max);
    if (got != want) {
        fprintf(stderr, "FAIL %s='%s' fallback=%d range=[%d,%d]: got %d, want %d\n",
                name, raw ? raw : "(unset)", fallback, min, max, got, want);
        failures++;
    }
}

static void check_rc(const char *raw, int want_cqp) {
    if (raw) setenv("SWAYRTC_RC", raw, 1); else unsetenv("SWAYRTC_RC");
    int got = swayrtc_env_rc_is_cqp("env-knobs.test");
    if (got != want_cqp) {
        fprintf(stderr, "FAIL SWAYRTC_RC='%s': got cqp=%d, want %d\n",
                raw ? raw : "(unset)", got, want_cqp);
        failures++;
    }
}

static void check_flag(const char *name, const char *raw, int want) {
    if (raw) setenv(name, raw, 1); else unsetenv(name);
    int got = swayrtc_env_flag(name);
    if (got != want) {
        fprintf(stderr, "FAIL %s='%s': got %d, want %d\n",
                name, raw ? raw : "(unset)", got, want);
        failures++;
    }
}

int main(void) {
    // QP: range 0..51 (h264_vaapi -qp / libx264 -crf), fallback differs
    // per binary; 24 here so a silent atoi 0 cannot masquerade as a pass.
    check("SWAYRTC_QP", NULL, 24, 0, 51, 24);
    check("SWAYRTC_QP", "0", 24, 0, 51, 0);    // boundary: deliberate QP 0 is valid
    check("SWAYRTC_QP", "51", 24, 0, 51, 51);  // boundary: top of range
    check("SWAYRTC_QP", "52", 24, 0, 51, 24);
    check("SWAYRTC_QP", "abc", 24, 0, 51, 24); // atoi gave 0: looked like QP 0
    check("SWAYRTC_QP", "-3", 24, 0, 51, 24);
    check("SWAYRTC_QP", "24x", 24, 0, 51, 24); // atoi silently dropped the junk
    check("SWAYRTC_QP", "", 24, 0, 51, 24);
    check("SWAYRTC_QP", " 24", 24, 0, 51, 24);
    check("SWAYRTC_QP", "99999999999999999999", 24, 0, 51, 24); // overflow

    // GOP: positive only. 0 is an infinite GOP to the encoder, not a default.
    check("SWAYRTC_GOP", NULL, 60, 1, 2147483647, 60);
    check("SWAYRTC_GOP", "60", 60, 1, 2147483647, 60);
    check("SWAYRTC_GOP", "1", 60, 1, 2147483647, 1);
    check("SWAYRTC_GOP", "0", 60, 1, 2147483647, 60);
    check("SWAYRTC_GOP", "-1", 60, 1, 2147483647, 60);
    check("SWAYRTC_GOP", "abc", 60, 1, 2147483647, 60);

    // BITRATE_KBPS: positive only; never passes through capture-sway.sh,
    // so this C-side check is the only defence it has.
    check("SWAYRTC_BITRATE_KBPS", NULL, 20000, 1, 2147483647, 20000);
    check("SWAYRTC_BITRATE_KBPS", "20000", 20000, 1, 2147483647, 20000);
    check("SWAYRTC_BITRATE_KBPS", "0", 20000, 1, 2147483647, 20000);
    check("SWAYRTC_BITRATE_KBPS", "-5000", 20000, 1, 2147483647, 20000);
    check("SWAYRTC_BITRATE_KBPS", "fast", 20000, 1, 2147483647, 20000);
    check("SWAYRTC_BITRATE_KBPS", "6000kbps", 20000, 1, 2147483647, 20000);

    // VBV (capture only): positive only; atoi("abc") gave a 0 buffer size.
    check("SWAYRTC_VBV", NULL, 500000, 1, 2147483647, 500000);
    check("SWAYRTC_VBV", "0", 500000, 1, 2147483647, 500000);
    check("SWAYRTC_VBV", "abc", 500000, 1, 2147483647, 500000);

    // RC: only the exact strings "vbr"/"cqp" are valid. Everything else
    // (typo, uppercase, unknown, empty) falls back to vbr; before this,
    // strcmp(rc, "cqp") != 0 made all of them silently VBR, so a mistyped
    // request for CQP was indistinguishable from a deliberate VBR.
    check_rc(NULL, 0);
    check_rc("vbr", 0);
    check_rc("cqp", 1);
    check_rc("CQP", 0);  // uppercase used to silently mean VBR; now loud fallback, same result
    check_rc("VBR", 0);
    check_rc("cqpp", 0); // typo
    check_rc("cbr", 0);  // a real VAAPI mode name, but not one this knob accepts
    check_rc("", 0);
    check_rc(" cqp", 0);

    // TIMING flag: presence alone used to be the check, so "0" enabled
    // the timing prints. Now "0" and "" are off, anything else set is on.
    check_flag("SWAYRTC_TIMING", NULL, 0);
    check_flag("SWAYRTC_TIMING", "0", 0);
    check_flag("SWAYRTC_TIMING", "", 0);
    check_flag("SWAYRTC_TIMING", "1", 1);
    check_flag("SWAYRTC_TIMING", "yes", 1);

    if (failures) {
        fprintf(stderr, "env-knobs.test: %d failure(s)\n", failures);
        return 1;
    }
    printf("env-knobs.test: PASS\n");
    return 0;
}

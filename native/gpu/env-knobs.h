// SwayRTC zero-copy pipelines: validated reading of the encoder knobs
// (numeric: SWAYRTC_QP / SWAYRTC_GOP / SWAYRTC_BITRATE_KBPS, SWAYRTC_VBV;
// string: SWAYRTC_RC; flag: SWAYRTC_TIMING).
//
// These used to be read with atoi(getenv(...)). atoi has no error channel:
// a non-numeric value becomes 0, trailing junk is ignored ("24x" -> 24),
// a leading '-' survives, and overflow is undefined. Every one of those
// outcomes is wrong here, and silently so:
//   - QP "abc" -> 0 looks exactly like a deliberate QP 0 (best quality),
//     while QP 52+ or negative is outside the 0..51 range both
//     h264_vaapi -qp and libx264 -crf accept and kills encoder open.
//   - GOP 0 is not "default": to the encoder it means an infinite GOP
//     (no periodic keyframes), and a negative GOP is rejected at open.
//   - BITRATE_KBPS 0 or negative gives bit_rate <= 0, rejected at open.
// capture-sway.sh validates QP/GOP before exporting them, but it has no
// SWAYRTC_BITRATE_KBPS knob at all (its bitrate knob is the string
// SWAYRTC_BITRATE for the ffmpeg paths), and the C binaries can also be
// run without the shell in front of them. The C side therefore validates
// for itself: anything that is not a plain decimal integer inside
// [min, max] falls back to the caller's default, out loud on stderr, in
// the same shape as capture-sway.sh's fallbacks.
#ifndef SWAYRTC_ENV_KNOBS_H
#define SWAYRTC_ENV_KNOBS_H

#include <errno.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static inline int swayrtc_env_knob(const char *prog, const char *name,
                                   int fallback, int min, int max) {
    const char *raw = getenv(name);
    if (!raw) return fallback;
    // Plain decimal only: no sign, no leading whitespace, no empty string.
    // (strtol alone would accept all three, and "-3" must not survive.)
    if (raw[0] < '0' || raw[0] > '9') {
        fprintf(stderr, "%s: invalid %s '%s'; using default %d\n",
                prog, name, raw, fallback);
        return fallback;
    }
    errno = 0;
    char *end = NULL;
    long v = strtol(raw, &end, 10);
    if (errno != 0 || end == raw || *end != '\0' || v < min || v > max) {
        fprintf(stderr, "%s: invalid %s '%s'; using default %d\n",
                prog, name, raw, fallback);
        return fallback;
    }
    return (int)v;
}

// SWAYRTC_RC is the string knob: exactly "vbr" (the default) or "cqp".
// It used to be read as strcmp(rc, "cqp") != 0 -> VBR, so every typo,
// uppercase variant ("CQP") and unknown value silently became VBR —
// indistinguishable from a deliberate choice, and the operator who asked
// for CQP got VBR with no sign anything was wrong. Same treatment as the
// numeric knobs: anything that is not exactly one of the two valid values
// falls back to the default, out loud on stderr. Returns 1 for CQP,
// 0 for VBR (including the fallback).
static inline int swayrtc_env_rc_is_cqp(const char *prog) {
    const char *raw = getenv("SWAYRTC_RC");
    if (!raw || strcmp(raw, "vbr") == 0) return 0;
    if (strcmp(raw, "cqp") == 0) return 1;
    fprintf(stderr, "%s: invalid SWAYRTC_RC '%s'; using default vbr\n",
            prog, raw);
    return 0;
}

// Boolean flag knobs (SWAYRTC_TIMING): enabled when set to a non-empty
// value other than "0". The old presence check (getenv(...) != NULL)
// treated SWAYRTC_TIMING=0 as enabled, so the obvious way to turn the
// timing prints off in a script turned them on instead. "0" and ""
// are off; any other value ("1", "yes", ...) is on.
static inline int swayrtc_env_flag(const char *name) {
    const char *raw = getenv(name);
    if (!raw || raw[0] == '\0') return 0;
    return strcmp(raw, "0") != 0;
}

#endif

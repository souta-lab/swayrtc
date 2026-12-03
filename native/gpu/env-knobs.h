// SwayRTC zero-copy pipelines: validated reading of the numeric encoder
// knobs (SWAYRTC_QP / SWAYRTC_GOP / SWAYRTC_BITRATE_KBPS, SWAYRTC_VBV).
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

#endif

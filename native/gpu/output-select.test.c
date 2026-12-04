// Unit test for output-select.h: pins the SWAYRTC_OUTPUT selection
// behaviour of zerocopy-capture. Plain C, no Wayland dependencies (the
// selector works on opaque handles), so it runs anywhere cc does:
//   cc -o output-select.test output-select.test.c && ./output-select.test
#include <stdio.h>
#include <string.h>

#include "output-select.h"

static int failures = 0;

// Handles are opaque to the selector; distinct addresses are all it needs.
static int handle_a, handle_b, handle_c;

static void check_pick(const char *label,
                       const struct swayrtc_output_selector *sel,
                       const char *want, const void *want_handle) {
    const void *got = swayrtc_output_selector_pick(sel, want);
    if (got != want_handle) {
        fprintf(stderr, "FAIL %s: pick('%s') got %p, want %p\n",
                label, want ? want : "(null)", got, want_handle);
        failures++;
    }
}

static void check_int(const char *label, int got, int want) {
    if (got != want) {
        fprintf(stderr, "FAIL %s: got %d, want %d\n", label, got, want);
        failures++;
    }
}

int main(void) {
    // No outputs registered: nothing can be picked, no fallback exists.
    {
        struct swayrtc_output_selector sel = {0};
        check_pick("empty", &sel, "HEADLESS-1", NULL);
        check_pick("empty-null-want", &sel, NULL, NULL);
        check_int("empty-any-capable",
                  swayrtc_output_selector_any_name_capable(&sel), 0);
        if (swayrtc_output_selector_first(&sel) != NULL) {
            fprintf(stderr, "FAIL empty-first: got non-NULL\n");
            failures++;
        }
    }

    // The regression case: the wanted output is NOT the first one
    // advertised. The old code always captured the first wl_output.
    {
        struct swayrtc_output_selector sel = {0};
        int ia = swayrtc_output_selector_add(&sel, &handle_a, 11, 1);
        int ib = swayrtc_output_selector_add(&sel, &handle_b, 12, 1);
        int ic = swayrtc_output_selector_add(&sel, &handle_c, 13, 1);
        swayrtc_output_selector_note_name(&sel, ia, "DP-1");
        swayrtc_output_selector_note_name(&sel, ib, "HEADLESS-1");
        swayrtc_output_selector_note_name(&sel, ic, "HDMI-A-1");
        check_pick("second-of-three", &sel, "HEADLESS-1", &handle_b);
        check_pick("first-of-three", &sel, "DP-1", &handle_a);
        check_pick("third-of-three", &sel, "HDMI-A-1", &handle_c);
        // A typo'd / absent name matches nothing (caller dies on NULL).
        check_pick("absent", &sel, "HEADLESS-2", NULL);
        // Matching is exact, not a prefix test.
        check_pick("prefix-is-not-a-match", &sel, "HEADLESS", NULL);
        check_pick("superstring-is-not-a-match", &sel, "HEADLESS-1X", NULL);
        check_int("any-capable", swayrtc_output_selector_any_name_capable(&sel), 1);
    }

    // Duplicate advertised names: the first registered output wins.
    {
        struct swayrtc_output_selector sel = {0};
        int ia = swayrtc_output_selector_add(&sel, &handle_a, 21, 1);
        int ib = swayrtc_output_selector_add(&sel, &handle_b, 22, 1);
        swayrtc_output_selector_note_name(&sel, ia, "HEADLESS-1");
        swayrtc_output_selector_note_name(&sel, ib, "HEADLESS-1");
        check_pick("duplicate-first-wins", &sel, "HEADLESS-1", &handle_a);
    }

    // Removal: a removed output is no longer pickable, the others are.
    {
        struct swayrtc_output_selector sel = {0};
        int ia = swayrtc_output_selector_add(&sel, &handle_a, 31, 1);
        int ib = swayrtc_output_selector_add(&sel, &handle_b, 32, 1);
        swayrtc_output_selector_note_name(&sel, ia, "HEADLESS-1");
        swayrtc_output_selector_note_name(&sel, ib, "DP-1");
        swayrtc_output_selector_remove(&sel, 31);
        check_pick("removed-not-picked", &sel, "HEADLESS-1", NULL);
        check_pick("survivor-still-picked", &sel, "DP-1", &handle_b);
        // Removing an unknown registry name changes nothing.
        swayrtc_output_selector_remove(&sel, 999);
        check_pick("unknown-remove-noop", &sel, "DP-1", &handle_b);
    }

    // Legacy compositors (wl_output v1-v3) never send name events:
    // nothing is name-capable, and the caller falls back to first().
    {
        struct swayrtc_output_selector sel = {0};
        swayrtc_output_selector_add(&sel, &handle_a, 41, 0);
        swayrtc_output_selector_add(&sel, &handle_b, 42, 0);
        check_int("legacy-none-capable",
                  swayrtc_output_selector_any_name_capable(&sel), 0);
        check_pick("legacy-no-pick", &sel, "HEADLESS-1", NULL);
        if (swayrtc_output_selector_first(&sel) != &handle_a) {
            fprintf(stderr, "FAIL legacy-first: want handle_a\n");
            failures++;
        }
        // One name-capable output makes names authoritative again.
        swayrtc_output_selector_add(&sel, &handle_c, 43, 1);
        check_int("mixed-one-capable",
                  swayrtc_output_selector_any_name_capable(&sel), 1);
    }

    // An output that never reported a name (capable, but the event has
    // not arrived) cannot be picked, even in the wanted position.
    {
        struct swayrtc_output_selector sel = {0};
        int ia = swayrtc_output_selector_add(&sel, &handle_a, 51, 1);
        swayrtc_output_selector_add(&sel, &handle_b, 52, 1);
        swayrtc_output_selector_note_name(&sel, ia, "DP-1");
        check_pick("nameless-not-picked", &sel, "HEADLESS-1", NULL);
        check_pick("named-still-picked", &sel, "DP-1", &handle_a);
    }

    // note_name is defensive about its slot argument.
    {
        struct swayrtc_output_selector sel = {0};
        int ia = swayrtc_output_selector_add(&sel, &handle_a, 61, 1);
        swayrtc_output_selector_note_name(&sel, -1, "HEADLESS-1");
        swayrtc_output_selector_note_name(&sel, 99, "HEADLESS-1");
        swayrtc_output_selector_note_name(&sel, ia, NULL);
        check_pick("bad-slot-ignored", &sel, "HEADLESS-1", NULL);
    }

    // Name-length boundary: 63 chars (the longest want_output can be)
    // is recorded and matches; 64 chars is dropped, not truncated into
    // a false match for a want equal to its first 63 chars.
    {
        struct swayrtc_output_selector sel = {0};
        int ia = swayrtc_output_selector_add(&sel, &handle_a, 71, 1);
        int ib = swayrtc_output_selector_add(&sel, &handle_b, 72, 1);
        char name63[64], name64[65];
        memset(name63, 'B', 63); name63[63] = '\0';
        memset(name64, 'C', 64); name64[64] = '\0';
        swayrtc_output_selector_note_name(&sel, ia, name63);
        swayrtc_output_selector_note_name(&sel, ib, name64);
        check_pick("len63-matches", &sel, name63, &handle_a);
        char first63of64[64];
        memcpy(first63of64, name64, 63); first63of64[63] = '\0';
        check_pick("len64-not-truncated", &sel, first63of64, NULL);
    }

    // Table cap: the MAX-th add still succeeds, the (MAX+1)-th is
    // refused a slot, and picks still work for the registered ones.
    {
        struct swayrtc_output_selector sel = {0};
        static int handles[SWAYRTC_OUTPUT_SELECT_MAX + 1];
        int last_ok = -2, past_cap = -2;
        for (int i = 0; i < SWAYRTC_OUTPUT_SELECT_MAX + 1; i++) {
            int idx = swayrtc_output_selector_add(
                &sel, &handles[i], (uint32_t)(100 + i), 1);
            if (i == SWAYRTC_OUTPUT_SELECT_MAX - 1) last_ok = idx;
            if (i == SWAYRTC_OUTPUT_SELECT_MAX) past_cap = idx;
        }
        check_int("cap-maxth-succeeds", last_ok, SWAYRTC_OUTPUT_SELECT_MAX - 1);
        check_int("cap-next-refused", past_cap, -1);
        swayrtc_output_selector_note_name(&sel, 0, "HEADLESS-1");
        check_pick("cap-first-still-picked", &sel, "HEADLESS-1", &handles[0]);
    }

    if (failures) {
        fprintf(stderr, "output-select.test: %d failure(s)\n", failures);
        return 1;
    }
    printf("output-select.test: PASS\n");
    return 0;
}

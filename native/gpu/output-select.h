// SwayRTC zero-copy capture: choosing which wl_output to capture.
//
// SWAYRTC_OUTPUT (validated by env-knobs.h into want_output) names the
// output, but the choice used to have no effect: the registry handler
// kept the FIRST wl_output it bound in `output`, and the wl_output name
// listener only set an `output_found` flag that nothing ever read. On a
// multi-output compositor the capture therefore always took whichever
// output the compositor happened to advertise first, regardless of the
// knob — and a typo'd name was indistinguishable from a correct one.
//
// This selector is the fix, kept as pure bookkeeping over opaque
// handles so it can be unit-tested without a compositor: the registry
// handler registers every bound wl_output, the name listener records
// each output's advertised name against its slot, and once the initial
// roundtrips have delivered the names, pick() returns the handle whose
// name matches want_output exactly — or NULL, in which case the caller
// dies out loud, listing what was actually advertised. There is
// deliberately no "fall back to the first output" when names were
// delivered: silently capturing the wrong screen is worse than not
// capturing, and the operator asked for a specific output by name.
//
// One exception: wl_output's name event only exists since protocol
// version 4. A compositor advertising wl_output v1–v3 can never report
// a name, so name matching is impossible there rather than failed.
// add() therefore records whether each output was bound at a
// name-capable version, and when NO registered output is name-capable
// the caller may fall back to the first output (the pre-selector
// behaviour) with a loud warning that the knob cannot be honoured.
// As soon as one output can report names, names are authoritative.
#ifndef SWAYRTC_OUTPUT_SELECT_H
#define SWAYRTC_OUTPUT_SELECT_H

#include <stdint.h>
#include <string.h>

#define SWAYRTC_OUTPUT_SELECT_MAX 16
#define SWAYRTC_OUTPUT_NAME_LEN 64

struct swayrtc_output_selector {
    const void *handles[SWAYRTC_OUTPUT_SELECT_MAX];
    char names[SWAYRTC_OUTPUT_SELECT_MAX][SWAYRTC_OUTPUT_NAME_LEN];
    uint32_t registry_names[SWAYRTC_OUTPUT_SELECT_MAX];
    int has_name[SWAYRTC_OUTPUT_SELECT_MAX];
    int name_capable[SWAYRTC_OUTPUT_SELECT_MAX];
    int count;
};

// Register one bound output; returns its slot index (for the name
// listener's user data), or -1 when the table is full. Outputs past
// the cap are ignored by the selector: they can never be picked, so a
// wanted output beyond the cap ends in the caller's loud die rather
// than a silent wrong capture.
static inline int swayrtc_output_selector_add(
        struct swayrtc_output_selector *sel, const void *handle,
        uint32_t registry_name, int name_capable) {
    if (sel->count >= SWAYRTC_OUTPUT_SELECT_MAX) return -1;
    int idx = sel->count++;
    sel->handles[idx] = handle;
    sel->names[idx][0] = '\0';
    sel->registry_names[idx] = registry_name;
    sel->has_name[idx] = 0;
    sel->name_capable[idx] = name_capable;
    return idx;
}

// Record the name a compositor advertised for slot idx. A name too
// long for the buffer is dropped (slot stays nameless): want_output
// itself is at most SWAYRTC_OUTPUT_NAME_LEN-1 chars (env-knobs.h
// enforces that against the same buffer size), so an over-long
// advertised name can never be the wanted one, and storing a
// truncated copy could false-match a want that happens to equal the
// truncation.
static inline void swayrtc_output_selector_note_name(
        struct swayrtc_output_selector *sel, int idx, const char *name) {
    if (idx < 0 || idx >= sel->count || !name) return;
    if (strlen(name) >= SWAYRTC_OUTPUT_NAME_LEN) return;
    memcpy(sel->names[idx], name, strlen(name) + 1);
    sel->has_name[idx] = 1;
}

// Forget the output the compositor removed (registry global_remove):
// its slot must not stay pickable with a stale name and a dead handle.
static inline void swayrtc_output_selector_remove(
        struct swayrtc_output_selector *sel, uint32_t registry_name) {
    for (int i = 0; i < sel->count; i++) {
        if (sel->handles[i] && sel->registry_names[i] == registry_name) {
            sel->handles[i] = NULL;
            sel->names[i][0] = '\0';
            sel->has_name[i] = 0;
        }
    }
}

// The handle whose advertised name is exactly `want`, or NULL when no
// registered output has reported that name (yet, or ever). With
// duplicate names the first registered output wins.
static inline const void *swayrtc_output_selector_pick(
        const struct swayrtc_output_selector *sel, const char *want) {
    if (!want) return NULL;
    for (int i = 0; i < sel->count; i++) {
        if (sel->handles[i] && sel->has_name[i] &&
            strcmp(sel->names[i], want) == 0)
            return sel->handles[i];
    }
    return NULL;
}

// 1 when at least one registered output was bound at a version that
// can report names (wl_output v4+); see the header comment for why the
// caller branches on this.
static inline int swayrtc_output_selector_any_name_capable(
        const struct swayrtc_output_selector *sel) {
    for (int i = 0; i < sel->count; i++)
        if (sel->handles[i] && sel->name_capable[i]) return 1;
    return 0;
}

// The first still-registered output, or NULL when there is none. Only
// for the legacy (no name-capable output) fallback.
static inline const void *swayrtc_output_selector_first(
        const struct swayrtc_output_selector *sel) {
    for (int i = 0; i < sel->count; i++)
        if (sel->handles[i]) return sel->handles[i];
    return NULL;
}

#endif

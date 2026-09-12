// Copyright 2026 Open Trust Group. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// Positive control for AddressSanitizer.
//
// ASan can fail silently: if the shadow region is never established the
// instrumentation still runs, but every poison and every check lands in
// ordinary unreserved address space, so a clean run means "inert", not
// "clean".  This binary makes that distinguishable.  Build it in the asan
// variant (select_variant = [ "asan/asan_smoke" ]) and run:
//
//   asan_smoke bounds   report the shadow bounds the loader handed the runtime
//   asan_smoke stack    deliberate stack out-of-bounds write; must be caught
//   asan_smoke heap     deliberate heap use-after-free; must be caught
//
// "bounds" is the one that matters: a shadow_base of 0 means no shadow was
// mapped and no other result from this binary can be trusted.
//
// The exit status is the whole verdict, so the outcomes are given distinct
// values:
//
//   0   the probe's own success -- "bounds" found a mapped shadow
//   1   ASan reported the error and killed the process.  This is what
//       "stack" and "heap" must produce, and compiler-rt's default
//       exitcode is what supplies it.
//   3   instrumented, but the access was not caught: ASan is inert
//   77  not built with ASan at all, so there is nothing to assert
//
// 1 and 3 were the same value once, and that is what kept this suite out of
// the gate: a probe ASan had killed and a probe that walked away from its own
// out-of-bounds write both exited 1, so only the log could tell them apart.

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <zircon/sanitizer.h>

// An uncaught access means ASan is inert, which is a failure. Distinct from
// the 1 the runtime exits with when it does catch one.
#define EXIT_INERT 3
// The probe could not set itself up, so it never reached the access it
// exists to make. Not a verdict on ASan, but not a pass either.
#define EXIT_PROBE_ERROR 4
// Nothing to assert: this binary was not built in the asan variant. The
// manifest maps this to a skip, so the suite can sit in the gating set and
// stay quiet on the default build.
#define EXIT_NOT_INSTRUMENTED 77

#if defined(__has_feature)
#if __has_feature(address_sanitizer)
#define ASAN_SMOKE_INSTRUMENTED 1
#endif
#endif
#ifndef ASAN_SMOKE_INSTRUMENTED
#define ASAN_SMOKE_INSTRUMENTED 0
#endif

static int report_bounds(void) {
  sanitizer_shadow_bounds_t b = __sanitizer_shadow_bounds();
  printf("asan_smoke: shadow_base  = 0x%lx\n", (unsigned long)b.shadow_base);
  printf("asan_smoke: shadow_limit = 0x%lx\n", (unsigned long)b.shadow_limit);
  printf("asan_smoke: memory_limit = 0x%lx\n", (unsigned long)b.memory_limit);
  if (b.shadow_base == 0 || b.shadow_limit <= b.shadow_base) {
    printf("asan_smoke: FAIL no shadow region -- ASan is inert\n");
    return EXIT_INERT;
  }
  printf("asan_smoke: PASS shadow region is mapped\n");
  return 0;
}

// Keep the compiler from folding the index away without also keeping it from
// instrumenting the access.
static volatile size_t g_idx = 20;

static int probe_stack(void) {
  char buf[16];
  memset(buf, 0, sizeof(buf));
  printf("asan_smoke: writing buf[%zu] of %zu\n", g_idx, sizeof(buf));
  fflush(stdout);
  buf[g_idx] = (char)0xAA;
  printf("asan_smoke: FAIL stack OOB was NOT caught (buf[0]=%d)\n", buf[0]);
  return EXIT_INERT;
}

static int probe_heap(void) {
  char* p = malloc(16);
  if (p == NULL) {
    printf("asan_smoke: FAIL malloc\n");
    return EXIT_PROBE_ERROR;
  }
  memset(p, 0, 16);
  free(p);
  printf("asan_smoke: reading freed block\n");
  fflush(stdout);
  printf("asan_smoke: FAIL heap UAF was NOT caught (p[0]=%d)\n", p[0]);
  return EXIT_INERT;
}

int main(int argc, char** argv) {
  const char* what = (argc > 1) ? argv[1] : "bounds";
  // A branch rather than an #if, so the probes below stay compiled and the
  // uninstrumented build still type-checks all of them.
  if (!ASAN_SMOKE_INSTRUMENTED) {
    // Answer before probing, not after. An uninstrumented run would report a
    // zero shadow and walk away from both deliberate errors, which reads
    // exactly like an inert ASan -- and its stack write would be real
    // corruption of this frame rather than a caught one.
    printf("asan_smoke: SKIP built without ASan; select_variant does not name"
           " this binary\n");
    return EXIT_NOT_INSTRUMENTED;
  }
  if (strcmp(what, "bounds") == 0) {
    return report_bounds();
  }
  if (strcmp(what, "stack") == 0) {
    return probe_stack();
  }
  if (strcmp(what, "heap") == 0) {
    return probe_heap();
  }
  printf("usage: asan_smoke [bounds|stack|heap]\n");
  return 2;
}

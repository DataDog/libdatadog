// Copyright 2026-Present Datadog, Inc. https://www.datadoghq.com/
// SPDX-License-Identifier: Apache-2.0

// The C API, used from C: every kind of table, fork and threads.
// c-test.sh runs it under AddressSanitizer and UndefinedBehaviorSanitizer.

#include <assert.h>
#include <pthread.h>
#include <stdio.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>
#include <datadog/profiling_ng.h>

#define OK DDOG_PROF_STATUS_OK
#define S(str) ((const uint8_t *)(str)), strlen(str)
#define CHECK(x) do { ddog_prof_Status _s = (x); if (_s != OK) { \
    fprintf(stderr, "%s:%d: %s -> %d\n", __FILE__, __LINE__, #x, (int)_s); return 1; } } while (0)
#define EXPECT(x, want) do { ddog_prof_Status _s = (x); if (_s != (want)) { \
    fprintf(stderr, "%s:%d: %s -> %d, want %d\n", __FILE__, __LINE__, #x, (int)_s, (int)(want)); return 1; } } while (0)

/* The three kinds of string table. */
enum { FORKABLE, THREADED, LOCAL, KINDS };
static const char *const kind_name[KINDS] = { "forkable", "threaded", "local" };

static ddog_prof_Status make(int kind, ddog_prof_StringTable **out) {
  switch (kind) {
    case FORKABLE: return ddog_prof_StringTable_new_forkable(2, 1 << 20, "/tmp", out);
    case THREADED: return ddog_prof_StringTable_new_threaded(2, 1 << 20, out);
    default:       return ddog_prof_StringTable_new_local(out);
  }
}

static ddog_prof_StringIndex intern(const ddog_prof_StringTable *t, const char *s) {
  ddog_prof_StringIndex index = 0xFFFFFFFF;
  ddog_prof_Status st;
  /* Busy is a retryable status for the shared kinds, not an error. */
  while ((st = ddog_prof_StringTable_intern(t, S(s), &index)) == DDOG_PROF_STATUS_BUSY) {}
  assert(st == OK);
  return index;
}

struct intern_job { const ddog_prof_StringTable *t; ddog_prof_StringIndex indices[64]; };
static void *intern_thread(void *p) {
  struct intern_job *j = p;
  char buf[32];
  for (int i = 0; i < 64; i++) {
    snprintf(buf, sizeof buf, "shared-%d", i);
    j->indices[i] = intern(j->t, buf);
  }
  return NULL;
}

/* Everything a table does on its own, whatever its kind. */
static int table_tests(int kind) {
  ddog_prof_StringTable *t = NULL;
  CHECK(make(kind, &t));

  /* Argument checking: nothing here may crash or change anything. */
  ddog_prof_StringTable *bad = (void *)1;
  EXPECT(make(kind, NULL), DDOG_PROF_STATUS_INVALID_INPUT);
  ddog_prof_StringIndex index;
  EXPECT(ddog_prof_StringTable_intern(NULL, S("x"), &index), DDOG_PROF_STATUS_INVALID_INPUT);
  EXPECT(ddog_prof_StringTable_intern(t, NULL, 3, &index), DDOG_PROF_STATUS_INVALID_INPUT);
  EXPECT(ddog_prof_StringTable_intern(t, (const uint8_t *)"\xff\xfe", 2, &index), DDOG_PROF_STATUS_INVALID_INPUT);
  EXPECT(ddog_prof_StringTable_intern(t, S("x"), NULL), DDOG_PROF_STATUS_INVALID_INPUT);
  EXPECT(ddog_prof_StringTable_clone(NULL, &bad), DDOG_PROF_STATUS_INVALID_INPUT);
  assert(bad == NULL);
  ddog_prof_StringTable_drop(NULL);

  /* Index 0 is the empty string, interning dedups, and resolve round-trips. */
  assert(intern(t, "") == 0);
  ddog_prof_StringIndex a = intern(t, "wall-time"), b = intern(t, "nanoseconds");
  assert(a != b && a == intern(t, "wall-time"));
  const uint8_t *ptr; size_t len;
  CHECK(ddog_prof_StringTable_resolve(t, a, &ptr, &len));
  assert(len == 9 && memcmp(ptr, "wall-time", 9) == 0);
  const uint8_t *missing_ptr = (const uint8_t *)1; size_t missing_len = 1;
  EXPECT(ddog_prof_StringTable_resolve(t, 123456, &missing_ptr, &missing_len), DDOG_PROF_STATUS_NOT_FOUND);
  assert(missing_ptr == NULL && missing_len == 0); /* a failure leaves the empty slice */
  /* A pointer from resolve stays valid while the table grows. */
  char buf[32];
  for (int i = 0; i < 2000; i++) { snprintf(buf, sizeof buf, "grow-%d", i); intern(t, buf); }
  assert(memcmp(ptr, "wall-time", 9) == 0);

  /* Cloning works for the shared kinds and fails for the local one. */
  ddog_prof_StringTable *clone = (void *)1;
  if (kind == LOCAL) {
    EXPECT(ddog_prof_StringTable_clone(t, &clone), DDOG_PROF_STATUS_UNSUPPORTED);
    assert(clone == NULL);
  } else {
    CHECK(ddog_prof_StringTable_clone(t, &clone));
    assert(intern(clone, "wall-time") == a);

    /* Two threads intern through their own handles and agree. */
    ddog_prof_StringTable *ca = NULL, *cb = NULL;
    CHECK(ddog_prof_StringTable_clone(t, &ca));
    CHECK(ddog_prof_StringTable_clone(t, &cb));
    struct intern_job ja = { ca, {0} }, jb = { cb, {0} };
    pthread_t ta, tb;
    pthread_create(&ta, NULL, intern_thread, &ja);
    pthread_create(&tb, NULL, intern_thread, &jb);
    pthread_join(ta, NULL); pthread_join(tb, NULL);
    assert(memcmp(ja.indices, jb.indices, sizeof ja.indices) == 0);
    ddog_prof_StringTable_drop(ca);
    ddog_prof_StringTable_drop(cb);
    ddog_prof_StringTable_drop(clone);
  }
  ddog_prof_StringTable_drop(t);
  return 0;
}

/* After a fork: a forkable table is shared with the child, a threaded one is copied. */
static int fork_test(int kind) {
  ddog_prof_StringTable *t = NULL;
  CHECK(make(kind, &t));
  intern(t, "before-fork");
  int forkable = kind == FORKABLE;
  if (forkable) CHECK(ddog_prof_StringTable_prepare_fork(t));
  pid_t pid = fork();
  assert(pid >= 0);
  if (forkable) {
    if (pid == 0) ddog_prof_StringTable_after_fork_child(t);
    else CHECK(ddog_prof_StringTable_after_fork_parent(t));
  }
  if (pid == 0) {
    ddog_prof_StringIndex index_a, index_b;
    int ok = ddog_prof_StringTable_intern(t, S("child-a"), &index_a) == OK
          && ddog_prof_StringTable_intern(t, S("child-b"), &index_b) == OK && index_b < 250;
    _exit(ok ? (int)index_b : 255);
  }
  int status = 0;
  assert(waitpid(pid, &status, 0) == pid);
  assert(WIFEXITED(status) && WEXITSTATUS(status) != 255);
  ddog_prof_StringIndex child_b = (ddog_prof_StringIndex)WEXITSTATUS(status);
  ddog_prof_StringIndex parent_x = intern(t, "parent-x");
  if (forkable) {
    assert(parent_x == child_b + 1);          /* the child's inserts are visible here */
    assert(intern(t, "child-b") == child_b);  /* and dedup across processes */
  } else {
    assert(parent_x == child_b - 1);          /* the child worked on a copy */
  }
  ddog_prof_StringTable_drop(t);
  return 0;
}

/* Table constructors of the same sharing as the string table's kind. */
static ddog_prof_Status make_functions(int kind, ddog_prof_FunctionTable **out) {
  switch (kind) {
    case FORKABLE: return ddog_prof_FunctionTable_new_forkable(2, "/tmp", out);
    case THREADED: return ddog_prof_FunctionTable_new_threaded(2, out);
    default:       return ddog_prof_FunctionTable_new_local(out);
  }
}
static ddog_prof_Status make_mappings(int kind, ddog_prof_MappingTable **out) {
  switch (kind) {
    case FORKABLE: return ddog_prof_MappingTable_new_forkable(2, "/tmp", out);
    case THREADED: return ddog_prof_MappingTable_new_threaded(2, out);
    default:       return ddog_prof_MappingTable_new_local(out);
  }
}
static ddog_prof_Status make_locations(int kind, ddog_prof_LocationTable **out) {
  switch (kind) {
    case FORKABLE: return ddog_prof_LocationTable_new_forkable(2, "/tmp", out);
    case THREADED: return ddog_prof_LocationTable_new_threaded(2, out);
    default:       return ddog_prof_LocationTable_new_local(out);
  }
}
static ddog_prof_Status make_stacks(int kind, ddog_prof_StackTable **out) {
  switch (kind) {
    case FORKABLE: return ddog_prof_StackTable_new_forkable(2, 1 << 20, "/tmp", out);
    case THREADED: return ddog_prof_StackTable_new_threaded(2, 1 << 20, out);
    default:       return ddog_prof_StackTable_new_local(out);
  }
}

static ddog_prof_StackIndex intern_stack(const ddog_prof_StackTable *stacks,
                                         const ddog_prof_LocationTable *locations,
                                         const ddog_prof_LocationIndex *indices, size_t len) {
  ddog_prof_StackIndex index = 0xFFFFFFFF;
  assert(ddog_prof_StackTable_intern(stacks, locations, indices, len, &index) == OK);
  assert(index != 0xFFFFFFFF);
  return index;
}

/* Functions, mappings, locations and stacks, checked against the tables they point into. */
static int stack_tests(int kind) {
  ddog_prof_StringTable *strings = NULL;
  ddog_prof_FunctionTable *functions = NULL;
  ddog_prof_MappingTable *mappings = NULL;
  ddog_prof_LocationTable *locations = NULL;
  ddog_prof_StackTable *stacks = NULL;
  CHECK(make(kind, &strings));
  CHECK(make_functions(kind, &functions));
  CHECK(make_mappings(kind, &mappings));
  CHECK(make_locations(kind, &locations));
  CHECK(make_stacks(kind, &stacks));
  ddog_prof_StringIndex a = intern(strings, "wall-time");
  ddog_prof_StringIndex fname = intern(strings, "handle_request");

  ddog_prof_Function fn = { fname, 0, 0 };
  ddog_prof_FunctionIndex f1 = 0, f2 = 0;
  CHECK(ddog_prof_FunctionTable_intern(functions, &fn, &f1));
  fn.name = a;
  CHECK(ddog_prof_FunctionTable_intern(functions, &fn, &f2));
  assert(f1 != f2);

  ddog_prof_Mapping mapping = { 0x1000, 0x9000, 0, intern(strings, "app.rb"), 0 };
  ddog_prof_MappingIndex app = 0;
  CHECK(ddog_prof_MappingTable_intern(mappings, &mapping, &app));
  assert(app == 1);

  /* The three ways a stack arrives agree: pairs (PHP), location indices (dial9), cached index (Ruby). */
  ddog_prof_Line pairs[2] = { { f1, 10 }, { f2, 20 } };
  ddog_prof_StackIndex via_pairs = 0xFFFFFFFF;
  CHECK(ddog_prof_StackTable_intern_function_lines(stacks, locations, functions, pairs, 2, &via_pairs));
  /* Fields: mapping, function, address, line, column. */
  ddog_prof_Location l1 = { 0, f1, 0, 10, 0 }, l2 = { 0, f2, 0, 20, 0 };
  ddog_prof_LocationIndex i1 = 0, i2 = 0;
  CHECK(ddog_prof_LocationTable_intern(locations, functions, mappings, &l1, &i1));
  CHECK(ddog_prof_LocationTable_intern(locations, functions, mappings, &l2, &i2));
  ddog_prof_LocationIndex two[2] = { i1, i2 };
  ddog_prof_StackIndex stack = intern_stack(stacks, locations, two, 2);
  assert(stack == via_pairs);
  /* A location in a mapping, at an address: inlined code is one location per call. */
  ddog_prof_Location in_app = { app, f1, 0xabc, 11, 0 };
  ddog_prof_LocationIndex i3 = 0;
  CHECK(ddog_prof_LocationTable_intern(locations, functions, mappings, &in_app, &i3));
  assert(i3 != i1 && i3 != i2);
  /* A stack naming a location the table never handed out is rejected. */
  ddog_prof_LocationIndex unknown[2] = { i1, 999 };
  ddog_prof_StackIndex rejected = 0xFFFFFFFF;
  EXPECT(ddog_prof_StackTable_intern(stacks, locations, unknown, 2, &rejected), DDOG_PROF_STATUS_NOT_FOUND);
  assert(rejected == 0); /* a failed intern leaves index 0 */
  /* So is a location naming a function or mapping the tables never handed out. */
  ddog_prof_Location bad_fn = { 0, 999, 0, 1, 0 }, bad_map = { 999, f1, 0, 1, 0 };
  ddog_prof_LocationIndex bad = 0xFFFFFFFF;
  EXPECT(ddog_prof_LocationTable_intern(locations, functions, mappings, &bad_fn, &bad), DDOG_PROF_STATUS_NOT_FOUND);
  EXPECT(ddog_prof_LocationTable_intern(locations, functions, mappings, &bad_map, &bad), DDOG_PROF_STATUS_NOT_FOUND);
  assert(bad == 0);

  ddog_prof_StringTable_drop(strings);
  ddog_prof_FunctionTable_drop(functions);
  ddog_prof_MappingTable_drop(mappings);
  ddog_prof_LocationTable_drop(locations);
  ddog_prof_StackTable_drop(stacks);
  return 0;
}

int main(void) {
  for (int kind = 0; kind < KINDS; kind++) {
    if (table_tests(kind)) return 1;
    if (kind != LOCAL && fork_test(kind)) return 1;
    if (stack_tests(kind)) return 1;
    printf("ok %s\n", kind_name[kind]);
  }
  /* Constructor checks. */
  ddog_prof_StringTable *t = (void *)1;
  EXPECT(ddog_prof_StringTable_new_forkable(2, 1 << 20, NULL, &t), DDOG_PROF_STATUS_INVALID_INPUT);
  assert(t == NULL);
  EXPECT(ddog_prof_StringTable_new_threaded(0, 1 << 20, &t), DDOG_PROF_STATUS_INVALID_INPUT);
  EXPECT(ddog_prof_StringTable_new_threaded(2, 0, &t), DDOG_PROF_STATUS_INVALID_INPUT);
  puts("ok");
  return 0;
}

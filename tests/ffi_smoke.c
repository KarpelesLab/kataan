/*
 * ffi_smoke.c — C-ABI smoke test for the Kataan engine.
 *
 * Built and run by CI (see .github/workflows/ci.yml). Exercises the C surface:
 * the version accessor, the in/out length-convention copy, the one-shot entry
 * points (kt_eval, kt_compile, ...), and the context API (kt_ctx / kt_value):
 * host-function registration, callbacks re-entering JS, throwing, handle
 * scopes, persistent refs, a host constructor with native state + finalizer,
 * and a deferred promise settled after the script returned.
 *
 *   cargo rustc --lib --release --features ffi --crate-type staticlib
 *   cc tests/ffi_smoke.c -I include target/release/libkataan.a \
 *      -lpthread -ldl -lm -o ffi_smoke && ./ffi_smoke
 */
#include "kataan.h"

#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <pthread.h>

#define CHECK(cond, ...)                                   \
    do {                                                   \
        if (!(cond)) {                                     \
            fprintf(stderr, "FAIL (line %d): ", __LINE__); \
            fprintf(stderr, __VA_ARGS__);                  \
            fprintf(stderr, "\n");                         \
            exit(1);                                       \
        }                                                  \
    } while (0)

/* ---- context-API helpers & callbacks ------------------------------------ */

/* Evaluate `src` in `ctx` and render the completion value into `out`. */
static int eval_str(kt_ctx *ctx, const char *src, char *out, size_t cap) {
    kt_handle_scope scope;
    kt_open_handle_scope(ctx, &scope);
    kt_value v = NULL;
    int rc = kt_eval_in(ctx, src, strlen(src), &v);
    out[0] = '\0';
    if (rc == KT_OK) {
        size_t len = cap - 1;
        rc = kt_get_utf8(ctx, v, out, &len);
        out[rc == KT_OK ? len : 0] = '\0';
    }
    kt_close_handle_scope(ctx, scope);
    return rc;
}

static void expect_eval(kt_ctx *ctx, const char *src, const char *want) {
    char out[256];
    int rc = eval_str(ctx, src, out, sizeof(out));
    CHECK(rc == KT_OK, "eval of `%s` returned %d", src, rc);
    CHECK(strcmp(out, want) == 0, "eval of `%s` = '%s', want '%s'", src, out, want);
    printf("  %s  =>  %s\n", src, out);
}

/* Copy a value's string form into buf (NUL-terminated). */
static const char *utf8(kt_ctx *ctx, kt_value v, char *buf, size_t cap) {
    size_t len = cap - 1;
    int rc = kt_get_utf8(ctx, v, buf, &len);
    buf[rc == KT_OK ? len : 0] = '\0';
    return buf;
}

/* add(...nums): sums its arguments (coercing), counting calls in *userdata. */
static kt_value cb_add(kt_ctx *ctx, kt_value this_, int argc, const kt_value *argv,
                       void *userdata) {
    (void)this_;
    ++*(int *)userdata;
    double sum = 0;
    for (int i = 0; i < argc; i++) {
        double n;
        if (kt_to_number(ctx, argv[i], &n) != KT_OK) return NULL; /* rethrows */
        sum += n;
    }
    return kt_new_number(ctx, sum);
}

/* twice(f, x): f(f(x)) - re-enters JS; a throw from f propagates. */
static kt_value cb_twice(kt_ctx *ctx, kt_value this_, int argc, const kt_value *argv,
                         void *userdata) {
    (void)this_;
    (void)userdata;
    if (argc < 2 || !kt_is_function(ctx, argv[0])) {
        kt_throw_type_error(ctx, "twice expects (function, value)");
        return NULL;
    }
    kt_value r;
    if (kt_call(ctx, argv[0], NULL, 1, &argv[1], &r) != KT_OK) return NULL;
    if (kt_call(ctx, argv[0], NULL, 1, &r, &r) != KT_OK) return NULL;
    return r;
}

/* fail(): throws a RangeError built in C. */
static kt_value cb_fail(kt_ctx *ctx, kt_value this_, int argc, const kt_value *argv,
                        void *userdata) {
    (void)this_;
    (void)argc;
    (void)argv;
    (void)userdata;
    kt_throw(ctx, kt_new_range_error(ctx, "boom from C"));
    return NULL;
}

/* point(x, y): builds {x, y, sum: x + y} via the property API. */
static kt_value cb_point(kt_ctx *ctx, kt_value this_, int argc, const kt_value *argv,
                         void *userdata) {
    (void)this_;
    (void)userdata;
    kt_value o = kt_new_object(ctx);
    double x = 0, y = 0;
    if (argc > 0) kt_to_number(ctx, argv[0], &x);
    if (argc > 1) kt_to_number(ctx, argv[1], &y);
    kt_set_property(ctx, o, "x", kt_new_number(ctx, x));
    kt_set_property(ctx, o, "y", kt_new_number(ctx, y));
    kt_set_property(ctx, o, "sum", kt_new_number(ctx, x + y));
    return o;
}

/* Counter: a host constructor whose instances carry a malloc'd C struct. */
struct counter {
    int n;
};
static int finalized = 0;

static void counter_finalize(void *data, void *hint) {
    ++*(int *)hint;
    free(data);
}

static kt_value cb_counter_ctor(kt_ctx *ctx, kt_value this_, int argc,
                                const kt_value *argv, void *userdata) {
    (void)userdata;
    struct counter *c = malloc(sizeof *c);
    double start = 0;
    if (argc > 0) kt_to_number(ctx, argv[0], &start);
    c->n = (int)start;
    if (kt_wrap(ctx, this_, c, counter_finalize, &finalized) != KT_OK) {
        free(c);
        kt_throw_error(ctx, "wrap failed");
    }
    return NULL; /* the constructed `this` */
}

static kt_value cb_counter_inc(kt_ctx *ctx, kt_value this_, int argc,
                               const kt_value *argv, void *userdata) {
    (void)argc;
    (void)argv;
    (void)userdata;
    void *data = NULL;
    if (kt_unwrap(ctx, this_, &data) != KT_OK) {
        kt_throw_type_error(ctx, "not a Counter");
        return NULL;
    }
    return kt_new_number(ctx, ++((struct counter *)data)->n);
}

/* later(): returns a promise the host settles after the script returned. */
static kt_deferred pending_deferred = NULL;

static kt_value cb_later(kt_ctx *ctx, kt_value this_, int argc, const kt_value *argv,
                         void *userdata) {
    (void)this_;
    (void)argc;
    (void)argv;
    (void)userdata;
    kt_value promise;
    if (kt_new_deferred(ctx, &pending_deferred, &promise) != KT_OK) return NULL;
    return promise;
}

/* pump(f, n): calls f(i) for i < n from C, one handle scope per iteration,
 * while holding an object across the whole loop. Every 1000th iteration it
 * also wraps a throwaway object whose finalizer counts into `pump_finalized`,
 * so the callback can see whether the collector ran while it was looping.
 * Returns "<finalized-during-loop>,<bad results>,<held intact>". */
static int pump_finalized = 0;

static long max_rss_kib(void) {
    struct rusage ru;
    getrusage(RUSAGE_SELF, &ru);
#ifdef __APPLE__
    return ru.ru_maxrss / 1024; /* bytes there */
#else
    return ru.ru_maxrss;
#endif
}

static kt_value cb_pump(kt_ctx *ctx, kt_value this_, int argc, const kt_value *argv,
                        void *userdata) {
    (void)this_;
    (void)userdata;
    double n = 0;
    if (argc < 2 || kt_to_number(ctx, argv[1], &n) != KT_OK) return NULL;
    kt_value held = kt_new_object(ctx);
    kt_set_property(ctx, held, "tag", kt_new_string_utf8(ctx, "held", 4));
    int bad = 0;
    for (long i = 0; i < (long)n; i++) {
        kt_handle_scope scope;
        if (kt_open_handle_scope(ctx, &scope) != KT_OK) return NULL;
        kt_value arg = kt_new_number(ctx, (double)i);
        kt_value r, ri;
        double got = -1;
        if (kt_call(ctx, argv[0], NULL, 1, &arg, &r) != KT_OK) return NULL;
        if (kt_get_property(ctx, r, "i", &ri) != KT_OK || kt_get_number(ctx, ri, &got) != KT_OK ||
            got != (double)i)
            bad++;
        if (i % 1000 == 0) {
            int *token = malloc(sizeof *token);
            if (kt_wrap(ctx, kt_new_object(ctx), token, counter_finalize, &pump_finalized) !=
                KT_OK)
                free(token);
        }
        kt_close_handle_scope(ctx, scope);
    }
    char tag[16];
    kt_value tagv;
    int intact = kt_get_property(ctx, held, "tag", &tagv) == KT_OK &&
                 strcmp(utf8(ctx, tagv, tag, sizeof tag), "held") == 0;
    char out[64];
    int len = snprintf(out, sizeof out, "%d,%d,%d", pump_finalized, bad, intact);
    return kt_new_string_utf8(ctx, out, (size_t)len);
}

/* A C callback looping 1e5 kt_call into a JS allocator collects while it runs:
 * finalizers of its own garbage fire before it returns, and the peak RSS stays
 * far below what 1e5 live ~2 KiB results would need (~200 MiB). */
static void gc_in_callback_checks(void) {
    kt_ctx *ctx = kt_ctx_new();
    CHECK(ctx != NULL, "kt_ctx_new returned NULL");
    CHECK(kt_register_function(ctx, "pump", cb_pump, NULL) == KT_OK, "register pump");
    long before = max_rss_kib();
    char out[64];
    const char *src =
        "function alloc(i) { return { i: i, pad: new Array(256).fill(i) }; }\n"
        "pump(alloc, 100000)";
    CHECK(eval_str(ctx, src, out, sizeof out) == KT_OK, "pump eval failed");
    long grew = max_rss_kib() - before;
    int fin = -1, bad = -1, intact = -1;
    CHECK(sscanf(out, "%d,%d,%d", &fin, &bad, &intact) == 3, "pump result '%s'", out);
    CHECK(bad == 0 && intact == 1, "pump results wrong: %s", out);
    CHECK(fin > 0, "no collection while the callback looped (%s)", out);
    CHECK(grew < 96 * 1024, "peak RSS grew %ld KiB looping 1e5 kt_call (unbounded?)", grew);
    printf("  pump: 1e5 kt_call from a callback, %d finalized mid-loop, peak RSS +%ld KiB\n",
           fin, grew);
    kt_ctx_free(ctx);
}

/* xorAll(bufferSource): XOR of the bytes it exposes, read in place. */
static kt_value cb_xor_all(kt_ctx *ctx, kt_value this_, int argc, const kt_value *argv,
                           void *userdata) {
    (void)this_;
    (void)userdata;
    void *data = NULL;
    size_t len = 0;
    if (argc < 1 || kt_get_buffer_info(ctx, argv[0], &data, &len, NULL, NULL) != KT_OK) {
        kt_throw_type_error(ctx, "xorAll: not a BufferSource");
        return NULL;
    }
    unsigned x = 0;
    for (size_t i = 0; i < len; i++) x ^= ((const unsigned char *)data)[i];
    return kt_new_number(ctx, x);
}

static void context_api_checks(void) {
    char buf[64];
    double d = 0;
    printf("context API (KT_ABI_VERSION %u):\n", KT_ABI_VERSION);
    CHECK(kt_abi_version() == KT_ABI_VERSION, "ABI version %u != header %u",
          kt_abi_version(), KT_ABI_VERSION);

    kt_ctx *ctx = kt_ctx_new();
    CHECK(ctx != NULL, "kt_ctx_new returned NULL");

    /* Registration + userdata + argument marshaling. */
    int add_calls = 0;
    CHECK(kt_register_function(ctx, "add", cb_add, &add_calls) == KT_OK, "register add");
    CHECK(kt_register_function(ctx, "twice", cb_twice, NULL) == KT_OK, "register twice");
    CHECK(kt_register_function(ctx, "fail", cb_fail, NULL) == KT_OK, "register fail");
    CHECK(kt_register_function(ctx, "point", cb_point, NULL) == KT_OK, "register point");
    CHECK(kt_register_function(ctx, "later", cb_later, NULL) == KT_OK, "register later");
    CHECK(kt_register_function(ctx, "nope", NULL, NULL) == KT_NULL_POINTER,
          "NULL callback not rejected");
    expect_eval(ctx, "add(1, 2, '39')", "42");
    expect_eval(ctx, "typeof add + ':' + add.name", "function:add");
    CHECK(add_calls == 1, "userdata saw %d calls, want 1", add_calls);
    expect_eval(ctx, "JSON.stringify(point(3, 4))", "{\"x\":3,\"y\":4,\"sum\":7}");

    /* A callback calling back into JS (and a host fn calling another). */
    expect_eval(ctx, "twice(v => v * 3, 2)", "18");
    expect_eval(ctx, "twice(v => add(v, v), 5)", "20");

    /* Throwing: from C into JS, and from JS through a C frame back to JS. */
    expect_eval(ctx, "try { fail() } catch (e) { e.name + ': ' + e.message }",
                "RangeError: boom from C");
    expect_eval(ctx,
                "try { twice(() => { throw new Error('inner') }, 1) } catch (e) { e.message }",
                "inner");
    expect_eval(ctx, "try { twice(1) } catch (e) { e instanceof TypeError }", "true");

    /* An uncaught throw at top level leaves a pending exception... */
    kt_value v = NULL;
    const char *bad = "fail()";
    CHECK(kt_eval_in(ctx, bad, strlen(bad), &v) == KT_PENDING_EXCEPTION, "uncaught throw");
    CHECK(kt_is_exception_pending(ctx), "exception not pending");
    /* ...which refuses further JS until cleared. */
    CHECK(kt_eval_in(ctx, "1", 1, &v) == KT_PENDING_EXCEPTION, "ran JS with exception pending");
    kt_value exc, msg;
    CHECK(kt_get_and_clear_exception(ctx, &exc) == KT_OK, "clear exception");
    CHECK(!kt_is_exception_pending(ctx), "exception still pending");
    CHECK(kt_get_property(ctx, exc, "message", &msg) == KT_OK, "read message");
    CHECK(strcmp(utf8(ctx, msg, buf, sizeof buf), "boom from C") == 0, "message '%s'", buf);
    printf("  uncaught fail() -> pending exception: %s\n", buf);
    const char *syntax = "let = ;";
    CHECK(kt_eval_in(ctx, syntax, strlen(syntax), NULL) == KT_PENDING_EXCEPTION,
          "syntax error not reported");
    kt_get_and_clear_exception(ctx, &exc);

    /* Calling a JS function from top-level C. */
    kt_value global = kt_global(ctx), mathobj, maxfn, r;
    CHECK(kt_get_property(ctx, global, "Math", &mathobj) == KT_OK, "get Math");
    CHECK(kt_get_property(ctx, mathobj, "max", &maxfn) == KT_OK, "get Math.max");
    kt_value args[3] = {kt_new_number(ctx, 4), kt_new_number(ctx, 9), kt_new_number(ctx, 2)};
    CHECK(kt_call(ctx, maxfn, mathobj, 3, args, &r) == KT_OK, "call Math.max");
    CHECK(kt_get_number(ctx, r, &d) == KT_OK && d == 9, "Math.max = %g", d);
    CHECK(kt_typeof(ctx, r) == KT_TYPE_NUMBER && kt_typeof(ctx, maxfn) == KT_TYPE_FUNCTION &&
              kt_typeof(ctx, kt_null(ctx)) == KT_TYPE_NULL,
          "kt_typeof");

    /* Arrays. */
    kt_value arr = kt_new_array(ctx);
    for (uint32_t i = 0; i < 5; i++) kt_set_element(ctx, arr, i, kt_new_number(ctx, i * i));
    uint32_t alen = 0;
    CHECK(kt_array_length(ctx, arr, &alen) == KT_OK && alen == 5, "array length %u", alen);
    kt_set_property(ctx, global, "squares", arr);
    expect_eval(ctx, "squares.join('-')", "0-1-4-9-16");

    /* Handle scopes: values created inside are released on close. */
    size_t before = kt_handle_count(ctx);
    kt_handle_scope scope;
    CHECK(kt_open_handle_scope(ctx, &scope) == KT_OK, "open scope");
    for (int i = 0; i < 1000; i++) kt_new_object(ctx);
    CHECK(kt_handle_count(ctx) == before + 1000, "scope did not hold values");
    kt_value keep = kt_new_string_utf8(ctx, "escaped", 7), escaped;
    CHECK(kt_close_handle_scope_escape(ctx, scope, keep, &escaped) == KT_OK, "escape");
    CHECK(kt_handle_count(ctx) == before + 1, "scope leaked: %zu vs %zu",
          kt_handle_count(ctx), before + 1);
    CHECK(strcmp(utf8(ctx, escaped, buf, sizeof buf), "escaped") == 0, "escaped '%s'", buf);
    CHECK(kt_close_handle_scope(ctx, scope) == KT_INVALID_HANDLE, "double close accepted");
    CHECK(kt_get_number(ctx, (kt_value)(uintptr_t)999999, &d) == KT_INVALID_HANDLE,
          "bogus handle accepted");
    printf("  handle scope: 1000 values released, 1 escaped\n");

    /* Persistent refs outlive scopes; the object survives a GC-heavy script. */
    kt_ref ref;
    CHECK(kt_open_handle_scope(ctx, &scope) == KT_OK, "open scope");
    kt_value pinned = kt_new_object(ctx);
    kt_set_property(ctx, pinned, "tag", kt_new_string_utf8(ctx, "kept", 4));
    CHECK(kt_ref_new(ctx, pinned, &ref) == KT_OK, "ref new");
    kt_close_handle_scope(ctx, scope);
    expect_eval(ctx,
                "var junk = []; for (var i = 0; i < 20000; i++) junk.push({i}); junk = null; "
                "'churned'",
                "churned");
    kt_value back, tag;
    CHECK(kt_ref_get(ctx, ref, &back) == KT_OK, "ref get");
    CHECK(kt_get_property(ctx, back, "tag", &tag) == KT_OK, "ref tag");
    CHECK(strcmp(utf8(ctx, tag, buf, sizeof buf), "kept") == 0, "ref value '%s'", buf);
    CHECK(kt_ref_delete(ctx, ref) == KT_OK, "ref delete");
    CHECK(kt_ref_delete(ctx, ref) == KT_INVALID_HANDLE, "double ref delete accepted");

    /* A host constructor with native state and a finalizer. */
    CHECK(kt_register_constructor(ctx, "Counter", cb_counter_ctor, NULL) == KT_OK,
          "register Counter");
    kt_value ctor, proto, inc;
    CHECK(kt_get_property(ctx, global, "Counter", &ctor) == KT_OK, "get Counter");
    CHECK(kt_get_property(ctx, ctor, "prototype", &proto) == KT_OK, "get prototype");
    CHECK(kt_new_function(ctx, "inc", 0, cb_counter_inc, NULL, &inc) == KT_OK, "new inc");
    CHECK(kt_set_property(ctx, proto, "inc", inc) == KT_OK, "set inc");
    expect_eval(ctx,
                "var c = new Counter(10); c.inc(); c.inc(); [c instanceof Counter, c.inc()].join()",
                "true,13");
    expect_eval(ctx, "var c2 = new Counter(); c2.inc() + c.inc()", "15");
    expect_eval(ctx, "try { Counter.prototype.inc.call({}) } catch (e) { e.message }",
                "not a Counter");
    kt_value made, carg = kt_new_number(ctx, 100), incd;
    CHECK(kt_construct(ctx, ctor, 1, &carg, &made) == KT_OK, "kt_construct");
    CHECK(kt_call(ctx, inc, made, 0, NULL, &incd) == KT_OK &&
              kt_get_number(ctx, incd, &d) == KT_OK && d == 101,
          "inc on C-constructed instance = %g", d);

    /* A deferred promise, settled by the host after the script returned. */
    expect_eval(ctx, "var got = 'pending'; later().then(v => { got = 'got:' + v }); got",
                "pending");
    CHECK(pending_deferred != NULL, "later() produced no deferred");
    expect_eval(ctx, "got", "pending");
    CHECK(kt_resolve_deferred(ctx, pending_deferred, kt_new_number(ctx, 42)) == KT_OK, "resolve");
    expect_eval(ctx, "got", "got:42");
    CHECK(kt_resolve_deferred(ctx, pending_deferred, kt_new_number(ctx, 7)) == KT_INVALID_HANDLE,
          "double settle accepted");
    expect_eval(ctx, "later().catch(e => { got = 'caught:' + e.message }); got", "got:42");
    CHECK(kt_reject_deferred(ctx, pending_deferred, kt_new_error(ctx, "io failed")) == KT_OK,
          "reject");
    expect_eval(ctx, "got", "caught:io failed");

    /* Binary data: bytes cross without per-element traffic. */
    CHECK(kt_register_function(ctx, "xorAll", cb_xor_all, NULL) == KT_OK, "register xorAll");
    const unsigned char raw[5] = {1, 2, 4, 8, 16};
    kt_value ab = kt_new_arraybuffer(ctx, raw, sizeof raw);
    kt_value u8 = kt_new_uint8array(ctx, raw, sizeof raw);
    CHECK(ab != NULL && u8 != NULL, "kt_new_arraybuffer / kt_new_uint8array");
    CHECK(kt_set_property(ctx, global, "rawAb", ab) == KT_OK, "bind rawAb");
    CHECK(kt_set_property(ctx, global, "rawU8", u8) == KT_OK, "bind rawU8");
    expect_eval(ctx, "[rawAb instanceof ArrayBuffer, rawU8 instanceof Uint8Array, rawU8.join()].join()",
                "true,true,1,2,4,8,16");
    expect_eval(ctx, "xorAll(rawAb) + ',' + xorAll(new DataView(rawAb, 1, 2)) + ',' + "
                "xorAll(rawU8.subarray(3))", "31,6,24");
    expect_eval(ctx, "try { xorAll([1]) } catch (e) { e.name }", "TypeError");
    void *bdata = NULL;
    size_t blen = 0;
    int bkind = -1;
    bool bw = false;
    CHECK(kt_get_buffer_info(ctx, u8, &bdata, &blen, &bkind, &bw) == KT_OK && blen == 5 &&
              bkind == KT_BUFFER_TYPEDARRAY && bw,
          "kt_get_buffer_info");
    ((unsigned char *)bdata)[0] = 99; /* written in place, seen by JS */
    expect_eval(ctx, "rawU8[0]", "99");
    unsigned char copied[8];
    size_t backlen = 0;
    CHECK(kt_copy_buffer_data(ctx, ab, copied, &backlen) == KT_BUFFER_TOO_SMALL && backlen == 5,
          "size query");
    CHECK(kt_copy_buffer_data(ctx, ab, copied, &backlen) == KT_OK && memcmp(copied, raw, 5) == 0,
          "kt_copy_buffer_data");
    CHECK(kt_get_buffer_info(ctx, kt_new_object(ctx), NULL, NULL, NULL, NULL) == KT_INVALID_INPUT,
          "non-BufferSource accepted");
    printf("  binary data ok\n");

    /* Registered host functions do not stop the collector: wrapped instances
     * that become unreachable are finalized by a collection while the context
     * is alive, and reachable ones (globals, kt_values) are left alone. (The
     * instances are made inside a function: a dead temporary still in a
     * running frame's registers may keep the last one alive.) */
    CHECK(finalized == 0, "finalized early (%d)", finalized);
    expect_eval(ctx,
                "(function () { for (var i = 0; i < 40; i++) new Counter(i).inc(); })(); "
                "for (var i = 0; i < 400000; i++) { var t = { i: i }; } "
                "[c.inc(), c2.inc()].join()",
                "15,2");
    CHECK(finalized == 40, "collection ran %d finalizers, want 40", finalized);
    printf("  collection ran %d Counter finalizers before kt_ctx_free\n", finalized);
    CHECK(kt_call(ctx, inc, made, 0, NULL, &incd) == KT_OK &&
              kt_get_number(ctx, incd, &d) == KT_OK && d == 102,
          "inc on a kt_value-held instance after collection = %g", d);
    expect_eval(ctx, "c2 = null; /* old now: grow the heap so a full collection runs */ "
                "var big = []; for (var i = 0; i < 300000; i++) big.push({ i: i }); big = null; "
                "for (var i = 0; i < 400000; i++) { var t = { i: i }; } c.inc()",
                "16");
    CHECK(finalized == 41, "dropped global not finalized (%d)", finalized);

    /* Freeing the context runs the finalizers of the wrapped instances left. */
    kt_ctx_free(ctx);
    CHECK(finalized == 43, "finalizers ran %d times, want 43", finalized);
    printf("  kt_ctx_free ran %d more Counter finalizers\n", finalized - 41);
}

/* ---- declared native stack -------------------------------------------- */

/* On a thread with a small stack, kt_set_thread_stack_size makes deep input a
 * catchable error instead of a stack overflow (the engine otherwise assumes
 * 2 MiB, more than this thread has). */
#define SMALL_STACK (512u * 1024u)

static void *small_stack_thread(void *arg) {
    int *rc = arg;
    kt_set_thread_stack_size(SMALL_STACK);
    enum { DEPTH = 20000 };
    char *src = malloc(2 * DEPTH + 1);
    if (!src) {
        *rc = -1;
        return NULL;
    }
    memset(src, '[', DEPTH);
    memset(src + DEPTH, ']', DEPTH);
    src[2 * DEPTH] = '\0';
    char out[256];
    size_t out_len = sizeof(out) - 1;
    *rc = kt_eval(src, 2 * DEPTH, out, &out_len);
    free(src);
    return NULL;
}

static void stack_declaration_checks(void) {
    pthread_attr_t attr;
    pthread_t t;
    int rc = 1;
    CHECK(pthread_attr_init(&attr) == 0, "pthread_attr_init");
    CHECK(pthread_attr_setstacksize(&attr, SMALL_STACK) == 0, "pthread_attr_setstacksize");
    CHECK(pthread_create(&t, &attr, small_stack_thread, &rc) == 0, "pthread_create");
    pthread_join(t, NULL);
    pthread_attr_destroy(&attr);
    /* A recoverable error (the nesting limit), not a crash and not success. */
    CHECK(rc == KT_INVALID_INPUT, "deep nesting on a declared 512 KiB stack returned %d", rc);
    printf("  deep nesting on a declared 512 KiB stack: a catchable error\n");
}

int main(void) {
    /* First, while the peak RSS is still low enough to measure growth. */
    gc_in_callback_checks();
    stack_declaration_checks();

    /* kt_version() returns a non-empty static C string. */
    const char *v = kt_version();
    if (v == NULL || v[0] == '\0') {
        fprintf(stderr, "FAIL: kt_version returned empty\n");
        return 1;
    }
    printf("kataan version: %s\n", v);

    /* Length query: *len == 0 must report the required size. */
    size_t len = 0;
    int rc = kt_version_copy(NULL, &len);
    if (rc != KT_BUFFER_TOO_SMALL) {
        fprintf(stderr, "FAIL: length query returned %d, want %d\n", rc, KT_BUFFER_TOO_SMALL);
        return 1;
    }
    if (len != strlen(v)) {
        fprintf(stderr, "FAIL: queried length %zu != strlen %zu\n", len, strlen(v));
        return 1;
    }

    /* Copy into an adequately sized buffer. */
    char buf[64];
    size_t cap = sizeof(buf);
    rc = kt_version_copy(buf, &cap);
    if (rc != KT_OK) {
        fprintf(stderr, "FAIL: copy returned %d\n", rc);
        return 1;
    }
    if (cap != strlen(v) || strncmp(buf, v, cap) != 0) {
        fprintf(stderr, "FAIL: copied version mismatch\n");
        return 1;
    }

    /* NULL len pointer must be rejected. */
    if (kt_version_copy(buf, NULL) != KT_NULL_POINTER) {
        fprintf(stderr, "FAIL: NULL len not rejected\n");
        return 1;
    }

    /* kt_eval runs JavaScript and returns the result as a string. */
    const char *src = "const sq = x => x * x; sq(8) + [1,2,3].length";
    char out[128];
    size_t out_len = sizeof(out);
    rc = kt_eval(src, strlen(src), out, &out_len);
    if (rc != KT_OK) {
        fprintf(stderr, "FAIL: kt_eval returned %d\n", rc);
        return 1;
    }
    out[out_len] = '\0';
    if (strcmp(out, "67") != 0) { /* 64 + 3 */
        fprintf(stderr, "FAIL: kt_eval result '%s', want '67'\n", out);
        return 1;
    }
    printf("kt_eval(\"sq(8) + [1,2,3].length\") = %s\n", out);

    /* An uncaught throw is reported as KT_INVALID_INPUT with the message. */
    const char *bad = "null.oops";
    out_len = sizeof(out);
    rc = kt_eval(bad, strlen(bad), out, &out_len);
    if (rc != KT_INVALID_INPUT) {
        fprintf(stderr, "FAIL: throwing script returned %d, want %d\n", rc, KT_INVALID_INPUT);
        return 1;
    }

    /* kt_compile produces a portable bytecode artifact... */
    const char *prog = "function dbl(n) { return n + n; } dbl(33)";
    unsigned char art[512];
    size_t art_len = sizeof(art);
    rc = kt_compile(prog, strlen(prog), (char *)art, &art_len);
    if (rc != KT_OK) {
        fprintf(stderr, "FAIL: kt_compile returned %d\n", rc);
        return 1;
    }
    /* ...which kt_load_bytecode verifies and runs back to the same result. */
    out_len = sizeof(out);
    rc = kt_load_bytecode((const char *)art, art_len, out, &out_len);
    if (rc != KT_OK) {
        fprintf(stderr, "FAIL: kt_load_bytecode returned %d\n", rc);
        return 1;
    }
    out[out_len] = '\0';
    if (strcmp(out, "66") != 0) {
        fprintf(stderr, "FAIL: kt_load_bytecode result '%s', want '66'\n", out);
        return 1;
    }
    printf("kt_compile + kt_load_bytecode(\"dbl(33)\") = %s (%zu-byte artifact)\n", out, art_len);

    /* A corrupt artifact is refused (verifier / decoder), not run. */
    art[art_len - 1] ^= 0xff;
    out_len = sizeof(out);
    rc = kt_load_bytecode((const char *)art, art_len, out, &out_len);
    if (rc != KT_INVALID_INPUT) {
        fprintf(stderr, "FAIL: corrupt artifact returned %d, want %d\n", rc, KT_INVALID_INPUT);
        return 1;
    }

    /* kt_eval_with_buffer: a global ArrayBuffer from owned bytes; JS reads the
     * seeded bytes and mutates one, written back into our region (round-trip). */
    unsigned char region[4] = {1, 2, 3, 4};
    const char *bsrc =
        "const v = new Uint8Array(buffer); const s = v[0]+v[1]+v[2]+v[3]; v[0] = 200; s";
    out_len = sizeof(out);
    rc = kt_eval_with_buffer(bsrc, strlen(bsrc), region, sizeof(region), out, &out_len);
    out[out_len] = '\0';
    if (rc != KT_OK || strcmp(out, "10") != 0 || region[0] != 200) {
        fprintf(stderr, "FAIL: kt_eval_with_buffer rc=%d out='%s' region[0]=%d\n",
                rc, out, region[0]);
        return 1;
    }
    printf("kt_eval_with_buffer: sum=%s, region[0] now %d\n", out, region[0]);

    /* kt_eval_with_external_buffer: zero-copy over our region; the JS write hits
     * our bytes in place (no copy back), observed right after the call. */
    unsigned char ext[8] = {9, 0, 0, 0, 0, 0, 0, 0};
    const char *esrc = "const v = new Uint8Array(buffer); const seen = v[0]; v[5] = 77; seen";
    out_len = sizeof(out);
    rc = kt_eval_with_external_buffer(esrc, strlen(esrc), ext, sizeof(ext), out, &out_len);
    out[out_len] = '\0';
    if (rc != KT_OK || strcmp(out, "9") != 0 || ext[5] != 77) {
        fprintf(stderr, "FAIL: kt_eval_with_external_buffer rc=%d out='%s' ext[5]=%d\n",
                rc, out, ext[5]);
        return 1;
    }
    printf("kt_eval_with_external_buffer: seen=%s, ext[5] now %d (zero-copy)\n", out, ext[5]);

    context_api_checks();

    printf("ffi_smoke: all checks passed\n");
    return 0;
}

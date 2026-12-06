/*
 * embed_host_fn.c — embedding Kataan from C through the context API
 * (ROADMAP.md section 4.0; the C mirror of examples/embed_host_fn.rs).
 *
 *   cargo rustc --lib --release --features ffi --crate-type staticlib
 *   cc examples/embed_host_fn.c -I include target/release/libkataan.a \
 *      -lpthread -ldl -lm -o embed_host_fn && ./embed_host_fn
 *
 * Shows: a global host function, a host class whose instances own a C
 * buffer (freed by a finalizer), and an async host call settled later.
 */
#include "kataan.h"

#include <stdio.h>
#include <stdlib.h>
#include <string.h>

/* print(...args): writes its arguments, space-separated. */
static kt_value print(kt_ctx *ctx, kt_value this_, int argc, const kt_value *argv, void *ud) {
    (void)this_, (void)ud;
    for (int i = 0; i < argc; i++) {
        char buf[256];
        size_t len = sizeof buf;
        if (kt_get_utf8(ctx, argv[i], buf, &len) != KT_OK) return NULL; /* rethrow */
        printf("%s%.*s", i ? " " : "", (int)len, buf);
    }
    printf("\n");
    return NULL;
}

/* new Buffer(n): an object backed by n zeroed C bytes; buf.fill(byte) sums them. */
static void buffer_free(void *data, void *hint) {
    (void)hint;
    printf("[finalizer] freeing a C buffer\n");
    free(data);
}

static kt_value buffer_ctor(kt_ctx *ctx, kt_value this_, int argc, const kt_value *argv, void *ud) {
    (void)ud;
    double n = 0;
    if (argc < 1 || kt_to_number(ctx, argv[0], &n) != KT_OK || n < 0 || n > 4096) {
        if (!kt_is_exception_pending(ctx)) kt_throw_range_error(ctx, "Buffer size must be 0..4096");
        return NULL;
    }
    size_t *mem = calloc(1, sizeof(size_t) + (size_t)n); /* [length][bytes...] */
    mem[0] = (size_t)n;
    kt_wrap(ctx, this_, mem, buffer_free, NULL);
    kt_set_property(ctx, this_, "length", kt_new_number(ctx, n));
    return NULL;
}

static kt_value buffer_fill(kt_ctx *ctx, kt_value this_, int argc, const kt_value *argv, void *ud) {
    (void)ud;
    size_t *mem;
    double byte = 0;
    if (kt_unwrap(ctx, this_, (void **)&mem) != KT_OK) {
        kt_throw_type_error(ctx, "fill called on a non-Buffer");
        return NULL;
    }
    if (argc > 0 && kt_to_number(ctx, argv[0], &byte) != KT_OK) return NULL;
    unsigned char *bytes = (unsigned char *)(mem + 1);
    memset(bytes, (int)byte & 0xff, mem[0]);
    double sum = 0;
    for (size_t i = 0; i < mem[0]; i++) sum += bytes[i];
    return kt_new_number(ctx, sum);
}

/* fetchAnswer(): a promise the host resolves once its "I/O" completes. */
static kt_deferred inflight;

static kt_value fetch_answer(kt_ctx *ctx, kt_value this_, int argc, const kt_value *argv, void *ud) {
    (void)this_, (void)argc, (void)argv, (void)ud;
    kt_value promise;
    if (kt_new_deferred(ctx, &inflight, &promise) != KT_OK) return NULL;
    return promise;
}

int main(void) {
    if (kt_abi_version() != KT_ABI_VERSION) {
        fprintf(stderr, "kataan ABI mismatch\n");
        return 1;
    }
    kt_ctx *ctx = kt_ctx_new();
    kt_register_function(ctx, "print", print, NULL);
    kt_register_function(ctx, "fetchAnswer", fetch_answer, NULL);
    kt_register_constructor(ctx, "Buffer", buffer_ctor, NULL);

    /* Buffer.prototype.fill */
    kt_value ctor, proto, fill;
    kt_get_property(ctx, kt_global(ctx), "Buffer", &ctor);
    kt_get_property(ctx, ctor, "prototype", &proto);
    kt_new_function(ctx, "fill", 1, buffer_fill, NULL, &fill);
    kt_set_property(ctx, proto, "fill", fill);

    const char *script =
        "print('hello from', 'JS');\n"
        "const b = new Buffer(16);\n"
        "print('buffer of', b.length, 'filled with 3 sums to', b.fill(3));\n"
        "try { new Buffer(-1) } catch (e) { print(e.name + ':', e.message) }\n"
        "fetchAnswer().then(v => print('the answer arrived:', v));\n"
        "print('script done; waiting on the host');\n";
    if (kt_eval_in(ctx, script, strlen(script), NULL) != KT_OK) {
        kt_value exc;
        char msg[256];
        size_t len = sizeof msg;
        kt_get_and_clear_exception(ctx, &exc);
        kt_get_utf8(ctx, exc, msg, &len);
        fprintf(stderr, "uncaught: %.*s\n", (int)len, msg);
        return 1;
    }

    /* ...later, the host's I/O completes: settle the promise (reactions run). */
    kt_resolve_deferred(ctx, inflight, kt_new_number(ctx, 42));

    kt_ctx_free(ctx); /* runs the Buffer finalizer */
    return 0;
}

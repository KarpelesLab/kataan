/*
 * kataan.h — C ABI for the Kataan JavaScript engine.
 *
 * Build the library with one of:
 *   cargo rustc --lib --release --features ffi --crate-type staticlib
 *   cargo rustc --lib --release --features ffi --crate-type cdylib
 *
 * Conventions (shared with the sibling purecrypto C ABI):
 *   - Fallible functions return a KtStatus (0 = success, negative = error).
 *   - Variable-length output uses the in/out length convention: pass a buffer
 *     and a *len holding its capacity; on return *len is the actual (or, on
 *     KT_BUFFER_TOO_SMALL, the required) length. Call with *len == 0 to query.
 *   - Opaque handles are created and freed by the library.
 *
 * Two layers:
 *   - one-shot entry points (kt_eval, kt_compile, ...) that each run a fresh
 *     engine and return text;
 *   - the context API (kt_ctx / kt_value, below): an N-API-shaped, versioned
 *     mirror of the Rust embedding API (ROADMAP.md section 4.0) - host
 *     functions and constructors, handle scopes, exceptions, native state with
 *     finalizers, and deferred promises.
 */
#ifndef KATAAN_H
#define KATAAN_H

#include <stddef.h>
#include <stdint.h>
#include <stdbool.h>

#ifdef __cplusplus
extern "C" {
#endif

/* Status codes. The numeric values are part of the ABI. */
typedef enum {
    KT_OK = 0,
    KT_NULL_POINTER = -1,
    KT_BUFFER_TOO_SMALL = -2,
    KT_INVALID_INPUT = -3,
    KT_PENDING_EXCEPTION = -4, /* a JS exception is pending on the kt_ctx */
    KT_INVALID_HANDLE = -5,    /* a stale/unknown kt_value, kt_ref, ... */
    KT_INTERNAL = -100
} KtStatus;

/*
 * Allocates `len` bytes inside the library's allocator and returns the pointer,
 * or NULL if `len` is 0 or the allocation fails.
 *
 * A C caller normally owns its own buffers and never needs this. It exists for
 * hosts that cannot allocate *inside* the module's address space — notably
 * WebAssembly, where the host can only reach linear memory and so must ask the
 * module for a region before writing a script into it.
 *
 * Release the pointer with kt_free(), passing the same `len`.
 */
unsigned char *kt_alloc(size_t len);

/*
 * Releases a region obtained from kt_alloc(). `ptr` must come from kt_alloc()
 * and `len` must be the length it was allocated with; a NULL `ptr` or a zero
 * `len` is a no-op.
 */
void kt_free(unsigned char *ptr, size_t len);

/*
 * Declares that the calling thread's native stack is `bytes` bytes and that the
 * caller sits near its top. The engine bounds its native recursion (parser,
 * compiler, recursive built-ins such as JSON.stringify over nested data) by a
 * per-thread limit, failing with a catchable SyntaxError / RangeError before
 * the stack overflows. A thread that declares nothing is assumed to have
 * 2 MiB. Call this first thing on every thread that runs the engine (one-shot
 * entry points and kt_ctx alike) whose stack size is known and differs:
 * REQUIRED when the stack is smaller than 2 MiB (or deep input can overflow it
 * and crash the process), recommended when it is larger. `0` withdraws the
 * declaration. Affects only the calling thread; it may be called again (e.g.
 * by a thread pool reusing a thread).
 */
void kt_set_thread_stack_size(size_t bytes);

/*
 * Returns the engine version as a static NUL-terminated string. The pointer is
 * valid for the lifetime of the program and must not be freed.
 */
const char *kt_version(void);

/*
 * Copies the engine version into `buf` (capacity *len bytes), writing the
 * number of bytes used (excluding any NUL) back into *len. Returns:
 *   KT_OK              on success,
 *   KT_BUFFER_TOO_SMALL if *len was too small (*len holds the required size),
 *   KT_NULL_POINTER     if `len` (or `buf` when needed) is NULL.
 * Call with *len == 0 to query the required length.
 */
int kt_version_copy(char *buf, size_t *len);

/*
 * Evaluates a JavaScript source string (`source`, `source_len` bytes of UTF-8;
 * a NUL terminator is not required) and writes its result, rendered as a
 * string, into `out` (capacity *out_len bytes) following the in/out length
 * convention. Call with *out_len == 0 to query the required length.
 *
 * Returns:
 *   KT_OK               on success (`out` holds the completion value),
 *   KT_INVALID_INPUT    on a parse error or an uncaught throw (`out` holds the
 *                       error message), or non-UTF-8 input,
 *   KT_BUFFER_TOO_SMALL if `out` was too small (*out_len holds the required size),
 *   KT_NULL_POINTER     if `out_len` (or `source`/`out` when needed) is NULL,
 *   KT_INTERNAL         if the engine panicked (caught at the boundary).
 *
 * Each call uses a fresh engine with the standard globals (no console); it does
 * not persist state between calls.
 */
int kt_eval(const char *source, size_t source_len, char *out, size_t *out_len);

/*
 * Pipeline-stage dumps of `source` into `out` (in/out length convention): the
 * token stream (one token per line) and the abstract syntax tree - the same
 * text the `kataan lex` / `kataan parse` subcommands print. Return KT_OK, or
 * KT_INVALID_INPUT with the error message in `out`.
 */
int kt_lex(const char *source, size_t source_len, char *out, size_t *out_len);
int kt_parse(const char *source, size_t source_len, char *out, size_t *out_len);

/*
 * Evaluates `source`, capturing BOTH what the script printed and its completion
 * value. kt_eval() reports only the completion value, which loses everything a
 * script wrote with console.log.
 *
 * `out` receives the two halves separated by a single NUL byte:
 *
 *     <console output> '\0' <completion value>
 *
 * so each half is itself a NUL-terminated string, and *out_len (the usual
 * in/out length convention) covers the pair. A script that printed nothing
 * yields an empty first half.
 *
 * Returns KT_OK, or KT_INVALID_INPUT with the error message as the completion
 * half on a parse error / uncaught throw.
 */
int kt_eval_capture(const char *source, size_t source_len, char *out,
                    size_t *out_len);

/*
 * Evaluate `source` with a pre-installed global ArrayBuffer named `buffer`, built
 * as an engine-OWNED copy of the caller's `data` region (`data_len` bytes). After
 * the run, the buffer's (possibly script-mutated) bytes are written back into
 * `data` in place, so the caller observes JS writes made through a view over
 * `buffer` (e.g. `new Uint8Array(buffer)[0] = 9`). The completion value's string
 * is written into `out` per the in/out length convention.
 *
 * Returns KT_OK on success, KT_INVALID_INPUT on a parse error / uncaught throw
 * (`out` holds the message), or the same buffer/pointer/internal codes as kt_eval.
 * If `data_len > 0`, `data` must point to `data_len` readable/writable bytes.
 */
int kt_eval_with_buffer(const char *source, size_t source_len, unsigned char *data,
                        size_t data_len, char *out, size_t *out_len);

/*
 * Like kt_eval_with_buffer, but the global ArrayBuffer `buffer` wraps the caller's
 * `data` region ZERO-COPY: JS writes through a view over `buffer` hit `data` in
 * place and are visible to the caller immediately after the call returns (no copy
 * back). The engine does NOT free the region; `data`/`data_len` must remain a
 * valid, uniquely-owned mutable region for the entire duration of the call.
 *
 * Returns the same codes as kt_eval_with_buffer.
 */
int kt_eval_with_external_buffer(const char *source, size_t source_len, unsigned char *data,
                                 size_t data_len, char *out, size_t *out_len);

/*
 * Compile `source` (UTF-8 JavaScript, `source_len` bytes) to a portable `.ktbc`
 * bytecode artifact, written into `out` (capacity *out_len bytes) per the in/out
 * length convention. Call with *out_len == 0 to query the required size.
 *
 * Returns:
 *   KT_OK               on success (`out` holds the bytecode artifact),
 *   KT_INVALID_INPUT    on a parse/compile error (`out` holds the message) or
 *                       non-UTF-8 input,
 *   KT_BUFFER_TOO_SMALL if `out` was too small (*out_len holds the required size),
 *   KT_NULL_POINTER / KT_INTERNAL as for kt_eval.
 *
 * The artifact pairs with kt_load_bytecode: compile once, run many times.
 */
int kt_compile(const char *source, size_t source_len, char *out, size_t *out_len);

/*
 * Verify and run a `.ktbc` bytecode artifact (`bytecode`, `bytecode_len` bytes),
 * writing its completion value, rendered as a string, into `out` per the in/out
 * length convention. The artifact is verified (untrusted-load safe) before it
 * runs. Returns KT_OK on success, KT_INVALID_INPUT for a corrupt/unverifiable
 * artifact or an uncaught throw (`out` holds the message), or the same
 * buffer/pointer/internal codes as kt_eval.
 */
int kt_load_bytecode(const char *bytecode, size_t bytecode_len, char *out, size_t *out_len);

/*
 * Run `source` and write a D' snapshot of its completion value's object graph
 * into `out` (portable bytes) per the in/out length convention. The completion
 * must be a heap object (object/array/string/...); a primitive completion returns
 * KT_INVALID_INPUT with the message in `out`. The bytes pair with kt_restore and
 * may be persisted or moved across processes on a matching host.
 */
int kt_snapshot(const char *source, size_t source_len, char *out, size_t *out_len);

/*
 * Restore a snapshot written by kt_snapshot into a fresh runtime and write its
 * first root value, rendered as a string, into `out` per the in/out length
 * convention. Returns KT_OK on success, KT_INVALID_INPUT for a malformed snapshot,
 * or the same buffer/pointer/internal codes as kt_eval. (Data graphs restore
 * standalone; a snapshot containing closures must be reloaded by a runtime holding
 * the same code.)
 */
int kt_restore(const char *snapshot, size_t snapshot_len, char *out, size_t *out_len);

/*
 * --- Value layer -----------------------------------------------------------
 *
 * KtValue is an ABI-stable JavaScript value passed by copy (the engine's NaN-box
 * encoding). Construct and inspect it only through these functions; the numeric
 * layout is opaque. These are pure (they touch no engine state) and can only
 * describe primitives; heap values go through the context API's kt_value.
 */
typedef struct { uint64_t bits; } KtValue;

KtValue kt_value_undefined(void);
KtValue kt_value_null(void);
KtValue kt_value_number(double n);
KtValue kt_value_boolean(bool b);

bool   kt_value_is_number(KtValue v);
double kt_value_as_number(KtValue v);
bool   kt_value_is_boolean(KtValue v);
bool   kt_value_as_boolean(KtValue v);
bool   kt_value_is_undefined(KtValue v);
bool   kt_value_is_null(KtValue v);
bool   kt_value_is_object(KtValue v);

/*
 * --- Context API (ABI-versioned) ---------------------------------------------
 *
 * KT_ABI_VERSION is bumped on any incompatible change to the declarations in
 * this section; compare it with kt_abi_version() at startup.
 *
 * Model (after N-API):
 *   - kt_ctx owns one engine. The SAME kt_ctx* is passed to every callback, and
 *     every function below works both at top level and inside a callback.
 *     A kt_ctx is bound to the thread that created it: every kt_* call taking
 *     it must come from that thread (a call from any other thread is refused
 *     with KT_INTERNAL, NULL, false or 0, and kt_ctx_free from another thread
 *     is a no-op that leaks the context). It must not be used from a kt_wrap
 *     finalizer. If that thread's stack is not the default 2 MiB, declare it
 *     with kt_set_thread_stack_size first.
 *   - Callbacks (kt_callback, kt_finalize) must return normally. Never
 *     longjmp out of one, and never let a C++ exception propagate out of one:
 *     either would unwind through the engine's frames, which is undefined
 *     behaviour (state such as handle scopes and the pending exception is
 *     left corrupt). Catch C++ exceptions inside the callback and report
 *     them with kt_throw_error instead.
 *   - kt_value is an opaque handle to a JS value. The engine's collector moves
 *     and frees objects, so a kt_value is an entry in the context's handle
 *     table that keeps its value alive (never a raw pointer into the heap).
 *     It stays valid until the handle scope it was created in is closed;
 *     afterwards it is rejected (KT_INVALID_HANDLE, KT_TYPE_INVALID, NULL)
 *     rather than standing for another value. (Each token carries a
 *     generation: on 32-bit targets it has 8 bits, so a value kept for 256
 *     newer handles could still alias one - do not rely on the check, keep
 *     values within their scope.) Every
 *     callback runs in an implicit scope closed when it returns, so values
 *     created there (and its this_/argv) must not be kept; at top level, open
 *     scopes around loops to bound the table. NULL is never a valid value.
 *   - kt_ref is a persistent reference that survives scopes and callbacks
 *     until kt_ref_delete; a deleted ref (like a settled kt_deferred) is
 *     rejected with KT_INVALID_HANDLE afterwards.
 *   - Errors: functions that can fail return a KtStatus. A JS throw becomes the
 *     context's pending exception (KT_PENDING_EXCEPTION); fetch it with
 *     kt_get_and_clear_exception. Functions that may run JS refuse to start
 *     while an exception is pending. A callback that returns with an
 *     exception pending (e.g. after kt_throw) throws it into JS.
 *   - Value constructors (kt_new_*, kt_undefined, ...) return the value, or
 *     NULL on a NULL/unusable context or invalid input.
 *   - Rust panics never unwind into C: they surface as KT_INTERNAL (or NULL).
 */
#define KT_ABI_VERSION 1u

typedef struct kt_ctx kt_ctx;
typedef struct kt_value_s *kt_value;
typedef struct kt_ref_s *kt_ref;
typedef struct kt_deferred_s *kt_deferred;
typedef struct kt_handle_scope_s *kt_handle_scope;

/* Host-function callback. Return NULL for undefined. */
typedef kt_value (*kt_callback)(kt_ctx *ctx, kt_value this_, int argc,
                                const kt_value *argv, void *userdata);

/* kt_wrap finalizer: runs once when the wrapped object is collected or the
 * context is freed. Must not call into the engine. */
typedef void (*kt_finalize)(void *data, void *hint);

/* kt_typeof results. */
typedef enum {
    KT_TYPE_INVALID = -1,
    KT_TYPE_UNDEFINED = 0,
    KT_TYPE_NULL = 1,
    KT_TYPE_BOOLEAN = 2,
    KT_TYPE_NUMBER = 3,
    KT_TYPE_STRING = 4,
    KT_TYPE_SYMBOL = 5,
    KT_TYPE_BIGINT = 6,
    KT_TYPE_OBJECT = 7,
    KT_TYPE_FUNCTION = 8
} KtType;

uint32_t kt_abi_version(void);

/* Lifecycle. kt_ctx_free drops the engine (running pending finalizers); it is
 * refused (no-op) from inside a callback. */
kt_ctx *kt_ctx_new(void);
void    kt_ctx_free(kt_ctx *ctx);

/* Evaluate a Script in the context's global scope; *out (may be NULL) gets the
 * completion value. At top level the event loop runs to quiescence; inside a
 * callback this is an indirect eval. */
int kt_eval_in(kt_ctx *ctx, const char *source, size_t source_len, kt_value *out);

/* Handle scopes (strictly nested). Closing releases every value created since
 * the scope opened; the _escape variant carries one value to the enclosing
 * scope. kt_handle_count reports the live table size (diagnostics). */
int    kt_open_handle_scope(kt_ctx *ctx, kt_handle_scope *out);
int    kt_close_handle_scope(kt_ctx *ctx, kt_handle_scope scope);
int    kt_close_handle_scope_escape(kt_ctx *ctx, kt_handle_scope scope,
                                    kt_value value, kt_value *out);
size_t kt_handle_count(kt_ctx *ctx);

/* Persistent references. */
int kt_ref_new(kt_ctx *ctx, kt_value value, kt_ref *out);
int kt_ref_get(kt_ctx *ctx, kt_ref ref, kt_value *out);
int kt_ref_delete(kt_ctx *ctx, kt_ref ref);

/* Value constructors (strings are UTF-8; messages NUL-terminated). */
kt_value kt_undefined(kt_ctx *ctx);
kt_value kt_null(kt_ctx *ctx);
kt_value kt_global(kt_ctx *ctx);
kt_value kt_new_boolean(kt_ctx *ctx, bool b);
kt_value kt_new_number(kt_ctx *ctx, double n);
kt_value kt_new_string_utf8(kt_ctx *ctx, const char *s, size_t len);
kt_value kt_new_object(kt_ctx *ctx);
kt_value kt_new_array(kt_ctx *ctx);
kt_value kt_new_error(kt_ctx *ctx, const char *msg);
kt_value kt_new_type_error(kt_ctx *ctx, const char *msg);
kt_value kt_new_range_error(kt_ctx *ctx, const char *msg);

/* Inspection. kt_get_number / kt_get_bool do not coerce (KT_INVALID_INPUT on
 * a type mismatch); kt_to_* coerce and kt_to_number / kt_to_string may run JS.
 * kt_get_utf8 copies ToString(value) per the in/out length convention (no NUL
 * written; a String reads without side effects). */
int  kt_typeof(kt_ctx *ctx, kt_value value); /* a KtType */
bool kt_is_array(kt_ctx *ctx, kt_value value);
bool kt_is_function(kt_ctx *ctx, kt_value value);
bool kt_is_promise(kt_ctx *ctx, kt_value value);
int  kt_get_number(kt_ctx *ctx, kt_value value, double *out);
int  kt_get_bool(kt_ctx *ctx, kt_value value, bool *out);
int  kt_to_number(kt_ctx *ctx, kt_value value, double *out);
int  kt_to_boolean(kt_ctx *ctx, kt_value value, bool *out);
int  kt_to_string(kt_ctx *ctx, kt_value value, kt_value *out);
int  kt_get_utf8(kt_ctx *ctx, kt_value value, char *buf, size_t *len);

/* Properties (keys are NUL-terminated UTF-8). kt_set_property is a full
 * [[Set]] (setters run). kt_get/set_element index arrays or any object. */
int kt_get_property(kt_ctx *ctx, kt_value obj, const char *key, kt_value *out);
int kt_set_property(kt_ctx *ctx, kt_value obj, const char *key, kt_value value);
int kt_has_property(kt_ctx *ctx, kt_value obj, const char *key, bool *out);
int kt_delete_property(kt_ctx *ctx, kt_value obj, const char *key, bool *out);
int kt_array_length(kt_ctx *ctx, kt_value arr, uint32_t *out);
int kt_get_element(kt_ctx *ctx, kt_value obj, uint32_t index, kt_value *out);
int kt_set_element(kt_ctx *ctx, kt_value obj, uint32_t index, kt_value value);

/* Binary data. kt_new_arraybuffer / kt_new_uint8array copy `len` bytes from
 * `data` (which may be NULL when len is 0). A BufferSource is an ArrayBuffer,
 * SharedArrayBuffer, typed array or DataView; it exposes the whole buffer, or
 * a view's [byteOffset, byteOffset + byteLength) window (no bytes when the
 * buffer is detached or the view out of bounds). kt_get_buffer_info reports
 * them (every out-pointer may be NULL): *data is valid ONLY until the next
 * kt_* call on the context (any call may run JS that detaches or resizes the
 * buffer), and may be written through only when *writable (false for an
 * immutable ArrayBuffer). kt_copy_buffer_data copies them per the in/out
 * length convention. Both return KT_INVALID_INPUT for a non-BufferSource. */
typedef enum {
    KT_BUFFER_ARRAYBUFFER = 0,
    KT_BUFFER_SHAREDARRAYBUFFER = 1,
    KT_BUFFER_TYPEDARRAY = 2,
    KT_BUFFER_DATAVIEW = 3
} KtBufferKind;
kt_value kt_new_arraybuffer(kt_ctx *ctx, const void *data, size_t len);
kt_value kt_new_uint8array(kt_ctx *ctx, const void *data, size_t len);
int kt_get_buffer_info(kt_ctx *ctx, kt_value value, void **data, size_t *len,
                       int *kind, bool *writable);
int kt_copy_buffer_data(kt_ctx *ctx, kt_value value, void *buf, size_t *len);

/* Calls (re-enter JS). this_ may be NULL (undefined); out may be NULL. Made
 * from a callback, the call may collect garbage (every kt_value stays valid),
 * so a callback looping over kt_call runs in bounded memory — open a handle
 * scope per iteration to bound the handle table too. */
int kt_call(kt_ctx *ctx, kt_value func, kt_value this_, int argc,
            const kt_value *argv, kt_value *out);
int kt_construct(kt_ctx *ctx, kt_value ctor, int argc, const kt_value *argv,
                 kt_value *out);

/* Exceptions. kt_throw* set the pending exception and return KT_OK. */
int  kt_throw(kt_ctx *ctx, kt_value value);
int  kt_throw_error(kt_ctx *ctx, const char *msg);
int  kt_throw_type_error(kt_ctx *ctx, const char *msg);
int  kt_throw_range_error(kt_ctx *ctx, const char *msg);
bool kt_is_exception_pending(kt_ctx *ctx);
int  kt_get_and_clear_exception(kt_ctx *ctx, kt_value *out); /* undefined if none */

/* Host functions. kt_register_* bind a global named `name`; kt_new_* only
 * create the value. A constructor's callback gets a fresh `this` whose
 * prototype is Ctor.prototype; the result is `this` unless the callback
 * returns another object. A host function is not re-entrant onto itself (a
 * recursive call throws a TypeError). */
int kt_register_function(kt_ctx *ctx, const char *name, kt_callback cb, void *userdata);
int kt_register_constructor(kt_ctx *ctx, const char *name, kt_callback cb, void *userdata);
int kt_new_function(kt_ctx *ctx, const char *name, uint32_t length, kt_callback cb,
                    void *userdata, kt_value *out);
int kt_new_constructor(kt_ctx *ctx, const char *name, uint32_t length, kt_callback cb,
                       void *userdata, kt_value *out);

/* Native state (napi_wrap). An object can be wrapped once; finalize (may be
 * NULL) runs when it is collected or at kt_ctx_free at the latest. */
int kt_wrap(kt_ctx *ctx, kt_value obj, void *data, kt_finalize finalize, void *hint);
int kt_unwrap(kt_ctx *ctx, kt_value obj, void **out);

/* Deferred promises: hand *promise to JS, settle later (e.g. from an I/O
 * completion). At top level, settling also runs the promise reactions. */
int kt_new_deferred(kt_ctx *ctx, kt_deferred *deferred, kt_value *promise);
int kt_resolve_deferred(kt_ctx *ctx, kt_deferred deferred, kt_value value);
int kt_reject_deferred(kt_ctx *ctx, kt_deferred deferred, kt_value reason);

#ifdef __cplusplus
}
#endif

#endif /* KATAAN_H */

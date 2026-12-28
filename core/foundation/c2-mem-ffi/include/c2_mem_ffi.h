#ifndef C2_MEM_FFI_H
#define C2_MEM_FFI_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define C2_MEM_FFI_ABI_VERSION 10u

typedef enum C2MemFfiStatus {
    C2_MEM_FFI_STATUS_OK = 0,
    C2_MEM_FFI_STATUS_NULL_POINTER = 1,
    C2_MEM_FFI_STATUS_INVALID_ARGUMENT = 2,
    C2_MEM_FFI_STATUS_POOL_ERROR = 3,
    C2_MEM_FFI_STATUS_INSUFFICIENT_BUFFER = 4,
    C2_MEM_FFI_STATUS_IO_ERROR = 5,
    C2_MEM_FFI_STATUS_PERMISSION_DENIED = 6,
    C2_MEM_FFI_STATUS_IDENTITY_MISMATCH = 7,
} C2MemFfiStatus;

typedef struct C2MemFfiLocalEndpointContext C2MemFfiLocalEndpointContext;
typedef struct C2MemFfiClientDomain C2MemFfiClientDomain;
typedef struct C2MemFfiEndpointContext C2MemFfiEndpointContext;
typedef struct C2MemFfiCall C2MemFfiCall;
typedef struct C2MemFfiSubscription C2MemFfiSubscription;
typedef struct C2MemFfiBuffer C2MemFfiBuffer;
typedef struct C2MemFfiError C2MemFfiError;

/* Each callback receives an owned result. Transfer a buffer, error or
 * subscription by setting its member to NULL before result_free. JSON is
 * borrowed until result_free. Callbacks run on a Rust executor thread or
 * synchronously if executor initialization fails. */
typedef struct C2MemFfiResult {
    C2MemFfiBuffer *buffer;
    C2MemFfiError *error;
    const char *json;
    C2MemFfiSubscription *subscription;
} C2MemFfiResult;
typedef void (*C2MemFfiComplete)(void *user, C2MemFfiResult *result);

uint32_t c2_mem_ffi_abi_version(void);

/*
 * Capture c2-config's complete immutable endpoint context exactly once.
 * NULL unix_root inherits process env/.env/platform default; a non-NULL UTF-8
 * root is the explicit code override and does not read process env/.env.
 * Unix roots are validated without
 * creating or checking directories; the caller prepares a root before bind.
 * Windows uses the current TokenUser SID and rejects every non-NULL root override.
 * This context does not change SHM names or pool layouts.
 *
 * On failure a valid out_context is set to NULL. The successful pointer is
 * owned by the caller and must be freed once after all queries have ended.
 * free(NULL) is safe; other pointers must be live results from capture.
 * Dangling, forged, and multiply freed pointers are not valid inputs.
 */
C2MemFfiStatus c2_mem_ffi_local_endpoint_context_capture(
    const char *unix_root, C2MemFfiLocalEndpointContext **out_context);
void c2_mem_ffi_local_endpoint_context_free(
    C2MemFfiLocalEndpointContext *context);

/*
 * Names and namespace ids come from the same captured context, independent
 * of later env/.env changes. Length/written counts exclude the final NUL;
 * copy needs len + 1 bytes. On failure valid out_len/out_written are set to 0
 * and dst is unchanged. Input/output storage must not overlap. Non-NULL
 * context pointers must stay live for the entire query.
 */
C2MemFfiStatus c2_mem_ffi_local_endpoint_context_name_len(
    const C2MemFfiLocalEndpointContext *context,
    const char *address,
    size_t *out_len);
C2MemFfiStatus c2_mem_ffi_local_endpoint_context_name_copy(
    const C2MemFfiLocalEndpointContext *context,
    const char *address,
    char *dst,
    size_t dst_len,
    size_t *out_written);
C2MemFfiStatus c2_mem_ffi_local_endpoint_context_namespace_id_len(
    const C2MemFfiLocalEndpointContext *context,
    size_t *out_len);
C2MemFfiStatus c2_mem_ffi_local_endpoint_context_namespace_id_copy(
    const C2MemFfiLocalEndpointContext *context,
    char *dst,
    size_t dst_len,
    size_t *out_written);

/* ABI 10 native client domain. Captured endpoint context is borrowed only
 * during new; NULL inherits native configuration. The factory owns one Runtime
 * budget domain across all physical connections and reconnects. Free releases
 * only the factory reference; live endpoints/calls/buffers keep their owners.
 * options_json is a UTF-8 object with optional memoryBudgetBytes,
 * fileSpillBudgetBytes and maxOutstandingCalls. Each accepts a JSON u64
 * integer or a decimal u64 string. Omitted values inherit native
 * configuration. Unknown options are rejected. */
C2MemFfiStatus c2_mem_ffi_client_domain_new(const C2MemFfiLocalEndpointContext *context, const char *options_json, C2MemFfiClientDomain **out, C2MemFfiError **error);
void c2_mem_ffi_client_domain_free(C2MemFfiClientDomain *domain);
/* Read-only JSON snapshot of the client role. Counters and identifiers are
 * decimal strings when present, and observing does not activate the role. */
C2MemFfiStatus c2_mem_ffi_client_domain_stats(const C2MemFfiClientDomain *domain, C2MemFfiResult **out);
/* new performs no I/O. prepare connects using Rust Core,
 * validates the complete contract and records the reached server identity.
 * JSON options/contract are UTF-8. Endpoint options are connectTimeoutMs,
 * expectedServerIdentity (IPC only), and mode (HTTP(S) only). HTTP(S) mode
 * defaults to relay_aware and also accepts explicit_relay. Prepare returns
 * serverId, serverInstanceId and connectionId (decimal text). On relay
 * endpoints it includes path, and the IPC fields are null on HTTP paths.
 * A supplied server identity is checked on every acquisition; without one,
 * acquisition after peer end accepts a new instance at the same address.
 * All input strings are borrowed for the call.
 * prepare/close complete asynchronously. The nullable prepare timeout is an
 * operation budget in milliseconds, capped by explicit connectTimeoutMs; zero
 * expires immediately. NULL retains the endpoint's connection budget.
 * Concurrent preparations share IPC acquisition. Each waits within its own
 * budget, and expiry does not stop another preparation or its connection.
 * Deactivate stops new calls only. */
C2MemFfiStatus c2_mem_ffi_endpoint_context_new(const C2MemFfiClientDomain *domain, const char *address, const char *options_json, C2MemFfiEndpointContext **out, C2MemFfiError **error);
C2MemFfiStatus c2_mem_ffi_endpoint_context_prepare(const C2MemFfiEndpointContext *endpoint, const char *route, const char *contract_json, const uint64_t *timeout_millis, C2MemFfiComplete complete, void *user);
/* Synchronous, read-only snapshot of the physical connection observed by the
 * last successful preparation of this route. With no observed IPC connection,
 * result->json is NULL.
 * A successful result is owned by the caller and freed with result_free. */
C2MemFfiStatus c2_mem_ffi_endpoint_context_connection_snapshot(const C2MemFfiEndpointContext *endpoint, const char *route, C2MemFfiResult **out);
C2MemFfiStatus c2_mem_ffi_endpoint_context_deactivate(const C2MemFfiEndpointContext *endpoint);
C2MemFfiStatus c2_mem_ffi_endpoint_context_close(const C2MemFfiEndpointContext *endpoint, C2MemFfiComplete complete, void *user);
void c2_mem_ffi_endpoint_context_free(C2MemFfiEndpointContext *endpoint);
/* begin precedes serialization. NULL call timeout means unlimited; a value is
 * one absolute budget for encoding, admission and the whole iteration.
 * charge_input reserves before dispatch copies the borrowed bytes. Every
 * asynchronous entry clones native ownership before returning. Exactly one
 * next may be pending. cancel/free submit stream cancellation without waiting.
 * An unkeyed call passes NULL, 0. A keyed unary borrows 1..128 ASCII
 * [A-Za-z0-9_-] bytes. A stream rejects every supplied key.
 * metadata_json is NULL for empty metadata or a UTF-8 JSON object of strings.
 * A dispatched unary is never cancelled by dropping its facade. */
C2MemFfiStatus c2_mem_ffi_call_begin(const C2MemFfiEndpointContext *endpoint, const char *route, const char *method, uint8_t server_stream, const uint64_t *timeout_millis, const uint8_t *call_id, size_t call_id_len, const char *metadata_json, C2MemFfiCall **out, C2MemFfiError **error);
/* Recover attaches to a keyed unary without input. Successful completion owns
 * the same local response buffer as call_next. The recovery deadline bounds
 * the caller's wait. Endpoint close still waits for the original recovery
 * record to settle. Query uses the independent control path and returns
 * bounded outcome JSON. Both take nullable metadata_json as in call_begin,
 * require a valid call_id, and borrow all input
 * arguments only until this entry returns. */
C2MemFfiStatus c2_mem_ffi_recover_call(const C2MemFfiEndpointContext *endpoint, const char *route, const char *method, const uint8_t *call_id, size_t call_id_len, const uint64_t *timeout_millis, const char *metadata_json, C2MemFfiComplete complete, void *user);
C2MemFfiStatus c2_mem_ffi_query_call(const C2MemFfiEndpointContext *endpoint, const char *route, const uint8_t *call_id, size_t call_id_len, const uint64_t *timeout_millis, const char *metadata_json, C2MemFfiComplete complete, void *user);
C2MemFfiStatus c2_mem_ffi_call_charge_input(const C2MemFfiCall *call, uint64_t nbytes, C2MemFfiComplete complete, void *user);
/* On success, dispatch returns JSON with the original call's selected target:
 * {path,serverId,serverInstanceId,connectionId}. IPC identity fields are NULL
 * in JSON for HTTP. connectionId, when present, is decimal text.
 * A failed call retains its original typed error. If Core settles before
 * expiry, dispatch and next wait for that outcome to be published. */
C2MemFfiStatus c2_mem_ffi_call_dispatch(const C2MemFfiCall *call, const uint8_t *data, size_t len, C2MemFfiComplete complete, void *user);
C2MemFfiStatus c2_mem_ffi_call_next(const C2MemFfiCall *call, C2MemFfiComplete complete, void *user);
C2MemFfiStatus c2_mem_ffi_call_cancel(const C2MemFfiCall *call);
/* observe submits cancellation, then observes the original record; NULL is
 * infinite, zero observes once. JSON: {completed,error,completeItems}, with a
 * decimal u64 string for the count, or NULL if unavailable. Timeout bounds
 * observation only. The caller supplies the public default 30000 ms. */
C2MemFfiStatus c2_mem_ffi_call_observe(const C2MemFfiCall *call, const uint64_t *timeout_millis, C2MemFfiComplete complete, void *user);
C2MemFfiStatus c2_mem_ffi_call_check_deadline(const C2MemFfiCall *call, C2MemFfiError **error);
void c2_mem_ffi_call_free(C2MemFfiCall *call);
/* Open a prepared route's topic and await READY. Options are a UTF-8 JSON
 * object with optional start (latest or next), onLag (skip or error) and
 * metadata (a JSON object of strings as in call_begin).
 * Defaults are latest and skip. Unknown keys are rejected. The nullable
 * deadline in milliseconds covers opening and all deliveries. The result
 * owns a subscription with JSON {startSeq,topic}. Sequence numbers are decimal
 * strings. Only one next may be pending; it returns a local buffer and
 * {seq,dropped}, or a structured terminal error. Later next calls return an
 * empty result. Async entries retain native ownership until completion. */
C2MemFfiStatus c2_mem_ffi_subscription_open(const C2MemFfiEndpointContext *endpoint, const char *route, const char *topic, const char *options_json, const uint64_t *timeout_millis, C2MemFfiComplete complete, void *user);
C2MemFfiStatus c2_mem_ffi_subscription_next(const C2MemFfiSubscription *sub, C2MemFfiComplete complete, void *user);
C2MemFfiStatus c2_mem_ffi_subscription_cancel(const C2MemFfiSubscription *sub);
/* Cancel and observe the terminal record. NULL waits indefinitely and zero
 * observes once. JSON is {completed,error,completeItems}. The item count is
 * decimal text when known. The timeout bounds observation only. */
C2MemFfiStatus c2_mem_ffi_subscription_close(const C2MemFfiSubscription *sub, const uint64_t *timeout_millis, C2MemFfiComplete complete, void *user);
C2MemFfiStatus c2_mem_ffi_subscription_check_deadline(const C2MemFfiSubscription *sub, C2MemFfiError **error);
/* Free submits cancellation without waiting. free(NULL) is safe. */
void c2_mem_ffi_subscription_free(C2MemFfiSubscription *sub);
/* Local bytes only: transport leases have already ended. SDK checked owners
 * must be invalidated and external views detached before buffer_release. */
C2MemFfiStatus c2_mem_ffi_buffer_data(const C2MemFfiBuffer *buffer, const uint8_t **out_data, size_t *out_len);
void c2_mem_ffi_buffer_release(C2MemFfiBuffer *buffer);
/* Borrowed structured error JSON, never parse a display string for phase. */
const char *c2_mem_ffi_error_parts(const C2MemFfiError *error);
void c2_mem_ffi_error_free(C2MemFfiError *error);
void c2_mem_ffi_result_free(C2MemFfiResult *result);

#ifdef __cplusplus
}
#endif
#endif

#ifndef KUMOSQL_H
#define KUMOSQL_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct kumosql_response kumosql_response;

uint32_t kumosql_abi_version(void);
size_t kumosql_request_limit(void);

/* Input is borrowed, UTF-8 JSON, stable and readable for len bytes during the call.
 * Null input or an ABI failure returns NULL. Protocol errors such as invalid UTF-8,
 * or a len over kumosql_request_limit() (never read), return an owned JSON error
 * response, as in the Python and web bindings. Calls are independent. */
kumosql_response *kumosql_request(const uint8_t *data, size_t len);

/* Borrowed bytes have no terminating NUL. They remain valid until release.
 * A NULL handle yields NULL data and zero length. */
const uint8_t *kumosql_response_data(const kumosql_response *result);
size_t kumosql_response_len(const kumosql_response *result);

/* Call exactly once per non-NULL result, after every reader is done. NULL is safe. */
void kumosql_response_free(kumosql_response *result);

#ifdef __cplusplus
}
#endif
#endif

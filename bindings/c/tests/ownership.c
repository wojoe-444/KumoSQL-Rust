#include "kumosql.h"
#include <assert.h>
#include <string.h>

static int contains(const kumosql_response *r, const char *expected) {
    size_t n = kumosql_response_len(r), k = strlen(expected);
    const uint8_t *p = kumosql_response_data(r);
    for (size_t i = 0; i + k <= n; i++)
        if (memcmp(p + i, expected, k) == 0) return 1;
    return 0;
}

int main(void) {
    assert(kumosql_abi_version() == 1);
    assert(!kumosql_request(NULL, 0));
    assert(!kumosql_response_data(NULL));
    assert(kumosql_response_len(NULL) == 0);
    kumosql_response_free(NULL);
    static const uint8_t valid[] = "{\"version\":1,\"operation\":{\"op\":\"capabilities\"}}";
    kumosql_response *oversized = kumosql_request(valid, kumosql_request_limit() + 1);
    assert(oversized && contains(oversized, "\"code\":\"too_large\""));
    kumosql_response_free(oversized);
    static const uint8_t invalid[] = {0xff};
    for (int i = 0; i < 1000; i++) {
        kumosql_response *a = kumosql_request(valid, sizeof valid - 1);
        kumosql_response *b = kumosql_request(valid, sizeof valid); /* includes NUL */
        kumosql_response *c = kumosql_request(invalid, 1);
        assert(contains(b, "invalid_request") && contains(c, "invalid_request"));
        kumosql_response_free(b);
        kumosql_response_free(c);
        assert(contains(a, "\"status\":\"ok\""));
        kumosql_response_free(a);
    }
    return 0;
}

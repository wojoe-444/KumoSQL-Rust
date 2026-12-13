#include "kumosql.h"
#include <stdio.h>
#include <stdlib.h>

int main(void) {
    if (kumosql_abi_version() != 1) return 1;
    size_t cap = kumosql_request_limit() + 1;
    uint8_t *input = malloc(cap);
    if (!input) return 2;
    size_t n = fread(input, 1, cap, stdin);
    kumosql_response *out = ferror(stdin) ? NULL : kumosql_request(input, n);
    free(input);
    if (!out) return 3;
    size_t len = kumosql_response_len(out);
    int ok = fwrite(kumosql_response_data(out), 1, len, stdout) == len;
    kumosql_response_free(out);
    return ok ? 0 : 4;
}

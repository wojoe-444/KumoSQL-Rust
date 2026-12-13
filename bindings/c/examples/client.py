"""Use the shared library directly from Python's standard library."""

import ctypes as c
import json
import sys


def library(path):
    lib = c.CDLL(path)
    lib.kumosql_abi_version.argtypes = []
    lib.kumosql_abi_version.restype = c.c_uint32
    if lib.kumosql_abi_version() != 1:
        raise ValueError("incompatible KumoSQL ABI")
    lib.kumosql_request.argtypes = [c.c_char_p, c.c_size_t]
    lib.kumosql_request.restype = c.c_void_p
    for name, kind in [
        ("kumosql_response_data", c.c_void_p),
        ("kumosql_response_len", c.c_size_t),
        ("kumosql_response_free", None),
    ]:
        fn = getattr(lib, name)
        fn.argtypes = [c.c_void_p]
        fn.restype = kind
    return lib


def request(lib, payload):
    handle = lib.kumosql_request(payload, len(payload))
    if not handle:
        raise ValueError("request exceeded the limit or failed at the ABI boundary")
    try:
        data = lib.kumosql_response_data(handle)
        length = lib.kumosql_response_len(handle)
        return json.loads(c.string_at(data, length))
    finally:
        lib.kumosql_response_free(handle)


if __name__ == "__main__":
    print(json.dumps(request(library(sys.argv[1]), sys.stdin.buffer.read())))

#!/usr/bin/env python3
"""Test device discovery and a 1 KiB dispatch with the image's packaged HIP library."""
import argparse
import ctypes
from pathlib import Path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('library', help='path to the image-owned libamdhip64 shared library')
    parser.add_argument('--copy-only', action='store_true', help='verify a host/device round trip without hipMemset')
    parser.add_argument('--expected-selinux-type', help='require the running process to have this SELinux type')
    args = parser.parse_args()
    if args.expected_selinux_type:
        context = Path('/proc/self/attr/current').read_text().strip()
        if len(context.split(':')) < 3 or context.split(':')[2] != args.expected_selinux_type:
            raise SystemExit(f'unexpected SELinux process context: {context}')
        print(f'SELinux process context: {context}', flush=True)
    hip = ctypes.CDLL(args.library)

    def check(name, *arguments):
        status = getattr(hip, name)(*arguments)
        print(f'{name}: HIP status {status}', flush=True)
        if status:
            raise SystemExit(f'{name} failed')

    version = ctypes.c_int()
    count = ctypes.c_int()
    address = ctypes.c_void_p()
    size = ctypes.c_size_t(1024)
    check('hipRuntimeGetVersion', ctypes.byref(version))
    check('hipGetDeviceCount', ctypes.byref(count))
    if count.value != 1:
        raise SystemExit(f'expected one visible GPU, found {count.value}')
    print(f'HIP runtime {version.value}, {count.value} visible GPU', flush=True)
    check('hipSetDevice', ctypes.c_int(0))
    check('hipMalloc', ctypes.byref(address), size)
    if args.copy_only:
        pattern = bytes(range(256)) * 4
        source = ctypes.create_string_buffer(pattern, size.value)
        check('hipMemcpy', address, source, size, ctypes.c_int(1))  # host to device
    else:
        pattern = bytes([17]) * size.value
        check('hipMemset', address, ctypes.c_int(17), size)
    check('hipDeviceSynchronize')
    result = ctypes.create_string_buffer(size.value)
    check('hipMemcpy', result, address, size, ctypes.c_int(2))  # device to host
    if result.raw != pattern:
        raise SystemExit('HIP readback did not match the expected bytes')
    check('hipFree', address)
    print('Verified all 1024 bytes')


if __name__ == '__main__':
    main()

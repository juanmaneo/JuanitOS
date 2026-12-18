#!/usr/bin/env python3
# SPDX-License-Identifier: BSD-3-Clause
"""Make a file path the only boot entry of a fresh OVMF variable store.

    tools/ovmf-boot-entry.py VARS.fd JuanitOS /System/Library/CoreServices/boot.efi

Writes Boot0000 (an EFI_LOAD_OPTION whose device path is a short-form
File Path node, UEFI 2.10 section 3.1.2: the boot manager looks for the
file on every file system) and BootOrder = {0} into the empty
authenticated variable store of an OVMF_VARS template. This is how
`tools/uefi-test.sh mac` stands in for Apple's Startup Manager, which
also boots a file path (the blessed `boot.efi`) rather than the
removable-media fallback. Pure standard library.
"""

import struct
import sys
import uuid

# gEfiAuthenticatedVariableGuid: the store format OVMF uses.
AUTH_STORE = uuid.UUID("aaf32c78-947b-439a-a180-2e144ec37792")
GLOBAL = uuid.UUID("8be4df61-93ca-11d2-aa0d-00e098032b8c")
NV_BS_RT = 0x7


def ucs2(text):
    return (text + "\0").encode("utf-16-le")


def variable(name, data):
    """An AUTHENTICATED_VARIABLE_HEADER (state VAR_ADDED), name, data."""
    name = ucs2(name)
    head = struct.pack("<HBBIQ16sII", 0x55AA, 0x3F, 0, NV_BS_RT, 0, bytes(16), 0,
                       len(name))
    head += struct.pack("<I16s", len(data), GLOBAL.bytes_le)
    blob = head + name + data
    return blob + b"\xff" * (-len(blob) % 4)


def load_option(description, path):
    """EFI_LOAD_OPTION: active, File Path node, End node."""
    file_node = ucs2(path.replace("/", "\\"))
    nodes = struct.pack("<BBH", 4, 4, 4 + len(file_node)) + file_node
    nodes += struct.pack("<BBH", 0x7F, 0xFF, 4)
    return struct.pack("<IH", 1, len(nodes)) + ucs2(description) + nodes


def main(vars_path, description, path):
    with open(vars_path, "r+b") as f:
        fd = bytearray(f.read())
        # EFI_FIRMWARE_VOLUME_HEADER.HeaderLength, then the store header.
        store = struct.unpack_from("<H", fd, 0x30)[0]
        if uuid.UUID(bytes_le=bytes(fd[store:store + 16])) != AUTH_STORE:
            sys.exit(f"{vars_path}: not an OVMF authenticated variable store")
        first = store + 28
        if fd[first:first + 2] != b"\xff\xff":
            sys.exit(f"{vars_path}: the store is not empty (use a fresh template)")
        blob = variable("Boot0000", load_option(description, path))
        blob += variable("BootOrder", struct.pack("<H", 0))
        fd[first:first + len(blob)] = blob
        f.seek(0)
        f.write(fd)


if __name__ == "__main__":
    if len(sys.argv) != 4:
        sys.exit(__doc__)
    main(*sys.argv[1:])

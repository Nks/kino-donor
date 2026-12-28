"""Reads the programs of an exported image and looks for lost protection."""

import struct
import sys
import tarfile

PROGRAMS = {"kino-donor", "usr/local/bin/ffmpeg", "usr/local/bin/ffprobe"}
ET_DYN = 3
PT_DYNAMIC, PT_GNU_STACK, PT_GNU_RELRO = 2, 0x6474E551, 0x6474E552
PF_X = 1
DT_BIND_NOW, DT_FLAGS, DT_FLAGS_1 = 24, 30, 0x6FFFFFFB
DF_BIND_NOW, DF_1_NOW = 8, 1


def lost(program):
    (kind,) = struct.unpack_from("<H", program, 16)
    (table,) = struct.unpack_from("<Q", program, 32)
    size, count = struct.unpack_from("<HH", program, 54)
    segments = {}
    for at in range(table, table + size * count, size):
        segment, flags, offset, _, _, length = struct.unpack_from(
            "<IIQQQQ", program, at
        )
        segments[segment] = (flags, offset, length)
    _, offset, length = segments.get(PT_DYNAMIC, (0, 0, 0))
    dynamic = dict(struct.iter_unpack("<QQ", program[offset : offset + length]))
    bind_now = (
        DT_BIND_NOW in dynamic
        or dynamic.get(DT_FLAGS, 0) & DF_BIND_NOW
        or dynamic.get(DT_FLAGS_1, 0) & DF_1_NOW
    )
    if kind != ET_DYN:
        yield "is loaded at a fixed address"
    if not bind_now:
        yield "has no BIND_NOW"
    if PT_GNU_RELRO not in segments:
        yield "has no RELRO"
    if segments.get(PT_GNU_STACK, (PF_X,))[0] & PF_X:
        yield "has an executable stack"


missing = set(PROGRAMS)
wrong = False
with tarfile.open(fileobj=sys.stdin.buffer, mode="r|") as image:
    for member in image:
        name = member.name.removeprefix("./").removeprefix("/")
        if name in PROGRAMS and member.isfile():
            missing.discard(name)
            for problem in lost(image.extractfile(member).read()):
                print(f"/{name} {problem}")
                wrong = True
if missing:
    print(f"not found: {sorted(missing)}")
sys.exit(wrong or bool(missing))

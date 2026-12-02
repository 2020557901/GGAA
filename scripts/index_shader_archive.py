"""Index complete SGD5 records whose inflated payload equals a local PSO-book shader."""
import argparse
import ctypes
from ctypes import wintypes
import hashlib
import json
import mmap
import msvcrt
import os
from pathlib import Path
import struct
import tempfile
import zlib


class FileInfo(ctypes.Structure):
    _fields_ = [
        ("attributes", wintypes.DWORD), ("created", wintypes.FILETIME),
        ("accessed", wintypes.FILETIME), ("written", wintypes.FILETIME),
        ("volume", wintypes.DWORD), ("size_hi", wintypes.DWORD),
        ("size_lo", wintypes.DWORD), ("links", wintypes.DWORD),
        ("id_hi", wintypes.DWORD), ("id_lo", wintypes.DWORD),
    ]


def identity(file):
    info = FileInfo()
    handle = wintypes.HANDLE(msvcrt.get_osfhandle(file.fileno()))
    if not ctypes.windll.kernel32.GetFileInformationByHandle(handle, ctypes.byref(info)):
        raise ctypes.WinError()
    return (info.volume, info.id_hi << 32 | info.id_lo,
            info.written.dwHighDateTime << 32 | info.written.dwLowDateTime,
            info.size_hi << 32 | info.size_lo)


def generate(archive, book, output):
    location = {}
    pos = 0
    while pos + 37 <= len(book):
        size = struct.unpack_from("<I", book, pos + 33)[0]
        start = pos + 37
        if start + size > len(book):
            break  # the live book only appends whole entries, ignore a torn tail
        digest = hashlib.sha256(book[start:start + size]).digest()
        location[digest] = (start, size, book[pos + 1:pos + 33])
        pos = start + size

    with archive.open("rb") as f, mmap.mmap(f.fileno(), 0, access=mmap.ACCESS_READ) as data:
        stamp = identity(f)
        if data.find(b"SGD5") < 0:
            raise ValueError("No SGD5 container in this archive")
        entries = []
        matched = set()
        valid = 0
        examples = []
        cursor = 0
        while True:
            at = data.find(b"\xe7\xdc\x0d\x00", cursor)
            if at < 0:
                break
            cursor = at + 4
            if at < 4 or at + 12 > len(data):
                continue
            size, _, duplicate, expanded = struct.unpack_from("<4I", data, at - 4)
            if size != duplicate or size < 12 or at + size > len(data) or not 0 < expanded <= 64 << 20:
                continue
            inflater = zlib.decompressobj(-15)
            try:
                blob = inflater.decompress(data[at + 12:at + size], expanded + 1)
            except zlib.error:
                continue
            if len(blob) != expanded or not inflater.eof or inflater.unused_data or not blob.startswith(b"DXBC"):
                continue
            valid += 1
            ref = location.get(hashlib.sha256(blob).digest())
            if ref is None:
                continue
            start, length, shader = ref
            if length != expanded or book[start:start + length] != blob:
                continue
            if entries and at - 4 < entries[-1][1]:
                raise ValueError("SGD5 records overlap")
            entries.append((at - 4, at + size, shader))
            matched.add(shader)
            if len(examples) < 4:
                examples.append({"from": at - 4, "to": at + size, "shader": shader.hex()})
        if identity(f) != stamp or stamp[1] == 0 or not entries:
            raise ValueError("Archive identity changed or no shader payload matched the local book")

    with tempfile.NamedTemporaryFile(dir=output.parent, delete=False) as tmp:
        name = Path(tmp.name)
        try:
            tmp.write(struct.pack("<8sIQQQI", b"WASPSO01", *stamp, len(entries)))
            for start, end, shader in entries:
                tmp.write(struct.pack("<QQ32s", start, end, shader))
        except BaseException:
            tmp.close()
            name.unlink(missing_ok=True)
            raise
    os.replace(name, output)
    print(json.dumps({"archive_bytes": stamp[3], "valid_packed_dxbc": valid,
                      "book_unique_payloads": len(location), "matching_records": len(entries),
                      "matching_unique_containers": len(matched), "index_bytes": output.stat().st_size,
                      "examples": examples}, indent=2))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("known_shaders", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    with args.known_shaders.open("rb") as stream, mmap.mmap(stream.fileno(), 0, access=mmap.ACCESS_READ) as book:
        generate(args.archive, book, args.output)

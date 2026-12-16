# SPDX-License-Identifier: MIT OR Apache-2.0
"""Assemble the test guests (WASI 0.1 core modules) into hex for spec/."""
import sys

def uleb(n):
    out = bytearray()
    while True:
        b = n & 0x7f
        n >>= 7
        if n:
            out.append(b | 0x80)
        else:
            out.append(b)
            return bytes(out)

def sleb(n):
    out = bytearray()
    while True:
        b = n & 0x7f
        n >>= 7
        if (n == 0 and not (b & 0x40)) or (n == -1 and (b & 0x40)):
            out.append(b)
            return bytes(out)
        out.append(b | 0x80)

def vec(items):
    return uleb(len(items)) + b"".join(items)

def name(s):
    return uleb(len(s)) + s.encode()

def section(sid, body):
    return bytes([sid]) + uleb(len(body)) + body

I32, I64 = 0x7f, 0x7e

def functype(params, results):
    return b"\x60" + vec([bytes([p]) for p in params]) + vec([bytes([r]) for r in results])

WASI = {
    "proc_exit": ([I32], []),
    "fd_write": ([I32, I32, I32, I32], [I32]),
    "fd_read": ([I32, I32, I32, I32], [I32]),
    "path_open": ([I32, I32, I32, I32, I32, I64, I64, I32, I32], [I32]),
}

# instructions
def i32(n): return b"\x41" + sleb(n)
def i64(n): return b"\x42" + sleb(n)
def call(i): return b"\x10" + uleb(i)
DROP = b"\x1a"
def lget(i): return b"\x20" + uleb(i)
def lset(i): return b"\x21" + uleb(i)
LOAD = b"\x28\x02\x00"
STORE = b"\x36\x02\x00"
EQ, NE, EQZ = b"\x46", b"\x47", b"\x45"
IF = b"\x04\x40"
END = b"\x0b"
LOOP = b"\x03\x40"
def br(n): return b"\x0c" + uleb(n)
GROW = b"\x40\x00"

def store(addr, value):
    return i32(addr) + i32(value) + STORE

def module(imports, body, data=(), nlocals=0):
    """imports: list of wasi names; body: bytes of _start; data: (offset, bytes)."""
    types = [functype([], [])]
    imp = []
    for n in imports:
        types.append(functype(*WASI[n]))
        imp.append(name("wasi_snapshot_preview1") + name(n) + b"\x00" + uleb(len(types) - 1))
    out = b"\x00asm\x01\x00\x00\x00"
    out += section(1, vec(types))
    if imp:
        out += section(2, vec(imp))
    out += section(3, vec([uleb(0)]))
    out += section(5, vec([b"\x00" + uleb(1)]))
    start = len(imports)
    out += section(7, vec([name("memory") + b"\x02" + uleb(0), name("_start") + b"\x00" + uleb(start)]))
    locals_ = vec([uleb(nlocals) + bytes([I32])]) if nlocals else vec([])
    code = locals_ + body + END
    out += section(10, vec([uleb(len(code)) + code]))
    if data:
        out += section(11, vec([b"\x00" + i32(off) + END + vec([bytes([c]) for c in bs]) for off, bs in data]))
    return out

def idx(imports, n):
    return imports.index(n)

guests = {}

# A command that returns from _start: exit 0.
guests["empty"] = module([], b"")

# proc_exit(7).
im = ["proc_exit"]
guests["exit7"] = module(im, i32(7) + call(0))

# "hello\n" to stdout and "oops\n" to stderr.
im = ["fd_write"]
body = store(0, 16) + store(4, 6) + i32(1) + i32(0) + i32(1) + i32(8) + call(0) + DROP
body += store(32, 24) + store(36, 5) + i32(2) + i32(32) + i32(1) + i32(8) + call(0) + DROP
guests["hello"] = module(im, body, data=[(16, b"hello\n"), (24, b"oops\n")])

# A loop that never ends.
guests["spin"] = module([], LOOP + br(0) + END)

# Grows its memory by 256 pages (16 MiB): exit 3 when that is refused, else 0.
im = ["proc_exit"]
body = i32(256) + GROW + i32(-1) + EQ + IF + i32(3) + call(0) + END + i32(0) + call(0)
guests["grow"] = module(im, body)

# Opens in.txt in the directory at fd 3 and copies it to stdout; exit 9 when
# it cannot be opened.
im = ["proc_exit", "fd_write", "fd_read", "path_open"]
P, W, R, O = (idx(im, n) for n in ("proc_exit", "fd_write", "fd_read", "path_open"))
body = i32(3) + i32(0) + i32(64) + i32(6) + i32(0) + i64(2) + i64(0) + i32(0) + i32(100) + call(O)
body += EQZ + i32(0) + EQ + IF + i32(9) + call(P) + END
# iovec at 200: buffer 1024, 256 bytes; nread at 300
body += store(200, 1024) + store(204, 256)
body += i32(100) + LOAD + i32(200) + i32(1) + i32(300) + call(R) + DROP
# iovec at 208: buffer 1024, nread bytes
body += i32(208) + i32(1024) + STORE + i32(212) + i32(300) + LOAD + STORE
body += i32(1) + i32(208) + i32(1) + i32(304) + call(W) + DROP
body += i32(0) + call(P)
guests["reader"] = module(im, body, data=[(64, b"in.txt")])

# Creates out.txt in the directory at fd 3 and writes "x" to it; exit 1 when
# it cannot be created.
im = ["proc_exit", "fd_write", "path_open"]
P, W, O = (idx(im, n) for n in ("proc_exit", "fd_write", "path_open"))
body = i32(3) + i32(0) + i32(64) + i32(7) + i32(1) + i64(64) + i64(0) + i32(0) + i32(100) + call(O)
body += EQZ + i32(0) + EQ + IF + i32(1) + call(P) + END
body += store(200, 80) + store(204, 1)
body += i32(100) + LOAD + i32(200) + i32(1) + i32(300) + call(W) + DROP
body += i32(0) + call(P)
guests["writer"] = module(im, body, data=[(64, b"out.txt"), (80, b"x")])

# Copies up to 256 bytes of stdin to stdout.
im = ["proc_exit", "fd_write", "fd_read"]
P, W, R = (idx(im, n) for n in ("proc_exit", "fd_write", "fd_read"))
body = store(200, 1024) + store(204, 256)
body += i32(0) + i32(200) + i32(1) + i32(300) + call(R) + DROP
body += i32(208) + i32(1024) + STORE + i32(212) + i32(300) + LOAD + STORE
body += i32(1) + i32(208) + i32(1) + i32(304) + call(W) + DROP
body += i32(0) + call(P)
guests["echo"] = module(im, body)

for k, v in guests.items():
    print(k, v.hex())

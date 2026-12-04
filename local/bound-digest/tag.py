import hashlib
import os
import struct
import sys

mode, root, name = sys.argv[1], sys.argv[2], sys.argv[3]
for directory, _, files in os.walk(root):
    for file in files:
        path = os.path.join(directory, file)
        if os.path.islink(path) or not os.path.isfile(path):
            continue
        with open(path, "rb") as contents:
            digest = hashlib.sha256(contents.read()).digest()
        stat = os.stat(path)
        binding = struct.pack(">qq", stat.st_size, stat.st_mtime_ns // 1_000_000)
        os.setxattr(path, name, digest if mode == "bare" else digest + binding)

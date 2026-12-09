"""Produce small protocol fixtures using the native PNG tree wire format."""
import hashlib
import struct


def write_png_sequence(directory, frames):
    directory.mkdir(parents=True)
    fields = [b"fmn-png-sequence-tree/v1\0"]
    for index, frame in enumerate(frames):
        name = f"frame_{index:06d}.png"
        (directory / name).write_bytes(frame)
        for field in (name.encode("ascii"), frame):
            fields.extend((struct.pack("<Q", len(field)), field))
    fields.append(struct.pack("<Q", len(frames)))
    (directory / "FMN_COMPLETE").write_bytes(b"fmn-atomic-directory-v1\n")
    return sum(map(len, frames)), hashlib.sha256(b"".join(fields)).hexdigest()

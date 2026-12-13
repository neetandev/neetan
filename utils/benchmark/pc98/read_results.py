#!/usr/bin/env python3
"""Prints the runs that the PC-98 benchmark saved on its boot disk.

Takes a D88 image or a raw 2HD image (HDM, 77 cylinders of 2 x 8 x 1024 bytes).
A run holds a header line, the Dhrystone page and the 21 timing pages, in
this order. A slot fills both heads of three cylinders on 2HD and of six
cylinders on 2DD.
"""

import struct
import sys

DIRECTORY_CYLINDER = 6
FIRST_CYLINDER = 7
SLOTS = 10
SLOT_BYTES = 49152
HEADS = 2
MAGIC = b"NEETAN BENCH 1  "
PAGE_ROWS = 25
DHRYSTONE_PAGES = 1
TIMING_PAGES = 21
PAGES = DHRYSTONE_PAGES + TIMING_PAGES
HEADER_BYTES = 17
PAGE_BYTES = PAGE_ROWS * 81  # 80 columns and a line feed a row
assert HEADER_BYTES + PAGES * PAGE_BYTES <= SLOT_BYTES, "the pages do not fit a slot"
D88_TRACK_TABLE = 0x20
D88_TRACKS = 164
D88_SECTOR_HEADER_SIZE = 16
HDM_SIZE = 77 * 2 * 8 * 1024


def read_d88_sectors(image):
    """Returns a map of (cylinder, head, record) to the sector data of a D88 image."""
    sectors = {}
    disk_size = struct.unpack_from("<I", image, 0x1C)[0]
    table_end = D88_TRACK_TABLE + D88_TRACKS * 4
    for track in range(D88_TRACKS):
        entry = D88_TRACK_TABLE + track * 4
        if entry >= table_end:
            break
        position = struct.unpack_from("<I", image, entry)[0]
        if position == 0 or position >= disk_size:
            continue
        table_end = min(table_end, position)
        count = struct.unpack_from("<H", image, position + 4)[0]
        for _ in range(count):
            cylinder, head, record = image[position], image[position + 1], image[position + 2]
            data_size = struct.unpack_from("<H", image, position + 0x0E)[0]
            start = position + D88_SECTOR_HEADER_SIZE
            sectors[(cylinder, head, record)] = image[start:start + data_size]
            position = start + data_size
    return sectors


def read_hdm_sectors(image):
    """Returns a map of (cylinder, head, record) to the sector data of a raw 2HD image."""
    sectors = {}
    for index in range(len(image) // 1024):
        track, sector = divmod(index, 8)
        cylinder, head = divmod(track, 2)
        sectors[(cylinder, head, sector + 1)] = image[index * 1024:(index + 1) * 1024]
    return sectors


def track_bytes(sectors, cylinder, head):
    """Returns the data bytes of the track of a cylinder and head."""
    total = 0
    record = 1
    while (cylinder, head, record) in sectors:
        total += len(sectors[(cylinder, head, record)])
        record += 1
    return total


def read_run(sectors, cylinder):
    """Returns SLOT_BYTES bytes from head 0, sector 1 of a cylinder on, over both heads of
    the following cylinders."""
    data = b""
    while len(data) < SLOT_BYTES:
        for head in range(HEADS):
            record = 1
            while (cylinder, head, record) in sectors:
                data += sectors[(cylinder, head, record)]
                record += 1
        if track_bytes(sectors, cylinder, 0) == 0:
            break
        cylinder += 1
    return data[:SLOT_BYTES]


def main():
    if len(sys.argv) != 2:
        sys.exit(f"usage: {sys.argv[0]} <image.d88|image.hdm>")
    with open(sys.argv[1], "rb") as file:
        image = file.read()

    if len(image) == HDM_SIZE:
        sectors = read_hdm_sectors(image)
    else:
        sectors = read_d88_sectors(image)

    directory = sectors.get((DIRECTORY_CYLINDER, 0, 1), b"")
    if not directory.startswith(MAGIC):
        sys.exit("this disk holds no benchmark data")
    run_count = struct.unpack_from("<H", directory, len(MAGIC))[0]
    slot_cylinders = SLOT_BYTES // (HEADS * track_bytes(sectors, DIRECTORY_CYLINDER, 0))

    for run in range(max(1, run_count - SLOTS + 1), run_count + 1):
        slot = (run - 1) % SLOTS
        text = read_run(sectors, FIRST_CYLINDER + slot * slot_cylinders).split(b"\0", 1)[0]
        lines = [line.rstrip() for line in text.decode("ascii").split("\n")]
        print(lines[0])
        for index in range(PAGES):
            page = lines[1 + index * PAGE_ROWS:1 + (index + 1) * PAGE_ROWS]
            while page and not page[-1]:
                page.pop()
            print("\n".join(page))
            print()


if __name__ == "__main__":
    main()

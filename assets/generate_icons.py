#!/usr/bin/env python3
"""Generates the application icons from the original icon in artwork/.

Writes the PNG icons of assets/icons/hicolor and the compiled Windows resource
file assets/neetan.res. Sizes above the original size are scaled with
nearest-neighbour sampling, which keeps the pixel art sharp. Sizes below are
scaled with an area average, which blends the dithering into its intended
colors. The script only uses the Python standard library.
"""

import struct
import zlib
from pathlib import Path

REPOSITORY_ROOT = Path(__file__).resolve().parent.parent
ICON_PATH = REPOSITORY_ROOT / "artwork" / "icon_transparent.png"
HICOLOR_PATH = REPOSITORY_ROOT / "assets" / "icons" / "hicolor"
RESOURCE_PATH = REPOSITORY_ROOT / "assets" / "neetan.res"

# The edge lengths of the hicolor icons, in pixels.
HICOLOR_SIZES = [16, 24, 32, 48, 64, 128, 256, 512]

# The edge lengths of the icons in the Windows icon group, in pixels.
WINDOWS_ICON_SIZES = [16, 24, 32, 48, 64, 128, 256]

PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"
PNG_COLOR_TYPE_RGBA = 6

RT_ICON = 3
RT_GROUP_ICON = 14
ICON_MEMORY_FLAGS = 0x1010
GROUP_ICON_MEMORY_FLAGS = 0x1030
LANGUAGE_NEUTRAL = 0x0000
GROUP_ICON_ID = 1
RESOURCE_HEADER_SIZE = 32


class Image:
    """An RGBA image with 8 bits per channel, stored row by row."""

    def __init__(self, width, height, pixels):
        self.width = width
        self.height = height
        self.pixels = pixels

    def pixel(self, x, y):
        """Returns the (red, green, blue, alpha) tuple of a pixel."""
        offset = (y * self.width + x) * 4
        return tuple(self.pixels[offset : offset + 4])


def paeth_predictor(left, above, upper_left):
    """Returns the Paeth predictor of the PNG filter type 4."""
    estimate = left + above - upper_left
    distance_left = abs(estimate - left)
    distance_above = abs(estimate - above)
    distance_upper_left = abs(estimate - upper_left)
    if distance_left <= distance_above and distance_left <= distance_upper_left:
        return left
    if distance_above <= distance_upper_left:
        return above
    return upper_left


def read_png(path):
    """Decodes a non-interlaced 8-bit RGBA PNG image."""
    data = path.read_bytes()
    if data[:8] != PNG_SIGNATURE:
        raise ValueError(f"{path} is no PNG image")

    position = 8
    header = None
    compressed = bytearray()
    while position < len(data):
        (length,) = struct.unpack(">I", data[position : position + 4])
        chunk_type = data[position + 4 : position + 8]
        chunk = data[position + 8 : position + 8 + length]
        if chunk_type == b"IHDR":
            header = struct.unpack(">IIBBBBB", chunk)
        elif chunk_type == b"IDAT":
            compressed.extend(chunk)
        position += 12 + length

    width, height, bit_depth, color_type, _, _, interlace = header
    if bit_depth != 8 or color_type != PNG_COLOR_TYPE_RGBA or interlace != 0:
        raise ValueError(f"{path} must be a non-interlaced 8-bit RGBA PNG image")

    raw = zlib.decompress(bytes(compressed))
    stride = width * 4
    pixels = bytearray()
    previous = bytearray(stride)
    for row in range(height):
        start = row * (stride + 1)
        filter_type = raw[start]
        line = bytearray(raw[start + 1 : start + 1 + stride])
        for index in range(stride):
            left = line[index - 4] if index >= 4 else 0
            above = previous[index]
            upper_left = previous[index - 4] if index >= 4 else 0
            if filter_type == 1:
                line[index] = (line[index] + left) & 0xFF
            elif filter_type == 2:
                line[index] = (line[index] + above) & 0xFF
            elif filter_type == 3:
                line[index] = (line[index] + (left + above) // 2) & 0xFF
            elif filter_type == 4:
                line[index] = (line[index] + paeth_predictor(left, above, upper_left)) & 0xFF
        pixels.extend(line)
        previous = line
    return Image(width, height, pixels)


def png_chunk(chunk_type, data):
    """Returns one PNG chunk with its length and checksum."""
    checksum = zlib.crc32(chunk_type + data) & 0xFFFFFFFF
    return struct.pack(">I", len(data)) + chunk_type + data + struct.pack(">I", checksum)


def encode_png(image):
    """Encodes an image as an 8-bit RGBA PNG without metadata."""
    stride = image.width * 4
    raw = bytearray()
    for row in range(image.height):
        raw.append(0)
        raw.extend(image.pixels[row * stride : (row + 1) * stride])
    header = struct.pack(">IIBBBBB", image.width, image.height, 8, PNG_COLOR_TYPE_RGBA, 0, 0, 0)
    return (
        PNG_SIGNATURE
        + png_chunk(b"IHDR", header)
        + png_chunk(b"IDAT", zlib.compress(bytes(raw), 9))
        + png_chunk(b"IEND", b"")
    )


def scale_nearest(image, size):
    """Scales an image up to a square of `size` with nearest-neighbour sampling."""
    pixels = bytearray()
    for y in range(size):
        source_y = y * image.height // size
        for x in range(size):
            pixels.extend(image.pixel(x * image.width // size, source_y))
    return Image(size, size, pixels)


def coverage(target_index, scale, source_length):
    """Returns the (source index, weight) pairs that a target pixel covers."""
    start = target_index * scale
    end = start + scale
    weights = []
    for source_index in range(int(start), min(source_length, int(end) + 1)):
        weight = min(end, source_index + 1) - max(start, source_index)
        if weight > 0:
            weights.append((source_index, weight))
    return weights


def scale_area_average(image, size):
    """Scales an image down to a square of `size` with an alpha weighted area average."""
    scale_x = image.width / size
    scale_y = image.height / size
    pixels = bytearray()
    for y in range(size):
        rows = coverage(y, scale_y, image.height)
        for x in range(size):
            columns = coverage(x, scale_x, image.width)
            red = green = blue = alpha = area = 0.0
            for source_y, weight_y in rows:
                for source_x, weight_x in columns:
                    weight = weight_x * weight_y
                    pixel_red, pixel_green, pixel_blue, pixel_alpha = image.pixel(source_x, source_y)
                    opacity = pixel_alpha * weight
                    red += pixel_red * opacity
                    green += pixel_green * opacity
                    blue += pixel_blue * opacity
                    alpha += opacity
                    area += weight
            if alpha > 0:
                pixels.extend(
                    (round(red / alpha), round(green / alpha), round(blue / alpha), round(alpha / area))
                )
            else:
                pixels.extend((0, 0, 0, 0))
    return Image(size, size, pixels)


def scale(image, size):
    """Scales the square icon to a square of `size`."""
    if size == image.width:
        return image
    if size > image.width:
        return scale_nearest(image, size)
    return scale_area_average(image, size)


def resource(resource_type, name, memory_flags, data):
    """Returns one compiled resource with ordinal type and name, padded to four bytes."""
    header = struct.pack(
        "<IIHHHHIHHII",
        len(data),
        RESOURCE_HEADER_SIZE,
        0xFFFF,
        resource_type,
        0xFFFF,
        name,
        0,
        memory_flags,
        LANGUAGE_NEUTRAL,
        0,
        0,
    )
    padding = b"\0" * (-len(data) % 4)
    return header + data + padding


def icon_resource_file(icons):
    """Returns a compiled resource file with one icon group of the (size, png) pairs."""
    file = bytearray(resource(0, 0, 0, b""))
    group = bytearray(struct.pack("<HHH", 0, 1, len(icons)))
    for index, (size, png) in enumerate(icons):
        icon_id = index + 1
        file.extend(resource(RT_ICON, icon_id, ICON_MEMORY_FLAGS, png))
        edge = 0 if size >= 256 else size
        group.extend(struct.pack("<BBBBHHIH", edge, edge, 0, 0, 1, 32, len(png), icon_id))
    file.extend(resource(RT_GROUP_ICON, GROUP_ICON_ID, GROUP_ICON_MEMORY_FLAGS, bytes(group)))
    return bytes(file)


def main():
    source_icon = read_png(ICON_PATH)
    if source_icon.width != source_icon.height:
        raise ValueError(f"{ICON_PATH} must be square")

    icons = {}
    for size in HICOLOR_SIZES:
        png = encode_png(scale(source_icon, size))
        path = HICOLOR_PATH / f"{size}x{size}" / "apps" / "neetan.png"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(png)
        icons[size] = png
        print(f"Wrote {path.relative_to(REPOSITORY_ROOT)}")

    windows_icons = [(size, icons[size]) for size in WINDOWS_ICON_SIZES]
    RESOURCE_PATH.write_bytes(icon_resource_file(windows_icons))
    print(f"Wrote {RESOURCE_PATH.relative_to(REPOSITORY_ROOT)}")


if __name__ == "__main__":
    main()

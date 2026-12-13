"""Rebuild tiny animation metadata fixtures with Pillow 12.1.1 and its AVIF/WebP codecs."""
from pathlib import Path

from PIL import Image


def generate(ext, count):
    path = Path(__file__).with_name(f"alpha-{count}.{ext}")
    frames = [Image.new("RGBA", (16, 8), color)
              for color in [(0, 100, 10, 200), (255, 100, 10, 255)] * 257][:count]
    frames[0].save(path, save_all=True, append_images=frames[1:], duration=100,
                   loop=0, lossless=True, speed=10, max_threads=1)
    if ext == "avif":
        # Make the two-track libavif output reproducible across wall clock times.
        data = bytearray(path.read_bytes())
        for kind, expected in [(b"mvhd", 1), (b"tkhd", 2), (b"mdhd", 2)]:
            assert data.count(kind) == expected
            pos = 0
            for _ in range(expected):
                pos = data.index(kind, pos) + 4
                assert data[pos] == 1  # version 1 uses two 64-bit timestamps
                data[pos+4:pos+20] = bytes(16)
        path.write_bytes(data)
    with Image.open(path) as decoded:
        assert decoded.size == (16, 8) and decoded.n_frames == count
        for i in range(count):
            decoded.seek(i)
            decoded.load()


if __name__ == "__main__":
    for fmt in ["avif", "webp"]:
        for n in [512, 513]:
            generate(fmt, n)

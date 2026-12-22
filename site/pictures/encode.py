"""Turns the numbered PNG frames of a recording into an animated WebP, and its last frame into a
still for readers who asked for less motion.

Run (needs Python with Pillow): python pictures/encode.py <folder of frames> docs/img/two-tabs
"""

import sys
from pathlib import Path

from PIL import Image

FRAME_MS = 130  # how far apart the frames were taken

frames = [Image.open(path).convert("RGB") for path in sorted(Path(sys.argv[1]).glob("*.png"))]
kept, times = [frames[0]], [FRAME_MS]
for frame in frames[1:]:
    if frame.tobytes() == kept[-1].tobytes():
        times[-1] += FRAME_MS  # nothing changed: show the last one longer
    else:
        kept.append(frame)
        times.append(FRAME_MS)
kept[0].save(
    f"{sys.argv[2]}.webp",
    save_all=True,
    append_images=kept[1:],
    duration=times,
    loop=0,
    quality=80,
    method=6,
)
kept[-1].save(f"{sys.argv[2]}-still.webp", quality=85, method=6)
print(f"{len(kept)} frames, {sum(times) / 1000:.1f} s")

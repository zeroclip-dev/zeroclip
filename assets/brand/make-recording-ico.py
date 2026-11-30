"""Writes zeroclip-recording.ico: zeroclip.ico's artwork plus a red dot (bottom-right) for the
tray while capturing. Needs Pillow. Run after make-ico.ps1: `python assets/brand/make-recording-ico.py`."""
import io
import struct
from pathlib import Path

from PIL import Image, ImageDraw

BRAND = Path(__file__).parent
SIZES = (16, 20, 24, 32, 40, 48, 64)
SS = 8  # supersampling for the dot's edges

base = Image.open(BRAND / "zeroclip.ico")  # PIL loads the largest (256px) frame
base = base.convert("RGBA")

frames = []
for s in SIZES:
    img = base.resize((s, s), Image.LANCZOS)
    big = Image.new("RGBA", (s * SS, s * SS), (0, 0, 0, 0))
    d = ImageDraw.Draw(big)
    r = 0.2 * s * SS  # dot diameter = 40% of the icon
    ring = max(1.0, s / 16) * SS  # ~1px ring at 16px, grows slowly
    cx = cy = s * SS - r - 0.02 * s * SS
    d.ellipse((cx - r - ring, cy - r - ring, cx + r + ring, cy + r + ring), fill="#111111")
    d.ellipse((cx - r, cy - r, cx + r, cy + r), fill="#E5484D")
    img.alpha_composite(big.resize((s, s), Image.LANCZOS))
    buf = io.BytesIO()
    img.save(buf, "PNG")
    frames.append(buf.getvalue())

out = struct.pack("<HHH", 0, 1, len(frames))
offset = 6 + 16 * len(frames)
for s, data in zip(SIZES, frames):
    out += struct.pack("<BBBBHHII", s, s, 0, 0, 1, 32, len(data), offset)
    offset += len(data)
(BRAND / "zeroclip-recording.ico").write_bytes(out + b"".join(frames))

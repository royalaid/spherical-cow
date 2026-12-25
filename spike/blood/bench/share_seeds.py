"""Lets the Blood tool hit the Rust tool's seeds, so both snapshot the very same subvolume.

Snapshot time differs up to 3x between identical-content seeds, whichever tool built them, so separate
seeds would compare seeds rather than tools. Bucket, tree and fingerprint names already agree; only the
metadata file name differs.
"""
import json
import pathlib

for meta in pathlib.Path("/home/royal/.cache/cow-blood-spike/cache-rust").glob("*/*/meta.json"):
    (meta.parent / "meta").write_text(f"{json.loads(meta.read_text())['built_sec']}\n")
    print(meta.parent.name)

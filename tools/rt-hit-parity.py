#!/usr/bin/env python3
"""Compare paired guest-traversal and RayQuery replay results."""

import argparse
import json
import math
import sys
from pathlib import Path


IDS = ("instance", "geometry", "primitive")


def integer(value):
    return type(value) is int and value >= 0


def hit_ids(value):
    if not isinstance(value, dict) or not all(integer(value.get(k)) for k in IDS):
        raise ValueError("hit and candidate IDs must be nonnegative integers")
    return tuple(value[k] for k in IDS)


def read_capture(path):
    rays = {}
    with path.open(encoding="utf-8") as capture:
        for line_no, line in enumerate(capture, 1):
            try:
                row = json.loads(line)
                case, ray, mask = row["case"], row["ray"], row["mask"]
                if not isinstance(case, str) or not case or not integer(ray) or not integer(mask):
                    raise ValueError("expected a nonempty case and nonnegative ray and mask")
                key = (case, ray)
                if key in rays:
                    raise ValueError(f"duplicate ray {key!r}")
                hit = row["hit"]
                if hit is not None:
                    distance = hit.get("distance") if isinstance(hit, dict) else None
                    if type(distance) not in (int, float) or not math.isfinite(distance):
                        raise ValueError("hit distance must be a finite number")
                    hit = (*hit_ids(hit), distance)
                candidates = row["candidates"]
                if not isinstance(candidates, list):
                    raise ValueError("candidates must be an ordered list")
                events = []
                for candidate in candidates:
                    ids = hit_ids(candidate)
                    if type(candidate.get("accepted")) is not bool:
                        raise ValueError("candidate accepted must be a boolean")
                    events.append((*ids, candidate["accepted"]))
                rays[key] = (mask, hit, events)
            except (KeyError, TypeError, ValueError, OverflowError) as error:
                raise ValueError(f"{path}:{line_no}: {error}") from error
    if not rays:
        raise ValueError(f"{path}: capture has no rays")
    return rays


def differences(guest, native, tolerance):
    for key in sorted(guest.keys() | native.keys()):
        if key not in guest or key not in native:
            yield key, "missing guest ray" if key not in guest else "missing native ray"
            continue
        mask, hit, candidates = guest[key]
        other_mask, other_hit, other_candidates = native[key]
        if mask != other_mask:
            yield key, "instance mask"
        if candidates != other_candidates:
            yield key, "candidate IDs, acceptance or ordering"
        if (hit is None) != (other_hit is None):
            yield key, "hit/miss"
        if hit is not None and other_hit is not None:
            if hit[:3] != other_hit[:3]:
                yield key, "committed hit IDs"
            if not math.isclose(hit[3], other_hit[3], rel_tol=0, abs_tol=tolerance):
                yield key, "committed hit distance"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("guest", type=Path)
    parser.add_argument("native", type=Path)
    parser.add_argument("--distance-abs", type=float, default=0.0)
    args = parser.parse_args()
    if not math.isfinite(args.distance_abs) or args.distance_abs < 0:
        parser.error("--distance-abs must be finite and nonnegative")
    try:
        guest, native = read_capture(args.guest), read_capture(args.native)
    except (OSError, ValueError) as error:
        print(error, file=sys.stderr)
        return 2
    count = 0
    for key, reason in differences(guest, native, args.distance_abs):
        count += 1
        if count <= 30:
            print(f"{key!r}: {reason}")
    print(f"guest_rays={len(guest)} native_rays={len(native)} mismatches={count}")
    return int(count != 0)


if __name__ == "__main__":
    sys.exit(main())

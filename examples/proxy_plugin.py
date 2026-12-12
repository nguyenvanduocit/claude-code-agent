#!/usr/bin/env python3
"""Observe frame types without printing prompts or changing the wire data."""
import json
import sys

for line in sys.stdin:
    request = json.loads(line)
    frame = request["frame"]
    if isinstance(frame, dict):
        print(request["direction"], frame.get("type"), file=sys.stderr)
    print('{"action":"forward"}', flush=True)

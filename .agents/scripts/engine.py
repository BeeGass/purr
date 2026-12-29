#!/usr/bin/env python3
# dot-agent-managed
"""Compatibility entrypoint for legacy read-only command lines."""
import os
import sys
from pathlib import Path


def main(argv):
    if len(argv) < 2 or argv[1] not in ("ready", "preflight", "graph", "stale", "path", "dirty"):
        print("Usage: engine.py {ready|preflight|graph|stale|path|dirty} PLAN [TASK_ID]", file=sys.stderr)
        return 2
    args = argv[1:]
    if args[0] == "dirty":
        args[0] = "visible-dirty"
    lib = Path(__file__).resolve().with_name("lib.sh")
    os.execvp("bash", ["bash", "-c", 'source "$0"; agents_exec_trace "$@"', str(lib), *args])


if __name__ == "__main__":
    sys.exit(main(sys.argv))

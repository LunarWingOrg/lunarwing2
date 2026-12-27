#!/usr/bin/env -S python3 -I
"""Stand-in for the pinned parser. Only the fixture reads these marker files.

The interpreter is resolved through PATH, never through an absolute path: the
CI image (python:3.12-slim-bookworm) installs python3 at /usr/local/bin and has
no /usr/bin/python3, so an absolute interpreter made every simulated restart
fail with exit 127 before this process ever started.
"""

import os
from pathlib import Path
import sys
import time
import tomllib

if sys.argv[1:] != ["--config", "/proc/self/fd/3"]:
    sys.exit(1)

base = Path(os.environ["TEST_LOADER_DIR"])
mode = os.environ["TEST_LOADER_MODE"]
# Do not retain the operator's locks or output pipes.
os.closerange(4, 1024)
stream = open(sys.argv[2], "rb")
if "irc_listen" not in tomllib.load(stream):
    sys.exit(1)
if mode != "late":
    stream.close()
    (base / "closed").touch()
if mode == "unavailable":
    os.close(3)
elif mode == "wrong":
    # A different handle on the correct inode must not substitute for fd 3.
    os.dup(3)
    os.dup2(0, 3)
(base / "starting").write_text(str(os.getpid()))
(base / "starting").rename(base / "ready")
deadline = time.monotonic() + 90
while time.monotonic() < deadline and (base / "ready").exists():
    if not stream.closed and (base / "close").exists():
        stream.close()
        (base / "closed").touch()
    if (base / "stop").exists():
        (base / "stopped").touch()
        break
    time.sleep(0.01)

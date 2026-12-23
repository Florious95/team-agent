"""Scripted Claude for resume tests. It draws like Claude 2.1.354: a full-screen view with no
scroll history, a banner only on a fresh session, and the given screen on a resumed one.
Launches and submitted turns are logged beside this file. No model is involved.
"""
import json
import os
from pathlib import Path
import re
import signal
import sys
import tty

args = sys.argv[1:]
root = Path(__file__).resolve().parent
if "--version" in args:
    print("2.1.354 (Claude Code)")
    sys.exit(0)
if not sys.stdin.isatty():
    sys.exit(0)
signal.alarm(170)  # Bounded lifetime even if the owning test never cleans up.


def value(flag):
    return args[args.index(flag) + 1] if flag in args else None


def log(name, item):
    with (root / name).open("a") as out:
        out.write(json.dumps(item) + "\n")


resumed = value("--resume")
session = resumed or value("--session-id")
if session:
    # Claude keeps its transcript here, and a resume needs it to exist.
    home = Path(os.environ["HOME"], ".claude/projects", re.sub(r"[^a-zA-Z0-9]", "-", os.getcwd()))
    home.mkdir(parents=True, exist_ok=True)
    with (home / (session + ".jsonl")).open("a") as out:
        out.write(json.dumps({"sessionId": session, "type": "user", "cwd": os.getcwd()}) + "\n")

rule = "─" * 80
screen = (root / "resumed.txt").read_text() if resumed else f"Claude Code v2.1.354\n\n{rule}\n❯ \n{rule}"
tty.setraw(0)
view = screen.rstrip("\n").replace("\n", "\r\n")
os.write(1, ("\x1b[?1049h\x1b[?2004h\x1b[2J\x1b[H" + view).encode())
log("launches", {"resumed": resumed, "session": session})

pending = b""
while chunk := os.read(0, 65536):
    pending += chunk
    typed = re.sub(rb"\x1b\[200~.*?\x1b\[201~", b"", pending, flags=re.S)
    if b"\x1b[200~" not in typed and b"\r" in typed:  # Enter outside a paste submits.
        log("turns", pending.decode(errors="replace"))
        pending = b""

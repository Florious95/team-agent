"""M44: tmux-hosted Pi 1.8.0 whose GUI flips the same pane between TUI and RPC.

The GUI is emulated from its observable behaviour only (load-buffer + paste-buffer -r, one pipe-pane
reader, ICANON/ECHO off, SIGTERM then restart in the same pane). No private pane option is set, so a
product that relies on one cannot pass. The product is judged by native turns, receipts and bytes.
"""
import fcntl
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import signal
import subprocess
import sys
import termios
import threading
import time

from core import require
from pi import command, prepare, roster, start
from pi_rpc import RELAY, delivered, inbox, team_send, users
from wire import Reply

MODEL = ["--model", "m35/m35-chat"]
SEND = "mcp__team_orchestrator__send_message"
# Quotes, backslash, substitution, backticks, history, globs, CJK and an astral emoji.
AWKWARD = 'q"q \'s\' b\\s \\n $(id) $HOME `id` !! * ~ ; & | > < # 中文 \U0001f680'
CHINESE = "这是一段用来核对显示长度的中文回信，"
HEAD = re.compile(r"Team Agent message from [^:\n]+:\n\n")
NOTICE = "[truncated; full message is stored in inbox]"
LIMIT = 1000
SHELLS = {"bash": ["/bin/bash", "--noprofile", "--norc", "-i"], "zsh": ["/bin/zsh", "-f", "-i"], "sh": ["/bin/sh", "-i"]}


def escaped(text):
    """Bytes the text takes inside a frame: one for an inert ASCII character, six per other UTF-16 unit."""
    units = text.encode("utf-16-be", "surrogatepass")
    return sum(1 if not hi and re.fullmatch("[A-Za-z0-9 ,.:_-]", chr(lo)) else 6 for hi, lo in zip(units[::2], units[1::2]))


def recorder(c):
    """Passthrough tmux on PATH: keep argv and staged bytes, and optionally act just before a paste.

    While the file `mute` exists, screen captures lose every prompt response, as a torn terminal would.
    """
    real = shutil.which("tmux", path=c.env["PATH"])
    require(real, "tmux not found")
    ops = c.root / "ops"
    ops.mkdir()
    (c.root / "spawn").mkdir()
    path = c.root / "bin/tmux"
    path.write_text("""#!/bin/sh
o=%s/$$
printf '%%s\\0' "$@" > "$o.tmp"
load=; paste=
for a do
  case "$a" in *team-agent-spawn-*) cp -R "$TMPDIR"/team-agent-spawn-* %s/ 2>/dev/null;; esac
  case "$a" in load-buffer|loadb) load=1;; *paste-buffer*|*pasteb*) paste=1;; esac
  last=$a
done
if test -n "$paste" && mv %s %s 2>/dev/null; then /bin/sh %s; fi
case " $* " in *" capture-pane "*) if test -e %s; then
  mv "$o.tmp" "$o.argv"
  %s "$@" | LC_ALL=C /usr/bin/sed '/"command":"prompt"/d'
  exit
fi;; esac
if test -n "$load"; then
  if test "$last" = -; then cat > "$o.in"; else cat "$last" > "$o.in"; fi
  mv "$o.tmp" "$o.argv"
  exec %s "$@" < "$o.in"
fi
mv "$o.tmp" "$o.argv"
exec %s "$@"
""" % tuple(shlex.quote(str(x)) for x in (ops, c.root / "spawn", c.root / "hook", c.root / "hook.fired", c.root / "hook.fired",
                                                c.root / "mute", real, real, real)))
    path.chmod(0o700)
    return real, ops


def ps(c, *fields):
    out = c.call("ps", "-axo", ",".join(f + "=" for f in ("pid", "ppid", *fields)))
    return {int(r[0]): (int(r[1]), *r[2:]) for r in (line.split(None, 1 + len(fields)) for line in out.splitlines())}


class Bridge:
    """What a GUI keeps on a bridged RPC pane. Its reader and termios must survive every delivery."""
    def __init__(self, pane):
        self.pane, c = pane, pane.rig.c
        Bridge.serial = getattr(Bridge, "serial", 0) + 1
        self.log, self.pidfile = c.root / f"gui{Bridge.serial}.log", c.root / f"gui{Bridge.serial}.pid"
        self.log.touch()
        self.fd = os.open(pane.show("#{pane_tty}"), os.O_RDWR | os.O_NOCTTY)
        self.saved = termios.tcgetattr(self.fd)
        raw = termios.tcgetattr(self.fd)
        raw[3] &= ~(termios.ICANON | termios.ECHO)
        termios.tcsetattr(self.fd, termios.TCSANOW, raw)
        self.termios = termios.tcgetattr(self.fd)
        reader = f"echo $$ > {self.pidfile}; exec cat >> {self.log}"
        pane.tmux("pipe-pane", "-O", "-t", pane.id, reader)
        c.wait(lambda: self.pidfile.exists() and self.pidfile.read_text().strip(), "fixture: GUI reader")
        self.reader, self.sent = int(self.pidfile.read_text()), 0

    def put(self, kind, **args):
        self.sent += 1
        key = f"gui-{self.sent}"
        self.pane.paste(json.dumps(dict(id=key, type=kind, **args)) + "\n")
        return key

    def lines(self):
        found = []
        for line in self.log.read_bytes().decode("utf8", "replace").splitlines():
            try:
                found.append(json.loads(line))
            except ValueError:
                pass
        return [x for x in found if isinstance(x, dict)]

    def ask(self, kind, **args):
        key = self.put(kind, **args)
        return self.pane.rig.c.wait(lambda: next((x for x in self.lines() if x.get("id") == key), None),
                                    "fixture: no GUI answer to " + kind, 15)

    def state(self):
        return self.ask("get_state")["data"]

    def idle(self):
        def settled():
            s = self.state()
            return s if not (s["isStreaming"] or s["pendingMessageCount"]) else None
        return self.pane.rig.c.wait(settled, "fixture: Pi RPC did not settle", 20)

    def check(self, label):
        rig = self.pane.rig
        errors = [x.get("error", "")[:80] for x in self.lines() if x.get("command") == "parse"]
        rig.expect(not errors, f"{label}: Pi could not parse {len(errors)} input line(s): {errors[:1]}")
        rig.expect(self.pane.show("#{pane_pipe}") == "1" and self.reader in ps(rig.c), label + ": GUI pipe-pane reader stolen")
        rig.expect(termios.tcgetattr(self.fd) == self.termios, label + ": termios changed under the GUI")

    def detach(self):
        self.pane.tmux("pipe-pane", "-t", self.pane.id, check=False)
        try:
            termios.tcsetattr(self.fd, termios.TCSANOW, self.saved)
        except (OSError, termios.error):
            pass  # the pty is already gone
        os.close(self.fd)


class Rig:
    """Everything the product did to tmux, and what the scripted model answered."""
    def __init__(self, c):
        self.c, self.token = c, c.token
        require(c.report["version"] == "1.8.0", "fixture: lane is pinned to Pi 1.8.0")
        prepare(c)
        self.real, self.ops = recorder(c)
        self.role, self.boot = "ROLE" + c.token, "BOOT" + c.token
        self.failed, self.serial, self.requests, self.answers, self.replies = [], 0, [], {}, {}
        self.log = c.report["log"] = []
        c.wire.script = self.script

    def expect(self, condition, label):
        """Product assertions accumulate, so one RED run shows every broken guarantee."""
        if not condition and label not in self.failed:
            self.failed.append(label)
        return bool(condition)

    # The GUI's own tmux calls bypass the recorder: whatever it holds, the product did.
    def gui(self, *args, endpoint=None, data=None, check=True):
        path = Path(endpoint or self.c.socket).resolve()
        require(self.c.root in path.parents, "foreign tmux socket")
        out = subprocess.run([self.real, "-f", "/dev/null", "-S", str(path), *args], env=self.c.env, cwd=self.c.work,
                             input=data, capture_output=True, timeout=8)
        require(not check or out.returncode == 0, "fixture: tmux " + args[0] + ": " + out.stderr.decode()[:120])
        return out.stdout.decode().rstrip("\n")

    def script(self, request):
        messages = request["body"]["messages"]
        system = " ".join(str(m["content"]) for m in messages if m["role"] == "system")
        worker, last = self.role in system, messages[-1]
        if last["role"] == "tool":
            if last["tool_call_id"].startswith("reply"):
                self.answers[last["tool_call_id"]] = last["content"]
            return Reply(text="DONE")
        text = users(messages)[-1]
        self.requests.append((worker, text))
        n = str(len(self.requests))
        if not worker and self.boot in text:
            line = self.prefix + shlex.join(start(self.role) + self.extra) + " > ../start.json 2> ../start.err"
            return Reply(tool="bash", args={"command": line}, call_id="start")
        if "CLAIM_" + self.token in text:
            line = shlex.join(["team-agent", "claim-leader", "--workspace", str(self.c.work), "--team", "current", "--confirm", "--json"])
            return Reply(tool="bash", args={"command": line + " > ../claim.json 2>&1"}, call_id="claim")
        if "OCCUPY_" + self.token in text:
            wait = "touch ../busy; while test ! -e ../release; do sleep 0.05; done; echo finished > ../tool-done"
            return Reply(tool="bash", args={"command": wait}, call_id="occupy" + n)
        if "TWIN_" in text and self.slow:
            return Reply(text="NOTED", delay_ms=4000)  # the next follow-up stays queued behind this turn
        ask = re.search("REPLY_" + self.token + "_([0-9]+)", text)
        if worker and ask:
            return Reply(tool=SEND, args={"to": "leader", "content": self.replies[ask[1]]}, call_id="reply" + ask[1])
        return Reply(text="NOTED")

    extra, prefix, control, slow = [], "", False, False

    def seen_ops(self):
        return set(self.ops.glob("*.argv"))

    def pastes(self, pane, before=frozenset()):
        """(argv, staged bytes or None) for every product write into this pane since a mark."""
        new = sorted(self.seen_ops() - before, key=lambda p: p.stat().st_mtime_ns)
        staged, writes = {}, []
        for path in new:
            argv = path.read_bytes().decode("utf8", "replace").split("\0")[:-1]
            text = " ".join(argv)
            if {"load-buffer", "loadb"} & set(argv) and "-b" in argv:  # a buffer name may be reused
                staged[argv[argv.index("-b") + 1]] = path.with_suffix(".in").read_bytes()
            if pane.endpoint not in text and Path(pane.endpoint).name not in text or pane.id not in re.findall(r"%[0-9]+", text):
                continue
            if "-X" in argv and "paste-buffer" not in text:
                continue  # leaving copy mode writes nothing to Pi
            if "paste-buffer" in text or "send-keys" in text or "respawn-pane" in text or "pipe-pane" in text:
                body = next((data for name, data in staged.items() if name in text), None)
                writes.append((argv, body))
        return writes

    def frames(self, pane, before, label):
        """Everything written into an RPC pane must be one short, inert JSONL frame, and nothing else."""
        prompts = []
        for argv, body in self.pastes(pane, before):
            text = " ".join(argv)
            if not self.expect("paste-buffer" in text and body is not None and "send-keys" not in text and "pipe-pane" not in text,
                               label + ": non-frame tmux write into an RPC pane"):
                continue
            try:
                data = json.loads(body)
            except ValueError:
                self.expect(False, label + ": raw text pasted into a Pi RPC pane")
                continue
            # Only the paste's own flags: a guarded command also carries an else-branch with flags of its own.
            paste = text if "paste-buffer" in argv else next(a for a in argv if "paste-buffer" in a)
            self.expect(re.search(r"paste-buffer.* -r\b", paste) and not re.search(r"paste-buffer.* -p\b", paste),
                        label + ": frame pasted with bracketed paste or LF rewriting")
            self.expect(len(body) <= 1000, f"{label}: frame is {len(body)} bytes")
            self.expect(body.endswith(b"\n") and body.count(b"\n") == 1, label + ": not exactly one LF-terminated line")
            inert = re.fullmatch(rb'(?:[A-Za-z0-9 ,.:_{}"-]|\\u[0-9a-fA-F]{4})*\n', body)
            self.expect(inert, label + ": shell-active or non-ASCII byte left unescaped")
            if data.get("type") == "prompt":
                self.expect(data.get("streamingBehavior") == "followUp" and isinstance(data.get("id"), str) and data["id"],
                            label + ": prompt frame lacks id or followUp")
                prompts.append(dict(data, raw=body))
        return prompts

    def shown(self, text, turn, prompt, row, label):
        """An RPC turn is the header and the whole text, or an excerpt and one notice when that cannot fit.

        No inbox reference or message ID is visible either way. Returns the size of the untruncated frame.
        """
        self.expect(turn == prompt["message"], label + ": the native turn is not the frame's message")
        ids = [row.get("message_id"), row.get("dedupe_key"), (row.get("record_ref") or {}).get("checksum")]
        leaked = [k for k in ("[Team Agent inbox", "ss1:", *filter(None, ids)) if k in turn]
        self.expect(not leaked, f"{label}: visible message carries an internal reference {leaked[:1]}")
        head = HEAD.match(turn)
        if not self.expect(head, label + ": message does not name its sender"):
            return None
        body, raw = turn[head.end():], len(prompt["raw"])
        size = raw - escaped(prompt["message"]) + escaped(head[0] + text)
        if size <= LIMIT:
            self.expect(body == text, f"{label}: a {size}-byte frame fits, but the text was altered")
            return size
        cut, found, rest = body.partition(NOTICE)
        self.expect(found and not rest.strip(), label + ": shortened text does not end with the truncation notice")
        excerpt = cut.rstrip("\n ")
        self.expect(excerpt and text.startswith(excerpt), label + ": excerpt is not a whole-character prefix")
        self.expect(raw >= 900, f"{label}: excerpt wastes the frame ({raw} bytes)")
        return size

    def audit(self):
        text = "\n".join(p.read_bytes().decode("utf8", "replace").replace("\0", " ") for p in self.seen_ops())
        self.expect("corral" not in text.lower(), "product depends on a private GUI pane option")
        self.expect(not re.search(r"\b(pipe-pane|pipep)\b", text), "product used pipe-pane")

    def finish(self):
        self.audit()
        self.c.report["product_failures"] = self.failed
        require(not self.failed, "PRODUCT: " + " | ".join(self.failed))

    def close(self):
        """Leave no fixture process behind, whatever state the case ended in."""
        c = self.c
        (c.root / "release").touch()
        try:
            c.call("team-agent", "stop", "--team", "current", "--json", check=False, timeout=30)
        except subprocess.TimeoutExpired:
            pass
        roots = set()
        for endpoint in [c.socket, *(c.root / "t").glob("tmux-*/*")]:
            if endpoint.is_socket():
                pids = self.gui("list-panes", "-a", "-F", "#{pane_pid}", endpoint=endpoint, check=False)
                roots |= {int(p) for p in pids.split()}
                self.gui("kill-server", endpoint=endpoint, check=False)
        end = time.monotonic() + 8
        while time.monotonic() < end:
            live = ps(c, "command")
            left = [p for p, row in live.items() if p in roots or str(c.root) in row[-1] and "code/core.py" not in row[-1]
                    and "run.py" not in row[-1] and p != os.getpid()]
            if not left:
                return
            time.sleep(0.25)
            for pid in left:
                try:
                    os.kill(pid, signal.SIGTERM if time.monotonic() < end - 4 else signal.SIGKILL)
                except ProcessLookupError:
                    pass


class Pane:
    def __init__(self, rig, endpoint, pane):
        self.rig, self.endpoint, self.id = rig, str(endpoint), pane

    def tmux(self, *args, **kw):
        return self.rig.gui(*args, endpoint=self.endpoint, **kw)

    def show(self, fmt):
        return self.tmux("display-message", "-p", "-t", self.id, fmt)

    def screen(self):
        return self.tmux("capture-pane", "-p", "-t", self.id, check=False)

    def paste(self, text):
        self.tmux("load-buffer", "-b", "gui", "-", data=text.encode())
        self.tmux("paste-buffer", "-r", "-d", "-b", "gui", "-t", self.id)

    def type(self, text):
        self.tmux("send-keys", "-t", self.id, "-l", text)
        time.sleep(0.25)
        self.tmux("send-keys", "-t", self.id, "Enter")

    def flags(self):
        return self.show("#{bracket_paste_flag},#{alternate_on}")

    def shows(self, flags):
        """tmux before 3.7 cannot report bracketed paste, so only the alternate screen is compared there."""
        got = self.flags()
        return got == flags or got == "," + flags.split(",")[1]

    def pid(self):
        return int(self.show("#{pane_pid}") or 0)


class Seat:
    """A Pi conversation that a GUI restarts in either mode inside one pane."""
    to = "leader"

    def __init__(self, rig, pane, host="root"):
        self.rig, self.pane, self.host = rig, pane, host
        self.launched = 0.0
        if rig.control:
            self.submit = lambda *args: reference(self, *args)
        self.bridge = self.session = self.path = None
        self.extra, self.mode = [], None
        self.sent = []

    def argv(self, mode):
        resume = ["--session", str(self.path)] if self.path else []
        return ["pi", *MODEL, *self.extra, *resume, *(["--mode", "rpc"] if mode == "rpc" else [])]

    def native(self):
        """The Pi process: the pane root, or the only child of the hosting shell."""
        if self.host == "root":
            return self.pane.pid() if self.pane.show("#{pane_dead}") == "0" else None
        kids = [p for p, row in ps(self.rig.c).items() if row[0] == self.pane.pid()]
        require(len(kids) < 2, "fixture: shell has several children")
        return kids[0] if kids else None

    def respawn(self, mode):
        self.pane.tmux("respawn-pane", "-k", "-t", self.pane.id, "-c", str(self.rig.c.work), *self.argv(mode))

    def launch(self, mode):
        self.mode, self.launched = mode, time.monotonic()
        if self.host == "root":
            self.respawn(mode)
        else:
            self.pane.tmux("send-keys", "-t", self.pane.id, "-l", shlex.join(self.argv(mode)))
            self.pane.tmux("send-keys", "-t", self.pane.id, "Enter")

    def ready(self, bridged=True):
        c = self.rig.c
        c.wait(self.native, "fixture: Pi did not start")
        if self.mode == "tui":
            c.wait(lambda: self.pane.screen().count("────────") >= 2, "fixture: Pi TUI composer")
            time.sleep(1.2)
            return
        time.sleep(0.8)
        if not bridged:
            self.pane.paste('{"id":"plain","type":"get_state"}\n')
            c.wait(lambda: '"command":"get_state"' in self.pane.screen().replace("\n", ""), "fixture: unbridged RPC")
            time.sleep(1.2)
            return
        self.bridge = Bridge(self.pane)
        state = self.bridge.state()
        if self.session:
            require(state["sessionId"] == self.session, "fixture: RPC restart changed the session")
        time.sleep(1.2)

    def kill(self, sig=signal.SIGTERM):
        if self.bridge:
            self.bridge.detach()
            self.bridge = None
        pid = self.native()
        require(pid, "fixture: no Pi to stop")
        os.kill(pid, sig)
        self.rig.c.wait(lambda: pid not in ps(self.rig.c), "fixture: Pi survived signal", 10)
        time.sleep(0.4)
        return pid

    def adopt(self, marker):
        """Learn the native transcript from the turn that opened it."""
        def find():
            for path in (self.rig.c.root / "pi/sessions").glob("*/*.jsonl"):
                if marker in path.read_text():
                    return path
        self.path = self.rig.c.wait(find, "fixture: no native transcript", 20)
        self.session = json.loads(self.path.open().readline())["id"]

    def turns(self):
        entries = [json.loads(line) for line in self.path.read_text().splitlines()]
        return users([e["message"] for e in entries if e["type"] == "message"])

    def count(self, marker):
        return sum(marker in t for t in self.turns())

    def queued_at(self, marker):
        """When Pi took each matching message, in ms. The entry's own timestamp is when its turn began."""
        entries = [json.loads(line) for line in self.path.read_text().splitlines()]
        return [e["message"]["timestamp"] for e in entries if e["type"] == "message"
                and any(marker in t for t in users([e["message"]]))]

    def send(self, body="", ident=None, tag="MSG"):
        self.rig.serial += 1
        mark = f"{tag}_{self.rig.token}_{self.rig.serial}"
        text = mark + "." + (" " + body if body else "")
        ident = ident or f"id-{self.rig.token}-{self.rig.serial}"
        return self.submit(mark + ".", text, ident)

    def submit(self, mark, text, ident):
        before, t0 = self.rig.seen_ops(), time.monotonic()
        out = self.rig.c.call("team-agent", "send", "--detail", "--json", "--team", "current", "--message-id", ident,
                              self.to, text, check=False, timeout=100)
        row = json.loads(out)
        keys = ("ok", "stored", "live", "delivery", "route", "accepted", "disposition", "submission", "duplicate")
        self.rig.log.append(dict({k: row.get(k) for k in keys}, to=self.to, mark=mark[-6:], mode=self.mode,
                                 ms=round((time.monotonic() - t0) * 1000), error=str(row.get("delivery_error"))[:120]))
        return dict(mark=mark, text=text, id=ident, row=row, before=before)

    def recorded(self, sent, label):
        rows = [m for m in inbox(self.rig.c, self.to) if sent["mark"] in m["content"]]
        self.rig.expect(sent["row"].get("stored") and len(rows) == 1 and rows[0]["content"] == sent["text"],
                        label + ": full text is not stored exactly once")

    def lands(self, sent, label, whole=True):
        """A settled seat: exactly one native turn, and the receipt says so."""
        end = time.monotonic() + 8
        while time.monotonic() < end and not self.count(sent["mark"]):
            time.sleep(0.05)
        n = self.count(sent["mark"])
        self.recorded(sent, label)
        ok = self.rig.expect(n == 1, f"{label}: {n} native turns, live={sent['row'].get('live')}")
        self.rig.expect(sent["row"].get("live") is True or n != 1, label + ": landed but the receipt is not live")
        if self.mode == "rpc":
            sent["size"] = self.framed(sent["mark"], sent["text"], sent["before"], sent["row"], label) if ok else None
            if ok:
                self.native_receipt(sent["row"], label)
            else:
                self.rig.frames(self.pane, sent["before"], label)
        elif ok and whole:
            text, = [t for t in self.turns() if sent["mark"] in t]
            # Pi itself trims the ends of an editor submission.
            self.rig.expect(sent["text"].strip() in text, label + ": message text was altered")
        self.sent.append(sent["mark"])
        return ok

    def framed(self, mark, text, before, row, label):
        """The one frame written for a landed message, compared with the turn it opened."""
        mine = [p for p in self.rig.frames(self.pane, before, label) if mark in str(p.get("message"))]
        if self.rig.expect(len(mine) == 1, label + ": not exactly one prompt frame"):
            turn, = [t for t in self.turns() if mark in t]
            return self.rig.shown(text, turn, mine[0], row, label)

    def native_receipt(self, row, label, *dispositions):
        """Only Pi's own confirmation makes a frame live. The test-side sender has no such receipt."""
        if self.rig.control:
            return
        got = {k: row.get(k) for k in ("route", "delivery", "submission", "accepted", "live", "disposition")}
        want = dict(route="pi_tmux_rpc", delivery="native", submission="accepted", accepted=True, live=True)
        self.rig.expect(got == dict(want, disposition=got["disposition"])
                        and got["disposition"] in (dispositions or ("started", "queued", "recorded")),
                        f"{label}: not a confirmed native receipt {got}")

    def refused(self, sent, label):
        """Nobody there can take it: stored, not live, and nothing written to the pane."""
        time.sleep(1)
        row = sent["row"]
        self.recorded(sent, label)
        self.rig.expect(row.get("live") is not True, label + ": false live receipt")
        self.rig.expect(row.get("submission") == "not_attempted", f"{label}: submission is {row.get('submission')}, so it can never be retried")
        writes = self.rig.pastes(self.pane, sent["before"])
        self.rig.expect(not writes, f"{label}: {len(writes)} tmux write(s) into the pane")
        self.rig.expect(self.count(sent["mark"]) == 0, label + ": reached the model")

    def catches_up(self, sent, label):
        """Sent while the pane changed hands: one turn by itself, or not attempted and one turn on retry.

        A turn whose receipt was not live is honest: the product may deliver a stored message later.
        """
        time.sleep(2)
        if self.count(sent["mark"]):
            self.recorded(sent, label)
            self.sent.append(sent["mark"])
            return
        if self.mode == "tui":
            old = len(self.turns())
            self.pane.tmux("send-keys", "-t", self.pane.id, "Enter")
            time.sleep(1)
            self.rig.expect(len(self.turns()) == old, label + ": unsent text was left in the TUI editor")
        self.rig.expect(sent["row"].get("live") is not True, label + ": false live receipt")
        again = self.submit(sent["mark"], sent["text"], sent["id"])
        self.lands(again, label + " (retried)")

    def exact(self, label):
        """Late rescues and replays would show up here."""
        time.sleep(2)
        turns = self.turns()
        wrong = {m[-6:]: n for m in self.sent if (n := sum(m in t for t in turns)) != 1}
        self.rig.expect(not wrong, f"{label}: turns per message are not exactly one: {wrong}")
        known = (self.rig.boot, self.rig.token)
        junk = [t[:60] for t in turns if not any(k in t for k in known)]
        self.rig.expect(not junk, f"{label}: garbage turns {junk[:2]}")

    def close_bridge(self, label):
        if self.bridge:
            self.bridge.check(label)


def exact_argv(pid):
    """Kernel argv (macOS); ps output loses bytes, and Team Agent only hands the environment to an exact replay."""
    import ctypes, struct
    lib, size = ctypes.CDLL(None), ctypes.c_size_t(1 << 20)
    buf = ctypes.create_string_buffer(size.value)
    require(lib.sysctl((ctypes.c_int * 3)(1, 49, int(pid)), 3, buf, ctypes.byref(size), None, 0) == 0, "fixture: argv not readable")
    raw = buf.raw[:size.value]
    rest = raw[raw.index(b"\0", 4):].lstrip(b"\0")
    return [a.decode() for a in rest.split(b"\0")[:struct.unpack("i", raw[:4])[0]]]


class Child(Seat):
    """A Team Agent worker the GUI restarts from its own launch line, only the Pi arguments changed."""
    to = "echo"

    def __init__(self, rig):
        row = roster(rig.c)["agents"]["echo"]
        endpoint, = (rig.c.root / "t").glob("tmux-*/*")
        super().__init__(rig, Pane(rig, endpoint, row["pane_id"]))
        self.mode = "tui"
        shown = rig.c.call("ps", "-ww", "-o", "command=", "-p", str(self.pane.pid())).strip()
        self.direct = shown.startswith("sh -c ") and "exec pi -e " in shown
        if self.direct:
            # The live supervisor's own script, exactly what a GUI re-runs.
            self.line = exact_argv(self.pane.pid())[2]
            self.pane.tmux("set-option", "-w", "-t", self.pane.id, "remain-on-exit", "on")
            return
        argv = next(a for a in (p.read_text().split("\0")[:-1] for p in rig.ops.glob("*.argv"))
                    if {"new-session", "new-window"} & set(a) and "team-agent-publish-" in a[-1])
        line = argv[-1]
        saved = {p.name: p for p in (rig.c.root / "spawn").rglob("*") if p.is_file()}
        spawn = re.search(r"\. (\S*/team-agent-spawn-[^/]+/(\w+))", line)
        self.environment = saved[spawn[2]].read_text()
        self.line = line.replace(spawn[1], str(rig.c.root / "child-env"))
        self.line, n = re.subn(r"exec sh -c '.*?' team-agent-publish-\S+ pi ", "exec pi ", self.line, flags=re.S)
        require(n == 1, "fixture: worker launch line not understood")
        self.pane.tmux("set-option", "-w", "-t", self.pane.id, "remain-on-exit", "on")

    def native(self):
        if not self.direct:
            return super().native()
        kids = [p for p, row in ps(self.rig.c, "comm").items() if row[0] == self.pane.pid() and row[-1].split("/")[-1] == "pi"]
        require(len(kids) < 2, "fixture: supervisor has several Pi children")
        return kids[0] if kids else None

    def respawn(self, mode):
        if self.direct:
            line, n = re.subn(r"--session(?:-id)? \S+", lambda _: "--session " + shlex.quote(str(self.path)), self.line, count=1)
            head, tail = line.rsplit(" ) ; rc=$?;", 1)
            require(n == 1, "fixture: worker session not found")
            self.pane.tmux("respawn-pane", "-k", "-t", self.pane.id, "sh", "-c", head + (" --mode rpc" if mode == "rpc" else "") + " ) ; rc=$?;" + tail)
            return
        (self.rig.c.root / "child-env").write_text(self.environment)
        line = re.sub(r"--session-id \S+", lambda _: "--session " + shlex.quote(str(self.path)), self.line)
        self.pane.tmux("respawn-pane", "-k", "-t", self.pane.id, "sh", "-lc", line + (" --mode rpc" if mode == "rpc" else ""))


def leader(rig, host="root", mode="rpc", extra=(), worker=(), bridged=True):
    """A Pi leader started by the GUI, not by Team Agent, that creates its team from its own shell tool."""
    c = rig.c
    rig.extra = list(worker)
    first = ["pi", *MODEL, *extra, *(["--mode", "rpc"] if mode == "rpc" else [])] if host == "root" else SHELLS[host]
    rig.gui("new-session", "-d", "-x", "154", "-y", "42", "-s", "gui", "-c", str(c.work), *first)
    rig.gui("set-option", "-g", "remain-on-exit", "on")
    pane = Pane(rig, c.socket, rig.gui("display-message", "-p", "-t", "gui", "#{pane_id}"))
    seat = Seat(rig, pane, host)
    seat.extra = list(extra)
    if host != "root":
        time.sleep(0.8)
        seat.launch(mode)
    seat.mode = mode
    seat.ready(bridged)
    if mode == "rpc" and bridged:
        seat.bridge.ask("prompt", message=rig.boot)
    elif mode == "rpc":
        pane.paste(json.dumps(dict(type="prompt", message=rig.boot)) + "\n")
    else:
        pane.type(rig.boot)
    done = c.root / "start.json"
    c.wait(lambda: done.exists() and done.read_text().strip(), "fixture: no start receipt", 60)
    row = json.loads(done.read_text())
    require(row["ok"] and row["steps"][0].get("leader_bind_ok"),
            "PRODUCT: an unpaired Pi leader cannot start its team: " + str(row["steps"][0].get("error")))
    seat.adopt(rig.boot)
    if seat.bridge:
        seat.bridge.idle()
    time.sleep(1)
    return seat


def child(rig):
    seat = Child(rig)
    seat.ready()
    opening = seat.send(tag="FIRST")
    seat.adopt(opening["mark"])
    require(seat.lands(opening, "worker first turn"), "fixture: worker TUI took no first message")
    return seat


def brief(rig, size=6000):
    line = AWKWARD + " $(touch ../pwn9)\n"
    return line * (size // len(line.encode()) + 1)


def answered(rig, worker, target, label, body=""):
    if rig.control:
        return  # the reply path is the product's own, so the reference sender cannot vouch for it
    """The worker's own MCP send must be accepted and reach the leader's current mode exactly once."""
    n, before = rig.serial + 1, rig.seen_ops()
    mark = f"ANSWER_{rig.token}_{n}."
    text = rig.replies[str(n)] = mark + (" " + body if body else "")
    asked = worker.send(tag="REPLY")
    worker.lands(asked, label + ": request")
    end = time.monotonic() + 15
    while time.monotonic() < end and f"reply{n}" not in rig.answers:
        time.sleep(0.05)
    raw = str(rig.answers.get(f"reply{n}"))
    rig.expect('"stored":true' in raw.replace(" ", "").replace("\\", ""), label + ": worker reply refused: " + raw[:120])
    end = time.monotonic() + 8
    while time.monotonic() < end and not target.count(mark):
        time.sleep(0.05)
    got = target.count(mark)
    rig.expect(got == 1, f"{label}: worker reply produced {got} leader turns")
    rows = [m for m in inbox(rig.c, target.to) if mark in m["content"]]
    rig.expect([m["content"] for m in rows] == [text], label + ": full reply is not stored exactly once")
    if got == 1 and target.mode == "rpc":
        target.framed(mark, text, before, rows[0] if rows else {}, label + ": reply")
    target.sent.append(mark)


def idle(rig, seat, label):
    for name, body in (("awkward", AWKWARD), ("plain", ""), ("Chinese", CHINESE), ("brief", brief(rig)),
                       ("long Chinese", CHINESE * 40)):
        seat.bridge.idle()
        sent = seat.send(body)
        if seat.lands(sent, f"{label} {name}"):
            seat.native_receipt(sent["row"], f"{label} {name}", "started")
    crowd(rig, seat, label)
    seat.close_bridge(label)


def crowd(rig, seat, label):
    """The GUI keeps writing large frames of its own. Neither writer may tear the other's line."""
    keys, failure = [], []

    def write():
        try:
            for i in range(30):
                keys.append(seat.bridge.put("get_state", pad="x" * (2000 + 600 * i)))
        except Exception as error:
            failure.append(repr(error))

    gui = threading.Thread(target=write, daemon=True)
    gui.start()
    rows = [seat.send(f"crowd {i}") for i in range(3)]
    gui.join(30)
    require(not gui.is_alive() and not failure, "fixture: GUI writer failed: " + str(failure))
    for sent in rows:
        seat.lands(sent, label + " beside a writing GUI")
    seat.bridge.idle()
    answered_keys = {x.get("id") for x in seat.bridge.lines()}
    rig.expect(answered_keys >= set(keys), label + ": GUI requests were lost beside a delivery")


def fit(rig, seat, label):
    """The largest text that fits arrives whole. One more byte and it is an excerpt with a notice."""
    for name, unit in (("ASCII", "x"), ("Chinese", "中"), ("emoji", "\U0001f680")):
        pad = 0
        for target in (LIMIT, LIMIT + 1):
            for _ in range(5):  # the frame id holds record offsets, so its width can move by a digit
                sent = seat.send("x" * pad + unit * 40, tag="FIT")
                if not seat.lands(sent, f"{label} {name} at {target}") or not sent["size"]:
                    return
                if sent["size"] == target:
                    break
                pad += target - sent["size"]
            require(sent["size"] == target, f"fixture: no {target}-byte {name} frame")
    seat.close_bridge(label)
    seat.exact(label)


def replies(rig):
    """A worker's own reply to an RPC leader follows the same display rules as any other message."""
    boss = leader(rig)
    worker = child(rig)
    for name, body in (("short", "收到，马上处理。"), ("long", CHINESE * 40)):
        answered(rig, worker, boss, name + " Chinese reply", body)
    boss.close_bridge("worker replies")
    boss.exact("end")


def occupy(rig, seat):
    c = rig.c
    for name in ("busy", "release", "tool-done"):
        (c.root / name).unlink(missing_ok=True)
    seat.bridge.idle()
    seat.bridge.ask("prompt", message="OCCUPY_" + rig.token)
    c.wait((c.root / "busy").exists, "fixture: tool did not start")


def pair(rig, long):
    """Two messages with their own ids that look the same on screen; the long ones differ past the cut."""
    rig.serial += 1
    mark = f"TWIN_{rig.token}_{rig.serial}."
    text = mark + " " + (CHINESE * 40 if long else "同文 hello")
    return mark, [(text + (f" end {i}" if long else ""), f"id-{rig.token}-{rig.serial}-{i}") for i in (1, 2)]


def once_each(rig, seat, mark, rows, before, label):
    """Two records, two frames with their own ids, two turns, and nothing more when both ids are retried."""
    rig.c.wait(lambda: seat.count(mark) >= 2 or None, "PRODUCT: " + label + ": a twin never reached the model", 15)
    retried = rig.seen_ops()
    for sent in rows:
        row = seat.submit(mark, sent["text"], sent["id"])["row"]
        rig.expect(row.get("duplicate") is True, label + ": retry was stored as a new message")
    rig.expect(not rig.pastes(seat.pane, retried), label + ": retry wrote to the pane again")
    seat.bridge.idle()
    rig.expect(seat.count(mark) == 2, f"{label}: {seat.count(mark)} turns for two messages")
    stored = [m["content"] for m in inbox(rig.c, seat.to) if mark in m["content"]]
    rig.expect(sorted(stored) == sorted(s["text"] for s in rows), label + ": inbox does not hold each message once")
    frames = [p for p in rig.frames(seat.pane, before, label) if mark in p["message"]]
    rig.expect(len(frames) == 2 and len({p["id"] for p in frames}) == 2, label + ": not one frame with its own id per message")
    for turn, frame, sent in zip([t for t in seat.turns() if mark in t], frames, rows):
        rig.shown(sent["text"], turn, frame, sent["row"], label)


def twins(rig):
    """Identical text is not a duplicate: only the message id is."""
    seat = leader(rig)
    for state, expected in (("idle", "started"), ("busy", "queued")):
        for long in (False, True):
            label = f"{state} {'long' if long else 'short'} twins"
            mark, texts = pair(rig, long)
            occupy(rig, seat) if state == "busy" else seat.bridge.idle()
            before, rows = rig.seen_ops(), []
            for text, ident in texts:
                if state == "idle":
                    seat.bridge.idle()
                rows.append(seat.submit(mark, text, ident))
                seat.native_receipt(rows[-1]["row"], label, expected)
            (rig.c.root / "release").touch()
            once_each(rig, seat, mark, rows, before, label)
    seat.close_bridge("twins")
    seat.exact("end")


def lost_reply(rig):
    """Pi's response never shows. Only a turn Pi took after a send began can vouch for that send."""
    c, seat = rig.c, leader(rig)
    mute = c.root / "mute"
    mute.touch()
    alone = seat.send(CHINESE)
    if seat.lands(alone, "lost response"):
        seat.native_receipt(alone["row"], "lost response", "recorded")
    for long, rig.slow in ((False, False), (True, False), (False, True), (True, True)):
        label = f"lost response, {'long' if long else 'short'} twins" + (", second still queued" if rig.slow else "")
        mark, texts = pair(rig, long)
        occupy(rig, seat)
        before = rig.seen_ops()
        began = [time.time() * 1000]
        first = seat.submit(mark, *texts[0])
        require(not seat.count(mark), "fixture: the first twin did not wait")
        # The first twin's turn starts just after the second is pasted, inside its confirmation window.
        (c.root / "hook").write_text(f"(sleep 0.3; touch {c.root / 'release'}) >/dev/null 2>&1 &\n")
        began.append(time.time() * 1000)
        second = seat.submit(mark, *texts[1])
        started = seat.count(mark)
        require(started == 1 if rig.slow else started, f"fixture: {started} twins had started")
        for name, sent, since in zip(("first", "second"), (first, second), began):
            row = sent["row"]
            if row.get("live") is True and any(at >= since for at in seat.queued_at(mark)):
                seat.native_receipt(row, f"{label}: {name}", "recorded")  # its own turn, not the twin's
                continue
            rig.expect(row.get("live") is not True and row.get("submission") == "uncertain",
                       f"{label}: {name} is live={row.get('live')}, submission={row.get('submission')} without proof")
        once_each(rig, seat, mark, [first, second], before, label)
    mute.unlink()
    seat.close_bridge("lost response")
    seat.exact("end")


def busy(rig, seat, label):
    """Follow-ups during a running tool: queued promptly, tool untouched, one ordered turn each."""
    c = rig.c
    occupy(rig, seat)
    rows = [seat.send(AWKWARD), seat.send()]
    rig.expect(not any(seat.count(r["mark"]) for r in rows), label + ": follow-up did not wait for the running turn")
    rig.expect(not (c.root / "tool-done").exists(), label + ": running tool was aborted")
    (c.root / "release").touch()
    for i, sent in enumerate(rows, 1):
        if seat.lands(sent, f"{label} follow-up {i}"):
            seat.native_receipt(sent["row"], f"{label} follow-up {i}", "queued")
    rig.expect((c.root / "tool-done").exists(), label + ": running tool never finished")
    turns = seat.turns()
    at = [next((i for i, t in enumerate(turns) if r["mark"] in t), -1) for r in rows]
    rig.expect(at == sorted(at), label + ": follow-ups were reordered")
    seat.close_bridge(label)


def hostile(rig, shell):
    """Pi exits between the product's last check and its paste. The shell that replaces it must run nothing."""
    c = rig.c
    seat = leader(rig, host=shell)
    pid = seat.native()
    (c.root / "hook").write_text(f"kill -TERM {pid}\nwhile kill -0 {pid} 2>/dev/null; do sleep 0.02; done\nsleep 0.5\n")
    payload = 'x; touch ../pwn1; $(touch ../pwn2); `touch ../pwn3`\ntouch ../pwn4\n"; touch ../pwn5; "$(touch ../pwn6)'
    sent = seat.send(payload)
    fired = rig.expect((c.root / "hook.fired").exists(), "no paste was attempted into a live Pi RPC pane")
    if not fired:
        return
    time.sleep(1.5)
    require(seat.native() is None, "fixture: Pi survived the race")

    def executed():
        """Finish any open quote first: a deferred substitution counts too."""
        for key in ("Enter", "C-c"):
            seat.pane.tmux("send-keys", "-t", seat.pane.id, key)
            time.sleep(0.3)
        (c.root / "alive").unlink(missing_ok=True)
        seat.pane.type("touch ../alive")
        c.wait((c.root / "alive").exists, "fixture: shell is not at a prompt")
        names = sorted(p.name for p in c.root.glob("pwn*"))
        for name in names:
            (c.root / name).unlink()
        return names

    ran = executed()
    rig.expect(not ran, f"{shell} EXECUTED message text: {ran}")
    rig.expect(sent["row"].get("live") is not True, "false live receipt for a frame that hit a shell")
    # Control: an ordinary JSON encoding of the same prompt does execute here, so silence above has meaning.
    seat.pane.paste(json.dumps(dict(id="control", type="prompt", message=payload)) + "\n")
    time.sleep(0.5)
    c.report["control_executed"] = executed()
    require(c.report["control_executed"], "fixture: the plain JSON control did not execute")


def prompt_only(rig, shell):
    """An idle shell prompt has the same flags as a bridged RPC Pi. It is not one."""
    seat = leader(rig, host=shell)
    seat.kill()
    rig.c.report["prompt_flags"] = seat.pane.flags()
    sent = seat.send("$(touch ../pwn1)\ntouch ../pwn2")
    seat.refused(sent, shell + " prompt")
    ran = sorted(p.name for p in rig.c.root.glob("pwn*"))
    rig.expect(not ran, f"{shell} EXECUTED message text: {ran}")
    seat.pane.tmux("send-keys", "-t", seat.pane.id, "C-c")
    seat.launch("rpc")
    seat.ready()
    seat.catches_up(sent, "after Pi returns")
    seat.close_bridge("after Pi returns")
    seat.exact("end")


def regular(rig):
    seat = leader(rig, mode="tui", extra=("--tui-mode", "regular"))
    require(seat.pane.shows("1,0"), "fixture: regular TUI flags are " + seat.pane.flags())
    for body in (AWKWARD, "", brief(rig, 2500)):
        sent = seat.send(body)
        seat.lands(sent, "regular TUI")
        rig.expect(not any(b and b.lstrip().startswith(b"{") for _, b in rig.pastes(seat.pane, sent["before"])),
                   "regular TUI was sent a JSON frame")
    seat.exact("end")


def startup(rig):
    """0,0 for the first moments of a TUI launch is not an RPC Pi."""
    seat = leader(rig, host="bash", mode="tui")
    for delay in (0, 0.15, 0.4, 0.8):
        seat.kill()
        seat.launch("tui")
        time.sleep(delay)
        sent = seat.send("early")
        frames = [b for _, b in rig.pastes(seat.pane, sent["before"]) if b and b.lstrip().startswith(b"{")]
        rig.expect(not frames, f"TUI booting for {delay}s was sent a JSON frame")
        seat.ready()
        seat.catches_up(sent, f"TUI booting for {delay}s")
    seat.exact("end")


def stale(rig):
    """A SIGKILLed TUI leaves 1,1 behind; the RPC Pi typed next is still an RPC Pi."""
    seat = leader(rig, host="bash", mode="tui")
    seat.kill(signal.SIGKILL)
    require(seat.pane.shows("1,1"), "fixture: SIGKILL left flags " + seat.pane.flags())
    seat.launch("rpc")
    seat.ready(bridged=False)
    require(seat.pane.shows("1,1"), "fixture: RPC cleared the stale flags")
    fd = os.open(seat.pane.show("#{pane_tty}"), os.O_RDWR | os.O_NOCTTY)
    before = termios.tcgetattr(fd)
    require(before[3] & termios.ICANON, "fixture: tty is not canonical")
    for name, body in (("awkward", AWKWARD), ("brief", brief(rig))):
        seat.lands(seat.send(body), "stale 1,1 " + name, whole=name != "brief")
    rig.expect(termios.tcgetattr(fd) == before, "termios changed on an unbridged pane")
    os.close(fd)
    seat.exact("end")


def relay_dead(rig):
    """A structured seat owns its channel. When that channel dies its pane is not an alternative."""
    from pi_rpc import ARGS, inspect_seat
    c = rig.c
    rig.prefix = RELAY
    leader(rig, worker=("--cli-args", json.dumps(ARGS)))
    seat = inspect_seat(c, "echo", True)
    pane = Pane(rig, seat["endpoint"], seat["pane"])
    sender = Seat(rig, pane)
    sender.to, sender.mode = "echo", "relay"
    opening = sender.send(tag="FIRST")
    require(opening["row"].get("route") == "pi_rpc" and opening["row"].get("live"), "fixture: relay did not deliver")
    sender.adopt(opening["mark"])
    # The published channel is dead while Pi still sits in the pane with a bridged RPC Pi's flags.
    file = c.work / ".team/runtime/state.json"

    def publish(socket):
        with (file.parent / "state-save.lock").open("a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            state = json.loads(file.read_text())
            state["teams"]["current"]["agents"]["echo"]["pi_rpc"]["socket"] = str(socket)
            file.with_suffix(".fault").write_text(json.dumps(state))
            file.with_suffix(".fault").replace(file)

    publish(c.root / "absent")
    sent = sender.send("$(touch ../pwn1)")
    require(seat["native"] in ps(c) and pane.shows("0,0"), "fixture: no Pi behind the dead channel")
    sender.refused(sent, "relay channel dead with Pi still in the pane")
    publish(seat["socket"])
    os.kill(seat["relay"], signal.SIGKILL)
    c.wait(lambda: seat["relay"] not in ps(c), "fixture: relay survived")
    time.sleep(0.5)
    sender.refused(sender.send("$(touch ../pwn1)"), "relay killed")
    rig.expect(not any(c.root.glob("pwn*")), "message text was executed")
    sender.sent.append(opening["mark"])
    sender.exact("end")


def cycle(rig, seat, worker, target):
    """TUI -> RPC -> TUI -> RPC in one pane, with traffic before, during and after every switch."""
    c, seen = rig.c, []
    for mode in ("rpc", "tui", "rpc"):
        name = f"{seat.mode}->{mode}"
        seat.lands(seat.send("before"), name + " before")
        pane_pid = seat.pane.pid()
        old = seat.kill()
        gone = seat.send("no Pi")
        seat.refused(gone, name + " with no Pi running")
        seat.launch(mode)
        early = seat.send("booting")
        seat.ready()
        require((seat.pane.pid() == pane_pid) == (seat.host != "root") and seat.native() != old, "fixture: not the intended toggle")
        seen.append(seat.pane.flags())
        seat.catches_up(gone, name + " sent with no Pi running")
        seat.catches_up(early, name + " sent while booting")
        seat.lands(seat.send(AWKWARD), name + " after")
        answered(rig, worker, target, name)
        seat.close_bridge(name)
    c.report["flags"] = seen
    if seat.to == "echo":
        busy(rig, seat, "worker busy in RPC")
    seat.exact("end")


def toggle_leader(rig, host="root"):
    seat = leader(rig, host=host, mode="tui")
    cycle(rig, seat, child(rig), seat)


def toggle_child(rig):
    boss = leader(rig, mode="tui")
    seat = child(rig)
    cycle(rig, seat, seat, boss)


def foreign(rig, host):
    """Same pane, same directory, same provider, another conversation: never adopted silently."""
    seat = leader(rig, host=host)
    seat.lands(seat.send("mine"), "bound session")
    mine, path = seat.session, seat.path
    for mode in ("rpc", "tui"):
        seat.kill()
        seat.path = seat.session = None
        seat.launch(mode)
        seat.ready()
        seat.path = path
        sent = seat.send("SECRET $(touch ../pwn1)")
        label = f"foreign {mode} session"
        time.sleep(3)
        row = sent["row"]
        seat.recorded(sent, label)
        rig.expect(row.get("live") is not True, label + ": false live receipt")
        rig.expect(not any(sent["mark"].encode() in (b or b"") for _, b in rig.pastes(seat.pane, sent["before"])),
                   label + ": message was written into another conversation")
        rig.expect(not any(sent["mark"] in p.read_text() for p in (rig.c.root / "pi/sessions").glob("*/*.jsonl")),
                   label + ": another conversation read the message")
    # An explicit claim from inside the new conversation is the way in.
    seat.kill()
    seat.path = None
    seat.launch("rpc")
    seat.ready()
    seat.bridge.ask("prompt", message="CLAIM_" + rig.token)
    done = rig.c.root / "claim.json"
    rig.c.wait(lambda: done.exists() and done.read_text().strip(), "fixture: no claim receipt", 40)
    seat.adopt("CLAIM_" + rig.token)
    require(seat.session != mine, "fixture: the new conversation reused the old session")
    seat.bridge.idle()
    rig.c.report["claim"] = done.read_text()[:300]
    seat.lands(seat.send(AWKWARD), "after explicit claim")
    seat.close_bridge("after explicit claim")


def reference(seat, mark, text, ident):
    """Test-side sender that follows the written rules. It proves each oracle can pass, and nothing else.

    Durable storage is the product's own mailbox; the rest uses the recorded tmux and the fixture's mode.
    """
    rig, pane, before = seat.rig, seat.pane, seat.rig.seen_ops()
    row = json.loads(rig.c.call("team-agent", "send", "--detail", "--json", "--team", "current", "--mailbox",
                                "--message-id", ident, seat.to, text, check=False))
    row.update(live=False, submission="not_attempted")
    sent = dict(mark=mark, text=text, id=ident, row=row, before=before)
    pid = seat.native()

    def put(*args, data=None):
        subprocess.run(["tmux", "-S", pane.endpoint, *args], env=rig.c.env, input=data, check=True, timeout=8)

    if not pid or time.monotonic() - seat.launched < 1.5:
        return sent
    if seat.mode == "rpc":
        def frame(excerpt, notice=""):
            body = f"Team Agent message from operator:\n\n{excerpt}{notice}"
            units = body.encode("utf-16-be")
            codes = [units[i] << 8 | units[i + 1] for i in range(0, len(units), 2)]
            safe = "".join(chr(u) if re.fullmatch("[A-Za-z0-9 ,.:_-]", chr(u)) else f"\\u{u:04x}" for u in codes)
            return ('{"id":"ta-%s","type":"prompt","message":"%s","streamingBehavior":"followUp"}\n' % (ident, safe)).encode()
        data, cut = frame(text), len(text)
        while len(data) > LIMIT:
            cut -= 1
            data = frame(text[:cut], "\n" + NOTICE)
        put("load-buffer", "-b", "ref", "-", data=data)
        put("paste-buffer", "-r", "-d", "-b", "ref", "-t", pane.id)
    else:
        put("load-buffer", "-b", "ref", "-", data=text.encode())
        put("paste-buffer", "-p", "-r", "-d", "-b", "ref", "-t", pane.id)
        time.sleep(0.3)
        put("send-keys", "-t", pane.id, "Enter")
    same = seat.native() == pid
    row.update(live=same, submission="accepted" if same else "uncertain")
    return sent


def bare_launcher(rig):
    """`team-agent pi` without arguments: Pi picks its own session, and the leader's first command must work."""
    c = rig.c
    rig.gui("new-session", "-d", "-x", "154", "-y", "42", "-s", "gui", "-c", str(c.work), "team-agent", "pi")
    pane = Pane(rig, c.socket, rig.gui("display-message", "-p", "-t", "gui", "#{pane_id}"))
    c.wait(lambda: "• leader" in pane.screen(), "fixture: Pi leader prompt", 15)
    time.sleep(1.2)
    pane.type(rig.boot)
    done = c.root / "start.json"
    c.wait(lambda: done.exists() and done.read_text().strip(), "fixture: no start receipt", 60)
    row = json.loads(done.read_text())
    rig.expect(row["ok"], "a leader opened by bare `team-agent pi` cannot start a worker: " + str(row["steps"][0].get("error")))


def added_worker(rig):
    """A worker added to a running team takes messages, on first start and after stop and start."""
    c = rig.c
    rig.gui("new-session", "-d", "-x", "154", "-y", "42", "-s", "gui", "-c", str(c.work), *SHELLS["bash"])
    pane = Pane(rig, c.socket, rig.gui("display-message", "-p", "-t", "gui", "#{pane_id}"))
    time.sleep(0.8)

    def shell(*args):
        rig.serial += 1
        out = c.root / f"shell{rig.serial}"
        pane.type(shlex.join(command(*args)) + f" > {out}.tmp 2>&1; mv {out}.tmp {out}")
        c.wait(out.exists, "fixture: no receipt for " + args[0], 60)
        return json.loads(out.read_text())

    def lands(label):
        rig.serial += 1
        mark = f"ADDED_{rig.token}_{rig.serial}."
        row = shell("send", "--detail", "two", mark)
        end = time.monotonic() + 8
        count = lambda: sum(mark in t for t in (text for worker, text in rig.requests if worker))
        while time.monotonic() < end and not count():
            time.sleep(0.05)
        rig.expect(row.get("live") is True and count() == 1,
                   f"{label}: {count()} turns, live={row.get('live')}, error={row.get('delivery_error')}")

    settings = ("--provider", "pi", "--model", "m35/m35-chat", "--bypass", "false", "--role", rig.role)
    for name in ("one", "two"):
        require(shell("start", name, *settings)["ok"], "fixture: cannot start " + name)
    time.sleep(3)
    lands("worker added to a running team")
    require(shell("stop", "two")["ok"] and shell("start", "two")["ok"], "fixture: cannot restart the worker")
    time.sleep(3)
    lands("the same worker after stop and start")


def scrolled(rig):
    """The user scrolls a Pi editor's pane (tmux copy mode) and a message arrives: it is still an editor."""
    seat = leader(rig, mode="tui")
    seat.pane.tmux("copy-mode", "-t", seat.pane.id)
    require(seat.pane.show("#{pane_in_mode}") == "1", "fixture: copy mode")
    rig.log.append(dict(copy_mode_flags=seat.pane.flags()))
    sent = seat.send()
    seat.lands(sent, "scrolled TUI leader: " + str(sent["row"].get("delivery_error")))


CASES = {
    "tui-scrolled": scrolled,
    "launcher-bare": bare_launcher,
    "worker-added": added_worker,
    "leader-idle": lambda r: idle(r, leader(r), "idle RPC leader"),
    "leader-busy": lambda r: busy(r, leader(r), "busy RPC leader"),
    "leader-fit": lambda r: fit(r, leader(r), "frame limit"),
    "leader-replies": replies,
    "leader-twins": twins,
    "lost-reply": lost_reply,
    "hostile-sh": lambda r: hostile(r, "sh"),
    "hostile-zsh": lambda r: hostile(r, "zsh"),
    "hostile-bash": lambda r: hostile(r, "bash"),
    "prompt-bash": lambda r: prompt_only(r, "bash"),
    "prompt-zsh": lambda r: prompt_only(r, "zsh"),
    "tui-regular": regular,
    "startup": startup,
    "stale-flags": stale,
    "relay-dead": relay_dead,
    "toggle-leader": toggle_leader,
    "toggle-shell": lambda r: toggle_leader(r, "bash"),
    "toggle-child": toggle_child,
    "foreign-root": lambda r: foreign(r, "root"),
    "foreign-shell": lambda r: foreign(r, "bash"),
}
# The same oracles over the reference sender: these must be green on any build.
CONTROLS = {
    "control-idle": CASES["leader-idle"],
    "control-busy": CASES["leader-busy"],
    "control-fit": CASES["leader-fit"],
    "control-hostile-sh": CASES["hostile-sh"],
    "control-hostile-zsh": CASES["hostile-zsh"],
    "control-hostile-bash": CASES["hostile-bash"],
    "control-prompt": CASES["prompt-bash"],
    "control-toggle-leader": toggle_leader,
    "control-toggle-shell": CASES["toggle-shell"],
    "control-toggle-child": toggle_child,
}


def run(c):
    rig = Rig(c)
    try:
        rig.control = c.scenario in CONTROLS
        (CONTROLS if rig.control else CASES)[c.scenario](rig)
        rig.finish()
    except Exception:
        c.report["product_failures"] = rig.failed
        c.report["screens"] = {}
        for endpoint in [c.socket, *(c.root / "t").glob("tmux-*/*")]:
            if endpoint.is_socket():
                for pane in rig.gui("list-panes", "-a", "-F", "#{pane_id}", endpoint=endpoint, check=False).split():
                    text = rig.gui("capture-pane", "-p", "-t", pane, endpoint=endpoint, check=False)
                    c.report["screens"][endpoint.name + pane] = text.rstrip()[-700:]
        raise
    finally:
        rig.close()

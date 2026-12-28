"""M75: what `leaders` and `locate` put into the caller's context. Imported only by the preflighted sandbox driver.

A real Pi leader runs each command with its own bash tool. The verdict is taken from the tool result inside
the next model request, because that is the context the caller pays for; CLI stdout alone is not enough.

- `leaders`: one conversation leads three teams and another leads one. With 1300 registrations of deleted
  temporary workspaces and 63 other stale entries, `--all` must refuse in at most 8192 bytes and name a search that
  works. Starting a fourth team sweeps exactly the 1300, and `--all` must still refuse on what is left.
- `locate`: a stopped seat and a finished team are counted, a killed seat is listed, one conversation is one leader.
  A finished team too large to print never blocks the default answer. A hidden seat starts again and answers.

Product results accumulate in `failures` (error `product: ...`). Any other error is a fixture fault and proves nothing.
"""
import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import signal
import time

from core import require
from pi import prepare
from wire import Reply

NATIVE = "pi"
DIRS = ("other", "dead", "epoch", "gone")
LIMIT = 8192
TEMPORARY, VOLUMES = 1300, 60
MODEL = "m35/m35-chat"


def words(content):
    return content if isinstance(content, str) else "".join(block.get("text", "") for block in content)


class Seen:
    """One tool result exactly as the model received it."""
    def __init__(self, raw):
        self.raw, self.size = raw, len(raw.encode())
        match = re.fullmatch(r"(.*?)\s*Command exited with code (\d+)\s*", raw, re.S)
        self.body, self.code = (match[1], int(match[2])) if match else (raw.strip(), 0)
        try:
            doc = json.loads(self.body)
        except ValueError:
            doc = None
        self.doc = doc if isinstance(doc, dict) else {}

    def __str__(self):
        return f"exit {self.code}, {self.size} bytes in the model request, {self.body[:160]!r}"


class Lane:
    def __init__(self, c):
        self.c, self.failures = c, []
        self.commands, self.results, self.turns, self.answers = {}, {}, [], {}
        c.report.update(campaign=c.token, failures=self.failures, sizes={})
        c.wire.script = self.script

    def expect(self, condition, message):
        if not condition:
            self.failures.append(message)
        return bool(condition)

    # The model: it runs the command named by a typed step, and answers mail with a prepared tool call.
    def script(self, request):
        body = request["body"]
        names = [t["function"]["name"] for t in body["tools"]]
        require(request["path"] == "/v1/chat/completions" and body["model"] == "m35-chat" and "bash" in names,
                "invalid model request")
        messages, done = body["messages"], None
        said = max((i for i, m in enumerate(messages) if m["role"] == "assistant"), default=0)
        fresh = []  # mail that arrives while a command runs follows its result in one request
        for message in messages[said + 1:]:
            if message["role"] == "tool":
                done = message["tool_call_id"]
                require(done not in self.results, "duplicate tool result: " + done)
                self.results[done] = Seen(words(message["content"]))
            else:
                require(message["role"] == "user", "unexpected model role")
                fresh.append(words(message["content"]).strip())
        self.turns += fresh
        for text in fresh:
            if text in self.commands:
                return Reply(tool="bash", args={"command": self.commands[text]}, call_id=text)
            for ping, pong in self.answers.items():
                if text.endswith(ping):
                    return Reply(tool="mcp__team_orchestrator__send_message", args={"to": "leader", "content": pong},
                                 call_id="answer" + self.c.token)
            require(text.startswith("Team Agent message from "), "unexpected user turn")
        require(done or fresh, "nothing new for the model")
        return Reply(text="DONE" + done if done else "GOT")

    def screen(self, who):
        return self.c.tmux("capture-pane", "-p", "-t", who, check=False)

    def open(self, who, cwd):
        self.c.tmux("new-session", "-d", "-x", "154", "-y", "42", "-s", who, "-c", str(cwd),
                    "team-agent", "pi", "--", "--model", MODEL)
        self.c.wait(lambda: "• leader" in self.screen(who), f"Pi prompt of {who}")

    def ask(self, who, command, timeout=90):
        """Type one step; return the tool result the model was shown."""
        step = f"s{len(self.commands) + 1}x{self.c.token}"
        self.commands[step] = command
        self.c.tmux("send-keys", "-t", who, "-l", step)
        time.sleep(0.25)  # separate the paste from Enter
        self.c.tmux("send-keys", "-t", who, "Enter")
        seen = self.c.wait(lambda: self.results.get(step), "no tool result for: " + command, timeout)
        self.c.wait(lambda: "DONE" + step in self.screen(who), "leader did not settle after: " + command)
        return seen

    def done(self, who, *args):
        seen = self.ask(who, shlex.join(["team-agent", *args, "--json"]))
        require(seen.code == 0 and seen.doc.get("ok") is not False, f"fixture: {args[0]} {args[1]}: {seen}")
        return seen.doc

    def look(self, label, command, who="leader"):
        seen = self.ask(who, command)
        self.c.report["sizes"][label] = seen.size
        return seen

    def refused(self, label, seen, match, counts, reasons, action):
        """The refusal reaches the model whole, small and without a single row."""
        d = seen.doc
        good = self.expect(seen.code == 1 and d.get("ok") is False and d.get("reason") == "output_too_large",
                           f"{label}: not refused: {seen}")
        self.expect(seen.size <= LIMIT, f"{label}: {seen.size} bytes reached the model, limit {LIMIT}")
        if good:
            got = {k: d.get(k) for k in ("limit_bytes", "match_count", "counts", "reasons", "action")}
            want = dict(limit_bytes=LIMIT, match_count=match, counts=counts, reasons=reasons, action=action)
            self.expect(got == want, f"{label}: refusal says {got}, expected {want}")
            self.expect(not {"leaders", "endpoints", "unavailable"} & set(d) and "\n" not in seen.body,
                        f"{label}: the refusal carries rows or is not one line")

    def narrow(self, seen, fallback, text):
        """Do what the refusal says: its own command with TEXT filled in."""
        match = re.search(r"team-agent (?:leaders|locate)[^,]* --search TEXT", str(seen.doc.get("action", "")))
        return (match[0] if match else fallback).replace("TEXT", shlex.quote(text)) + " --json"

    def quit(self, *names):
        for name in names:
            self.c.tmux("send-keys", "-t", name, "C-d")
        self.c.wait(lambda: not any(self.c.tmux("list-sessions", "-F", "#{session_name}", check=False).splitlines()),
                    "a leader did not exit")
        self.c.report["leaders_closed"] = True

    def verdict(self):
        require(not self.failures, "product: " + " | ".join(self.failures))


def state(folder):
    return json.loads((folder / ".team/runtime/state.json").read_text())


def seat(name, team, provider="fake"):
    model = "fake" if provider == "fake" else MODEL
    return ("start", name, "--team", team, "--provider", provider, "--model", model, "--bypass", "false",
            "--role", f"Seat {name}")


def registry(c):
    folder = c.root / "h/.team-agent/leaders"
    return {p.name: p.read_bytes() for p in folder.glob("*.json") if not p.name.startswith(".")}


def register(c, template, workspace, team, pane, epoch=1):
    """A registration as the product writes it, for a leader that is no longer there."""
    digest = hashlib.sha256(str(workspace).encode()).hexdigest()[:12]
    short = Path(workspace).name
    channel = dict(template["channel"], pane_id=pane, leader_session_uuid=f"stale-{digest}", owner_epoch=epoch)
    entry = dict(template, delivery_name=team, team_key=team, workspace=str(workspace), workspace_hash=digest,
                 workspace_short=short, qualified_name=f"{short}/{team}", stable_qualified_name=f"{digest}/{team}",
                 channel=channel, owner_epoch=epoch)
    name = f"{digest}__{team}.json"
    (c.root / "h/.team-agent/leaders" / name).write_text(json.dumps(entry, indent=2))
    return name, channel


def retired(folder, team, channel, epoch):
    path = folder / ".team/runtime/state.json"
    path.parent.mkdir(parents=True)
    path.write_text(json.dumps(dict(active_team_key=team, teams={team: dict(
        status="alive", owner_epoch=epoch, agents={}, leader_receiver=dict(channel, owner_epoch=epoch))})))


def leaders(c, n):
    other = c.root / "other"
    n.open("leader", c.work)
    # Opening Pi gives the conversation its own team; the first start fills it, two more join it.
    n.done("leader", *seat("a1", "current"))
    for team in ("beta", "gamma"):
        n.done("leader", *seat(team[0] + "1", team))
    n.open("other", other)
    n.done("other", *seat("o1", "current"))
    mine, theirs = state(c.work)["teams"], state(other)["teams"]
    led = sorted(k for k, t in mine.items() if t.get("leader_receiver"))
    c.report["led"] = {"leader": led, "other": sorted(theirs)}
    require(led == ["beta", "current", "gamma"] and sorted(theirs) == ["current"], f"fixture: teams {c.report['led']}")
    panes = {k: mine[k]["leader_receiver"]["pane_id"] for k in led}
    require(len(set(panes.values())) == 1, f"fixture: three teams are not one conversation: {panes}")
    receiver, foreign = mine["beta"]["leader_receiver"], theirs["current"]["leader_receiver"]

    # One row per conversation, and every printed command reaches its own leader.
    seen = n.look("default", "team-agent leaders --json")
    rows = seen.doc.get("leaders", [])
    n.expect(seen.code == 0 and seen.size <= LIMIT, f"default: {seen}")
    n.expect([r["workspace"] for r in rows].count(str(c.work)) == 1 and len(rows) == 2,
             f"default: {len(rows)} rows for 2 live leaders: {[(Path(r['workspace']).name, r['team_key']) for r in rows]}")
    keys = {Path(r["workspace"]).name: r.get("team_keys") for r in rows}
    n.expect(keys == {"w": led, "other": None}, f"default: team_keys {keys}")
    n.expect(all(r["status"] == "LIVE" for r in rows) and not {"total", "hint"} & set(seen.doc), "default: not live, or still hinting")
    for i, row in enumerate(rows):
        hello = f"HELLO{i}{c.token}"
        require(row["send_hint"].endswith("'message'"), "fixture: unknown send_hint " + row["send_hint"])
        c.call("sh", "-c", row["send_hint"].removesuffix("'message'") + hello)
        c.wait(lambda: any(t.endswith(hello) for t in n.turns), "no leader turn for " + row["send_hint"])
    time.sleep(0.5)  # let the last mail turn settle before typing again

    require(rows and VOLUMES * min(len(json.dumps(r)) for r in rows) > LIMIT, "fixture: the kept entries alone would fit")

    # Dead entries. Temporary ones with and without a parent; the rest must outlive the sweep.
    template = json.loads(next(v for k, v in registry(c).items() if json.loads(v)["workspace"] == str(c.work)))
    (c.root / "gone/kept").mkdir()
    temporary = set()
    for i in range(TEMPORARY):
        folder = c.root / "gone" / ("kept" if i % 2 else "lost") / f"ws{i:04d}"
        temporary.add(register(c, template, folder, "current", f"%{700000 + i}")[0])
    volume = Path("/Volumes") / ("m75-" + c.token)
    require(not os.path.lexists(volume), "fixture: volume exists")
    others = {register(c, template, volume / f"p{i:02d}/ws", "current", f"%{800000 + i}")[0] for i in range(VOLUMES)}
    for folder, team, recorded in (("dead", "dead", 1), ("epoch", "epoch", 2)):
        name, channel = register(c, template, c.root / folder, team, f"%90000{recorded}")
        retired(c.root / folder, team, channel, recorded)
        others.add(name)
    (c.root / "h/.team-agent/leaders/broken__entry.json").write_text("not json")
    others.add("broken__entry.json")
    before = registry(c)
    require(len(before) == TEMPORARY + VOLUMES + 3 + 4, f"fixture: {len(before)} registrations")
    c.report["seeded"] = dict(temporary=len(temporary), others=len(others))

    reasons = dict(workspace_removed=TEMPORARY, workspace_no_state=VOLUMES, leader_pane_dead=1, owner_epoch_mismatch=1,
                   registry_entry_unreadable=1)
    stale = sum(reasons.values())
    action = "Narrow with team-agent leaders --all --search TEXT, or add --workspace PATH."
    everything = n.look("all", "team-agent leaders --all --json")
    n.refused("--all", everything, 2 + stale, dict(LIVE=2, STALE=stale), dict(STALE=reasons), action)
    n.expect(registry(c) == before, "--all changed the registry")

    # Follow the refusal: by team, pane and conversation.
    for what, text in (("team", "gamma"), ("pane", receiver["pane_id"]), ("session", receiver["leader_session_uuid"])):
        require(text, "fixture: receiver has no " + what)
        seen = n.look("search_" + what, n.narrow(everything, "team-agent leaders --all --search TEXT", text))
        want = {str(c.work): led}
        if what == "pane" and foreign["pane_id"] == text:  # two private tmux servers can both have a %0
            want[str(other)] = None
        found = [(r["workspace"], r.get("team_keys")) for r in seen.doc.get("leaders", [])]
        n.expect(seen.code == 0 and seen.size <= LIMIT and sorted(found, key=str) == sorted(want.items(), key=str),
                 f"--search {what}: {found or seen}")
    n.expect(registry(c) == before, "searching changed the registry")

    # A new registration sweeps the deleted temporary workspaces and nothing else.
    n.done("leader", *seat("d1", "delta"))
    after = registry(c)
    left = len(temporary & set(after))
    c.report["temporary_left"] = left
    n.expect(left == 0, f"sweep: {left} of {TEMPORARY} deleted temporary workspaces are still registered")
    changed = sorted(k for k in others if after.get(k) != before[k])
    n.expect(not changed, f"sweep: removed or rewrote entries it must keep: {changed[:5]}")
    live = {k for k in before if k not in temporary | others}
    n.expect(live <= set(after) and len(set(after) - set(before)) == 1, "sweep: a live registration is missing")
    events = [json.loads(line) for path in (c.work / ".team").rglob("*.jsonl") for line in path.read_text().splitlines()
              if "leader_registry.swept" in line]
    n.expect(len(events) == 1 and events[0].get("removed", (events[0].get("data") or {}).get("removed")) == TEMPORARY,
             f"sweep: event leader_registry.swept {events[:2]}")

    # The limit does not lean on the sweep: what is left is still too much to print.
    reasons.pop("workspace_removed")
    stale -= TEMPORARY
    n.refused("--all after the sweep", n.look("all_after", "team-agent leaders --all --json"), 2 + stale,
              dict(LIVE=2, STALE=stale), dict(STALE=reasons), action)

    for team in ("delta", "gamma", "beta", "current"):
        n.done("leader", "stop", "--team", team)
    n.done("other", "stop", "--team", "current")
    n.quit("leader", "other")


def tree(c, root):
    parents = [tuple(map(int, row.split())) for row in c.call("ps", "-axo", "pid=,ppid=").splitlines()]
    found = [root]
    for pid in found:
        found.extend(child for child, parent in parents if parent == pid)
    return found


def alive(c, pids):
    witness = str(os.getpid())
    rows = c.call("ps", "-p", ",".join([witness, *map(str, pids)]), "-o", "pid=,stat=").splitlines()
    return [r for r in rows if r.split()[0] != witness and not r.split()[1].startswith("Z")]


def places(seen):
    """(team, agent) pairs of both lists, plus the counted rest."""
    d = seen.doc
    up, down = ([(e["team"], e["agent"]) for e in d.get(k, [])] for k in ("endpoints", "unavailable"))
    return sorted(up), sorted(down), d.get("hidden")


def inflate(folder, team, count):
    """Give a finished team a long history of closed seats; return the undo."""
    path = folder / ".team/runtime/state.json"
    original = path.read_bytes()
    data = json.loads(original)
    agents = data["teams"][team]["agents"]
    row = next(iter(agents.values()))
    agents.update({f"filler{i:03d}": dict(row, agent_id=f"filler{i:03d}") for i in range(count)})
    path.write_text(json.dumps(data))
    return lambda: path.write_bytes(original)


def locate(c, n):
    n.open("leader", c.work)
    for name, team in (("keep", "current"), ("halt", "current"), ("crash", "current"), ("gone", "second")):
        n.done("leader", *seat(name, team, "pi"))
    n.done("leader", "stop", "halt", "--team", "current")
    victim = state(c.work)["teams"]["current"]["agents"]["crash"]
    pids = tree(c, int(victim["pane_pid"]))
    for pid in pids:
        try:
            os.kill(pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
    c.wait(lambda: not alive(c, pids), "killed seat still running")
    n.done("leader", "stop", "--team", "second")
    teams = state(c.work)["teams"]
    recorded = {k: teams["current"]["agents"][k]["status"] for k in ("keep", "halt", "crash")}
    c.report["recorded"] = dict(recorded, second=teams["second"].get("status"))
    require(recorded == dict(keep="running", halt="stopped", crash="running")
            and teams["second"]["status"] in ("down", "stopped", "shutdown", "archived", "terminal"),
            f"fixture: recorded states {c.report['recorded']}")

    def default(label, ended, stopped, up=("keep",)):
        seen = n.look(label, "team-agent locate --json")
        endpoints, unavailable, hidden = places(seen)
        n.expect(seen.code == 0 and seen.size <= LIMIT, f"{label}: {seen}")
        n.expect([a for _, a in endpoints].count("leader") == 1, f"{label}: one conversation, endpoints {endpoints}")
        n.expect(sorted(e for e in endpoints if e[1] != "leader") == sorted(("current", a) for a in up),
                 f"{label}: live seats {endpoints}")
        n.expect(unavailable == [("current", "crash")], f"{label}: faults {unavailable[:6]} ({len(unavailable)})")
        n.expect(hidden == dict(ended_team_seats=ended, stopped_seats=stopped), f"{label}: hidden {hidden}")
        return seen

    seen = default("default", 1, 1)
    fault = next((u for u in seen.doc.get("unavailable", []) if u["agent"] == "crash"), {})
    n.expect(fault.get("delivery_error"), f"default: the killed seat has no reason: {fault}")
    c.report["fault"] = fault.get("delivery_error")

    down = [("current", "crash"), ("current", "halt"), ("second", "gone")]
    seen = n.look("all", "team-agent locate --all --json")
    endpoints, unavailable, hidden = places(seen)
    n.expect(seen.code == 0 and unavailable == down and hidden is None and ("current", "keep") in endpoints,
             f"--all: {unavailable} hidden={hidden}: {seen}")
    seen = n.look("search", "team-agent locate --search halt --json")
    n.expect(seen.code == 0 and places(seen) == ([], [], dict(ended_team_seats=0, stopped_seats=1)), f"--search halt: {seen}")
    seen = n.look("all_search", "team-agent locate --all --search halt --json")
    n.expect(seen.code == 0 and places(seen) == ([], [("current", "halt")], None), f"--all --search halt: {seen}")

    # A finished team too large to print: the default still answers, --all refuses and can be narrowed.
    count = 200
    undo = inflate(c.work, "second", count)
    default("default_large", 1 + count, 1)
    everything = n.look("all_large", "team-agent locate --all --json")
    d = everything.doc
    n.expect(everything.code == 1 and d.get("ok") is False and d.get("reason") == "output_too_large",
             f"--all on a large team: not refused: {everything}")
    n.expect(everything.size <= LIMIT, f"--all on a large team: {everything.size} bytes reached the model, limit {LIMIT}")
    if d.get("reason") == "output_too_large":
        n.expect(d.get("limit_bytes") == LIMIT and d.get("counts") == dict(endpoints=2, unavailable=3 + count)
                 and d.get("match_count") == 5 + count
                 and d.get("action") == "Narrow with team-agent locate --all --search TEXT, or add --team NAME."
                 and sum(d.get("reasons", {}).get("unavailable", {}).values()) == 3 + count
                 and not {"endpoints", "unavailable", "shared_rosters"} & set(d), f"--all on a large team: {d}")
    seen = n.look("all_large_search", n.narrow(everything, "team-agent locate --all --search TEXT", "filler042"))
    n.expect(seen.code == 0 and places(seen) == ([], [("second", "filler042")], None), f"narrowed: {seen}")
    undo()

    # Hidden is not lost: the stopped seat starts again and answers.
    n.done("leader", "start", "halt", "--team", "current")
    ping, pong = "PING" + c.token, "PONG" + c.token
    n.answers[ping] = pong
    n.done("leader", "send", "--detail", "halt", ping, "--team", "current")
    c.wait(lambda: any(t.endswith(pong) for t in n.turns), "no answer from the restarted seat", 60)
    c.report["restarted_seat_answered"] = True
    time.sleep(0.5)  # let the leader's mail turn settle before typing again
    default("default_restarted", 1, 0, ("halt", "keep"))

    n.done("leader", "stop", "--team", "current")
    n.quit("leader")


def run(c):
    require(c.report["version"] == "1.8.0" and not any(c.work.iterdir()), "not an empty Pi 1.8.0 fixture")
    require(c.scenario in ("leaders", "locate"), "unknown observation case")
    prepare(c)
    n = Lane(c)
    (leaders if c.scenario == "leaders" else locate)(c, n)
    n.verdict()

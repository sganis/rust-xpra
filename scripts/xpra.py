#!/usr/bin/env python3
# scripts/xpra.py
"""Run applications on the cluster and see their windows here, with Xpra.

  xpra.py submit --queue QUEUE -- xterm -fa "DejaVu Sans Mono" -fs 18
  xpra.py list                  the sessions on the cluster
  xpra.py attach KEY            show a session here; it waits for one that is queued
  xpra.py detach KEY            close it here; the application goes on
  xpra.py stop KEY              end the application (stop --all: every session)
  xpra.py status KEY
  xpra.py diagnose KEY          no window? look at the session on its own node
  xpra.py forget KEY            take a session that is over off the list
  xpra.py clients               the Xpra clients (tray icons) running on this PC

An Xpra display on a node, with no scheduler: --node makes the difference.

  xpra.py --node NODE start xterm       on a free display, which it says (or --display 100)
  xpra.py --node NODE --display 100 attach | detach | stop | apps | info
  xpra.py --node NODE list | version
  xpra.py --node NODE bench             the portable server and the Rust one, in a table (2 minutes)

--display can be left out when there is only one session on the node. --timeout SECONDS waits
longer for a slow node, and for the first window.

The cluster runs this same file, which has to be there, at the path in XPRA_MANAGER, and the xpra
of rust-xpra, at the one in XPRA_SERVER. An application starts with the first client, to draw
for the resolution of its screen, so nothing has to be said about that.

The paths are those of development: a checkout of rust-xpra here, built, and a built copy of it
in ~/src/rust-xpra-server on the node. Variables change them, and the rest:

  XPRA_HOST       the login host, where qsub is (fedora)
  XPRA_NODE       the node, where --node is left out (none); list, attach, detach and stop are
                  then for the node, not for the cluster
  XPRA_USER       the user there (the one of this PC, in lower case)
  XPRA_PROXY      a ProxyCommand, for hosts that are only reached through something
  XPRA_SSH        ssh.exe (that of Windows, or the one on the PATH)
  XPRA_CLIENT     xpra.exe (beside this file, in ../target/release or on the PATH)
  XPRA_MANAGER    there: this file (src/rust-xpra-server/scripts/xpra.py)
  XPRA_SERVER     there: the xpra of rust-xpra (src/rust-xpra-server/target/release/xpra)
  XPRA_PYTHON     there: python, 3.8 or later (python3)
  XPRA_EXACT_TEXT 1 for text that is exact while it scrolls too, which is slower
  XPRA_PORTABLE   there: the portable xpra, for bench (xpra)
  XPRA_VGLRUN     there: that of VirtualGL, for the OpenGL of bench (in ~/virtualgl/bin,
                  /opt/VirtualGL/bin or on the PATH)

Those that are there start at the home, or are absolute.
"""

import argparse
import ctypes
import hashlib
import json
import math
import os
import random
import re
import select
import shlex
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import uuid
import xml.etree.ElementTree as ET
from datetime import datetime, timezone
from pathlib import Path

if os.name == "posix":      # the cluster
    import fcntl
    import pwd

HERE = Path(__file__).resolve().parent
ON_NODE = os.name == "posix"
CHECKOUT = HERE.parent if ON_NODE else "src/rust-xpra-server"


def setting(name, default):
    return os.environ.get("XPRA_" + name) or default


def there(name, default):
    """A path on the node. Absolute once we are there, as the jobs do not start at the home."""
    path = str(setting(name, default))
    return os.path.abspath(os.path.expanduser(path)) if ON_NODE and "/" in path else path


HOST = setting("HOST", "fedora")
NODE = setting("NODE", None)
USER = setting("USER", os.environ.get("USERNAME", "").lower())      # Windows says San, Linux san
PROXY = setting("PROXY", "")
MANAGER = there("MANAGER", f"{CHECKOUT}/scripts/xpra.py")
REMOTE_XPRA = there("SERVER", f"{CHECKOUT}/target/release/xpra")    # with an Xvfb beside it
REMOTE_PYTHON = there("PYTHON", "python3")
REMOTE_PORTABLE = there("PORTABLE", "xpra")
REMOTE_VGLRUN = there("VGLRUN", "")
# for the Rust server, which reads it there
EXACT_TEXT = "XPRA_EXACT_TEXT=1 " if setting("EXACT_TEXT", "") else ""

# that of Windows first: Git's, which may be on the PATH before it, takes 15 ms more for every answer
SSH = Path(setting("SSH", shutil.which("ssh", path=r"C:\Windows\System32\OpenSSH") or shutil.which("ssh")
                   or "ssh.exe"))
CLIENTS = (HERE / "xpra.exe", HERE.parent / "target" / "release" / "xpra.exe",
           Path(shutil.which("xpra.exe") or "xpra.exe"))
XPRA = Path(setting("CLIENT", next((path for path in CLIENTS if path.is_file()), CLIENTS[1])))
LOGS = Path(os.environ.get("LOCALAPPDATA", tempfile.gettempdir())) / "xpra" / "log"

LIMIT = 9               # seconds from the command, or from leaving the queue, to a window or an error
deadline = time.monotonic() + LIMIT     # None while a session waits for its turn in the queue
WINDOW = 10             # seconds to stay for the first window of an application, which may open it later
KEEP_DAYS = 7           # logs here, and sessions that are over there
OVER = ("stopped", "failed")
NO_SERVER = 34          # how an xpra without the server ends: it takes the action for an address

verbose = False


def fail(message):
    late = re.search(r"\bin (\d+) seconds", message)
    if late and deadline:
        rest = re.sub(r"--timeout[ =]\d+ ", "", subprocess.list2cmdline(sys.argv[1:]))
        message += f"\ntry again with more time: python {sys.argv[0]} --timeout {2 * int(late[1])} {rest}"
    raise SystemExit(f"error: {message}")


def debug(message):
    if verbose:
        print(f"  {message}", file=sys.stderr)


# --- ssh -------------------------------------------------------------------------------

def ssh_words():
    """The ssh for the cluster; the Xpra client speaks ssh itself. It has no console to ask on,
    so a new node's host key is accepted and a missing login key is an error, never a prompt."""
    words = [str(SSH), "-oBatchMode=yes", "-oStrictHostKeyChecking=accept-new",
             f"-oConnectTimeout={LIMIT - 2}",       # so that ssh gets to say why
             "-oServerAliveInterval=3", "-oServerAliveCountMax=2"]
    if PROXY:
        words.append(f"-oProxyCommand={PROXY}")
    return words


def remote(node, command, text, hold=False):
    """Run a command on a node, with `text` on its stdin, and yield what it prints. What
    varies travels on stdin: no login shell, csh least of all, gets to read it. `hold`
    keeps stdin open, which tells the cluster that somebody is still waiting."""
    if not SSH.is_file():
        fail(f"no ssh in {SSH}")
    debug(f"ssh {USER}@{node} runs: {text.strip() if command == 'sh -s' else command}")
    started = time.monotonic()
    with tempfile.TemporaryFile() as errors:
        process = subprocess.Popen(
            [*ssh_words(), f"{USER}@{node}", command], stdin=subprocess.PIPE,
            stdout=subprocess.PIPE, stderr=errors)
        late = threading.Event()

        def watch():
            while process.poll() is None:
                if deadline and time.monotonic() > deadline:
                    late.set()
                    process.kill()
                time.sleep(0.2)
        threading.Thread(target=watch, daemon=True).start()
        try:
            process.stdin.write(text.encode())      # as bytes: text mode would add a \r
            process.stdin.flush()
            if not hold:
                process.stdin.close()
        except OSError:
            pass            # ssh ended already; its status says why
        for line in process.stdout:
            line = line.decode(errors="replace")
            debug(f"  it prints: {line.rstrip()}")
            yield line
        process.wait()
        errors.seek(0)
        lines = errors.read().decode(errors="replace").strip().splitlines()
        for line in lines:
            debug(f"  it prints, as an error: {line}")
        debug(f"  it ended with exit {process.returncode}, after {time.monotonic() - started:.1f} seconds")
        if process.returncode != 0:
            if late.is_set():
                fail(f"{node} did not answer in {LIMIT} seconds")
            if process.returncode == NO_SERVER:
                fail(f"{REMOTE_XPRA} on {node} has no server in it: build the server branch of rust-xpra"
                     " there, or set XPRA_SERVER to one that has it")
            fail(f"{node}: " + ("\n".join(lines[-3:]) or f"exit {process.returncode}"))


def server(action, key="", request=None, node=HOST):
    """Call this same file on the cluster, and yield its answers."""
    # the other half finds the server beside itself, unless told
    told = f"XPRA_SERVER={shlex.quote(REMOTE_XPRA)} " if "XPRA_SERVER" in os.environ else ""
    command = f"env {told}{EXACT_TEXT}{REMOTE_PYTHON} -Es {MANAGER} _cluster {action} {key}"
    for line in remote(node, command, json.dumps(request) + "\n", hold=True):
        if not line.startswith("{"):
            continue        # what the user's login scripts print
        record = json.loads(line)
        if "error" in record and "key" not in record:
            fail(record["error"])
        yield record


# --- the Xpra client on this PC --------------------------------------------------------

def local_clients():
    """[(pid, session key or "", target)]. The session's own path is in the command line,
    so there is no list to keep, or to go stale."""
    query = ("ConvertTo-Json -Compress @(Get-CimInstance Win32_Process -Filter \"Name='xpra.exe'\""
             " | Select-Object ProcessId, CommandLine)")
    try:
        result = subprocess.run(["powershell.exe", "-NoProfile", "-NonInteractive", "-Command", query],
                                stdin=subprocess.DEVNULL, capture_output=True, text=True,
                                errors="replace", timeout=LIMIT)
    except subprocess.TimeoutExpired:
        fail(f"Windows did not list its processes in {LIMIT} seconds")
    if result.returncode != 0:
        fail(f"cannot list the Xpra clients: {result.stderr.strip()}")
    clients = []
    for process in json.loads(result.stdout or "[]"):
        line = process["CommandLine"]
        if not line:
            continue        # it is ending
        key = re.search(r"/\.rust-xpra/([0-9a-f]{8})/xpra\b", line)
        targets = re.findall(r"\b(?:ssh|wss?|ssl|tcp)://[^\s\"]+", line)      # the proxy's comes first
        clients.append((process["ProcessId"], key.group(1) if key else "",
                        targets[-1] if targets else ""))
    return clients


def kill(pid):
    # /T: with the program of XPRA_PROXY that it started
    subprocess.run(["taskkill", "/PID", str(pid), "/T", "/F"], capture_output=True)


def client_error(log):
    """The line of the client's log that says why it ended: what the node said, if anything."""
    lines = [re.sub(r"^\S+ WARN +\[xpra::net::ssh::native\] ssh: ", "", line)
             for line in log.splitlines() if line.strip()]
    # a space: xpra goes on with the line before
    ssh = [line for line in lines if not re.match(r"\d{4}-\d\d-\d\dT|Warning: Permanently| ", line)]
    own = [line.split("] ", 1)[-1] for line in lines if re.search(r" (ERROR|WARN) ", line)
           and "speaker forwarding" not in line]
    return (ssh or own or ["it said nothing"])[-1]


def start_client(remote_xpra, target, stream, *options, **environment):
    # the proxy is the only thing that a client with its own ssh takes in --ssh
    command = [str(XPRA), *([f"--ssh=ssh '-oProxyCommand={PROXY}'"] if PROXY else []),
               f"--remote-xpra={remote_xpra}", *options, target]
    debug(f"the client on this PC: {subprocess.list2cmdline(command)}")
    return subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=stream,
                            stderr=subprocess.STDOUT, creationflags=subprocess.CREATE_NO_WINDOW,
                            env={**os.environ, "XPRA_SSH_ACCEPT_NEW_HOST": "yes", **environment})


def launch(name, target, remote_xpra, hint, window_limit=0):
    """Start the Xpra client and stay until there is a window, or a reason why not."""
    until = time.monotonic() + window_limit
    if not XPRA.is_file():
        fail(f"no Xpra client in {XPRA}")
    LOGS.mkdir(parents=True, exist_ok=True)
    for old in LOGS.glob("*.log"):
        if time.time() - old.stat().st_mtime > KEEP_DAYS * 86400:
            old.unlink(missing_ok=True)
    log = LOGS / f"{name}-{time.strftime('%Y%m%d-%H%M%S')}.log"
    debug(f"its log: {log}")
    with log.open("wb") as stream:
        process = start_client(remote_xpra, target, stream, "--reconnect=yes",
                               f"--timeout={LIMIT - 2}")        # so that the client gets to say why
    while True:
        code, text = process.poll(), log.read_text(encoding="utf-8", errors="replace")
        window = re.search(r"\] new window \S+ : (.*)", text)
        if code is not None:
            reason = client_error(text)
            application = reason.partition("error: the application ")[2]
            fail(f"the application {application}" if application else
                 f"the Xpra client ended (exit {code}): {reason}\nlog: {log}")
        if window:
            print(f"attached: window {window.group(1)}")
            return
        if time.monotonic() > deadline:
            if "startup complete" not in text:
                kill(process.pid)
                fail(f"the Xpra client did not connect in {LIMIT} seconds\nlog: {log}")
            if time.monotonic() > until:
                print(f"attached, no window yet: it shows here once the application opens it; see: {hint}")
                return
        time.sleep(0.2)


# --- sessions on the cluster -----------------------------------------------------------

def show(record):
    where = ""
    if record["state"] in ("starting", "ready") and "node" in record:
        where = f" on {record['node']}" + (f":{record['display']}" if "display" in record else "")
    error = f": {record['error']}" if "error" in record else ""
    job = f"  (job {record['job_id']})" if record.get("job_id") else ""
    print(f"{record['key']}  {record['state']:<9} {record['app']}{where}{job}{error}", flush=True)


def follow_and_attach(records):
    """Show the states a session goes through, and attach to it when it is ready."""
    global deadline
    record = None
    try:
        for record in records:
            show(record)
            if record["state"] in ("queued", "held"):
                deadline = None
            elif deadline is None:
                deadline = time.monotonic() + LIMIT
    except (KeyboardInterrupt, SystemExit) as error:
        if record is None:
            raise
        print(f"{error or 'interrupted'}\nthe session goes on; later: xpra.py attach {record['key']}")
        raise SystemExit(1)
    if record is None or record["state"] != "ready":
        raise SystemExit(1)
    key = record["key"]
    for pid, owner, _target in local_clients():
        if owner == key:
            print(f"already attached (xpra.exe, process {pid})")
            return
    try:
        launch(f"{re.sub(r'[^A-Za-z0-9._-]', '_', record['app'])}-{key}",
               f"ssh://{USER}@{record['node']}/{record['display']}", record["xpra"],
               f"xpra.py diagnose {key}")
    except SystemExit:
        if time.monotonic() > deadline:
            raise
        record = next(server("status", key))
        if record["state"] == "ready":
            raise
        show(record)            # the application ended, which is what the client ran into
        raise SystemExit(1)


def detach(key):
    """Have the client on this PC leave, which takes no login. One that does not is killed."""
    found = [(pid, target) for pid, owner, target in local_clients() if owner == key]
    for pid, target in found:
        try:
            done = subprocess.run([str(XPRA), f"--disconnect={target}"], stdin=subprocess.DEVNULL,
                                  capture_output=True, timeout=LIMIT / 2).returncode == 0
        except subprocess.TimeoutExpired:
            done = False
        if not done:
            kill(pid)
    print(f"{key}  detached; the application goes on" if found else f"{key}  has no client on this PC")


def diagnose(key):
    record = next(server("status", key))
    show(record)
    ready = record["state"] == "ready"
    report = next(server("diagnose", key, node=record["node"] if ready else HOST))
    if ready:
        print(f"  xpra on {report['host']}: {report['xpra']}")
        print(f"  application: {'running' if report['app_running'] else 'starts with the first client'}")
        print(f"  windows: {', '.join(report['windows']) or 'none'}")
        print(f"  clients connected: {report['clients'] or '0'}")
    for name in ("app_log",) if ready and report["xpra"] == "answers" else ("app_log", "xpra_log"):
        for line in report[name]:
            print(f"  {name.replace('_', '.')}: {line}")


def cluster(args):
    if args.action == "submit":
        if not args.command:
            fail("no command: xpra.py submit --queue QUEUE -- COMMAND")
        records = server("submit", request={"command": args.command, "app": args.app,
                                            "queue": args.queue, "resources": args.resource})
        if args.no_attach:
            show(next(records))
        else:
            follow_and_attach(records)
    elif args.action == "attach":
        follow_and_attach(server("wait", args.key))
    elif args.action == "detach":
        detach(args.key)
    elif args.action == "diagnose":
        diagnose(args.key)
    elif args.action == "clients":
        for pid, key, target in local_clients():
            print(f"{pid:>7}  {key or '-':<8}  {target}")
    else:
        records = list(server(args.action, "--all" if args.all else args.key or ""))
        for record in records:
            show(record)
        if not records:
            print("no sessions")
        if args.action == "stop" and any("error" in record for record in records
                                         if record["state"] not in OVER):
            raise SystemExit(1)


# --- a display on a node, with no scheduler --------------------------------------------

def direct(args):
    global deadline
    node, display = args.node, "" if args.display is None else f":{args.display}"

    def xpra(rest):
        return list(remote(node, "sh -s", f"< /dev/null timeout {LIMIT} {REMOTE_XPRA} {rest}\n"))

    def sessions():
        return [line.strip() for line in xpra("list") if line.startswith(":")]

    if args.action == "start":
        if not args.command:
            fail(f"no command: xpra.py --node {node} start COMMAND")
        name = shlex.quote(Path(args.command[0]).name)
        debug(f"start {args.command[0]} on {node}, on {display or 'a free display'}: it prints the number when ready")
        timeout = f" --timeout={args.timeout}" if args.timeout else ""
        # it writes the display once it is ready, or why it could not start
        said = [line.strip() for line in remote(
            node, "sh -s", f"{EXACT_TEXT}setsid nohup {REMOTE_XPRA} start {display} --displayfd=3"
            f" --session-name={name}{timeout} -- {shlex.join(args.command)} 3>&1 < /dev/null > /dev/null 2>&1 &\n")]
        ready = [line for line in said if line.isdigit()]
        why = "".join(": " + line.removeprefix("error: ") for line in said if line.startswith("error: "))
        if not ready:
            debug("no number, so it did not start; list the sessions there, to find out why")
        if not ready and display in sessions():     # which says so if there is no xpra at all
            fail(f"{display} on {node} has an application already; leave --display out for a free one")
        if not ready:
            fail(f"{node} could not start a session{why}"
                 + (f" on {display}; leave --display out for a free one" if display else ""))
        display = f":{ready[0]}"
        print(f"{node}{display} is ready")
        deadline = time.monotonic() + LIMIT
    elif args.action not in ("list", "version"):
        debug(f"list the sessions on {node}, to find {display or 'the only one'}")
        live = sessions()
        if display and display not in live:
            fail(f"there is no session {display} on {node}; there is: {' '.join(live) or 'none'}")
        if not display and len(live) != 1:
            fail(f"which one? --display {' or '.join(line[1:] for line in live)}" if live
                 else f"there is no session on {node}")
        display = display or live[0]
    if args.action == "attach" or (args.action == "start" and not args.no_attach):
        target = f"ssh://{USER}@{node}/{display[1:]}"
        debug(f"look for a client on this PC that shows {target} already, or else start one")
        if any(target == other for _pid, _key, other in local_clients()):
            print(f"{node}{display} is already attached")
            return
        launch(f"{node}-{display[1:]}", target, REMOTE_XPRA,
               f"xpra.py --node {node} --display {display[1:]} apps",
               (args.timeout or WINDOW) if args.action == "start" else 0)
    elif args.action in ("stop", "detach"):
        xpra(f"{args.action} {display}")
        print(f"{node}{display}  " + ("stopped" if args.action == "stop"
                                      else "detached; the application goes on"))
    elif args.action == "list":
        print("\n".join(sessions()) or f"no sessions on {node}")
    elif args.action == "version":
        print("".join(xpra("--version")).strip())
    elif args.action in ("apps", "windows", "info"):
        lines = xpra(f"info {display}")
        if args.action != "info":
            lines = [line.partition("=")[2] for line in lines if ".title=" in line]
        print("".join(lines).strip() or f"no windows on {node}{display}")


# --- bench: the two servers on a node, side by side ------------------------------------
#
# The real client, on this PC, with a program of our own on the node (`scene`, at the end of
# this file), so that nothing has to be installed there. Times end when the picture is in the
# client's window: each has its number drawn in black and white blocks, read back from there.

TITLE, SIZE = "Xpra bench", (1200, 900)     # of the program's window
GL_TITLE = TITLE + ", OpenGL"
BLOCK = 32              # the number is 16 blocks of this size, at the top left
LETTER = 600, 400, 24, 20       # where the small change is
RATE = 30               # pictures a second, when it moves by itself
TURN = 12               # different pictures in a turn of the 3D view, to and fro
KINDS = ("portable", "rust")
TESTS = (("view", "3D view, drawn before"), ("map", "Seismic map"), ("scroll", "Text that scrolls"),
         ("gl", "OpenGL, with VirtualGL"))
CLICKS = (("letter", "Click: a letter"), ("page", "Click: the whole window"))
ROUNDS, CLICK_COUNT, WARM_UP, SECONDS = 2, 15, 1, 3


class Node:
    """This same file, sent to the node and running there as `_bench`: it answers questions."""

    def __init__(self, name):
        source = Path(__file__).read_bytes()
        self.name = name
        self.errors = tempfile.TemporaryFile()
        self.process = subprocess.Popen([*ssh_words(), f"{USER}@{name}", "sh -s"], stdin=subprocess.PIPE,
                                        stdout=subprocess.PIPE, stderr=self.errors)
        text = (
            # the python of the portable, if it has one: drawing the scene takes Pillow 10.1
            f"p=$(readlink -f \"$(command -v {REMOTE_PORTABLE})\"); p=${{p%/*}}/python3\n"
            f"[ -x \"$p\" ] || p={REMOTE_PYTHON}\n"
            f"command -v $p > /dev/null || {{ echo no {REMOTE_PYTHON} >&2; exit 1; }}\n"
            f"d=$(mktemp -d /tmp/xpra-bench-XXXXXX) && echo send && head -c {len(source)} > $d/xpra.py &&"
            f" XPRA_SERVER={shlex.quote(REMOTE_XPRA)} XPRA_PORTABLE={shlex.quote(REMOTE_PORTABLE)}"
            f" XPRA_VGLRUN={shlex.quote(REMOTE_VGLRUN)} {EXACT_TEXT}"
            f" exec $p -Es $d/xpra.py _bench $d\n")
        try:
            self.process.stdin.write(text.encode())
            self.process.stdin.flush()
            # dash, the sh of Debian and Ubuntu, reads ahead: it would take the start of the file
            while self.process.stdout.readline() not in (b"send\n", b""):
                pass
            self.process.stdin.write(source)
        except OSError:
            pass            # ssh ended already; the first question says why

    def ask(self, *words, limit=30):
        timer = threading.Timer(limit, self.process.kill)
        timer.start()
        try:
            self.process.stdin.write((json.dumps(words) + "\n").encode())
            self.process.stdin.flush()
            line = b"-"
            while line and not line.startswith(b"{"):       # what the login scripts print
                line = self.process.stdout.readline()
        except OSError:
            line = b""
        finally:
            timer.cancel()
        if not line:
            self.errors.seek(0)
            lines = self.errors.read().decode(errors="replace").strip().splitlines()
            fail(f"{self.name}: " + ("\n".join(lines[-3:]) or f"no answer to {words[0]!r}"))
        debug(line.decode(errors="replace").strip()[:300])
        answer = json.loads(line)
        if "error" in answer:
            fail(f"{self.name}: {answer['error']}")
        return answer

    def clock(self):
        """(what the node's clock is ahead of perf_counter, every round trip), in ns."""
        trips = []
        for _ in range(25):
            began = time.perf_counter_ns()
            there = self.ask("clock")["ns"]
            ended = time.perf_counter_ns()
            trips.append((ended - began, there - (began + ended) // 2))
        return min(trips)[1], [trip for trip, _ahead in trips]

    def close(self):
        try:
            self.process.stdin.close()      # it stops what it started, and deletes its files
            self.process.wait(15)
        except (OSError, subprocess.TimeoutExpired):
            self.process.kill()


class Window:
    """The client's window: what it shows, and a mouse for it that is not the user's."""

    def __init__(self, process, title=TITLE, limit=10):
        self.user, self.gdi = ctypes.WinDLL("user32"), ctypes.WinDLL("gdi32")
        handle, number = ctypes.c_void_p, ctypes.c_int
        for function, result, arguments in (
                (self.user.GetDC, handle, [handle]),
                (self.user.PostMessageW, number, [handle, ctypes.c_uint, ctypes.c_size_t, ctypes.c_ssize_t]),
                (self.user.GetWindowThreadProcessId, ctypes.c_uint, [handle, handle]),
                (self.user.GetWindowTextW, number, [handle, ctypes.c_wchar_p, number]),
                (self.gdi.CreateCompatibleDC, handle, [handle]),
                (self.gdi.CreateDIBSection, handle, [handle, handle, ctypes.c_uint, handle, handle, ctypes.c_uint]),
                (self.gdi.SelectObject, handle, [handle, handle]),
                (self.gdi.BitBlt, number, [handle, *[number] * 4, handle, number, number, ctypes.c_uint])):
            function.restype, function.argtypes = result, arguments
        header = struct.pack("<IiiHHIIiiII", 40, 16 * BLOCK, -1, 1, 32, 0, 0, 0, 0, 0, 0)
        self.pixels = ctypes.c_void_p()
        self.copy = self.gdi.CreateCompatibleDC(None)
        self.gdi.SelectObject(self.copy, self.gdi.CreateDIBSection(
            self.copy, header, 0, ctypes.byref(self.pixels), None, 0))
        self.process, self.title, self.handle = process, title, None
        end = time.monotonic() + limit
        while not self.handle:
            if process.poll() is not None or time.monotonic() > end:
                raise Failure("the client opened no window")
            time.sleep(0.005)
            self.handle = self.find(process.pid)
        self.screen = self.user.GetDC(self.handle)

    def find(self, pid):
        found = []

        @ctypes.WINFUNCTYPE(ctypes.c_int, ctypes.c_void_p, ctypes.c_void_p)
        def look(handle, _data):
            owner, title = ctypes.c_uint(), ctypes.create_unicode_buffer(40)
            self.user.GetWindowThreadProcessId(handle, ctypes.byref(owner))
            self.user.GetWindowTextW(handle, title, 40)
            if owner.value == pid and title.value == self.title:
                found.append(handle)
            return 1
        self.user.EnumWindows(look, None)
        return found[0] if found else None

    def row(self, x, y, width):
        """Which pixels of a piece of a row are light."""
        self.gdi.BitBlt(self.copy, 0, 0, width, 1, self.screen, x, y, 0x00CC0020)       # SRCCOPY
        self.gdi.GdiFlush()
        return [green > 127 for green in ctypes.string_at(self.pixels, width * 4)[1::4]]

    def number(self):
        """Of the picture that the window shows; 0 for none yet."""
        row = self.row(0, BLOCK // 2, 16 * BLOCK)
        value = sum(row[i * BLOCK + BLOCK // 2] << i for i in range(16))
        return value if value < 1 << 15 else 0

    def letter(self):
        x, y, _width, height = LETTER
        return self.row(x + 5, y + height // 2, 1)[0]

    def until(self, read, value, limit=5):
        """Look until the window shows `value`, and say when."""
        end = time.perf_counter_ns() + limit * 10 ** 9
        while read() != value:
            self.check()
            if time.perf_counter_ns() > end:
                raise Failure(f"the window did not change in {limit} seconds")
            time.sleep(0.0005)
        return time.perf_counter_ns()

    def check(self):
        if self.process.poll() is not None:
            raise Failure(f"the client ended (exit {self.process.returncode}); was its window closed?")

    def click(self, down):
        x, y, _width, height = LETTER
        place = (y + 2 * height) << 16 | x
        if down:
            self.user.PostMessageW(self.handle, 0x200, 0, place)            # WM_MOUSEMOVE
        self.user.PostMessageW(self.handle, 0x201 if down else 0x202, int(down), place)     # WM_LBUTTON...


def median(values):
    ordered = sorted(values)
    return (ordered[(len(ordered) - 1) // 2] + ordered[len(ordered) // 2]) / 2


def bench_round(node, kind, tests):
    """One server, from its start to its end: {name: number}."""
    result = {}
    began = time.perf_counter_ns()
    started = node.ask("start", kind)
    log = LOGS / f"bench-{kind}-{time.strftime('%Y%m%d-%H%M%S')}.log"
    with log.open("wb") as stream:
        client = start_client(started["xpra"], f"ssh://{USER}@{node.name}/{started['display']}", stream,
                              XPRA_DESKTOP_SCALING="off")
    try:
        window = Window(client)
        while not window.number():
            if client.poll() is not None or time.perf_counter_ns() - began > 20 * 10 ** 9:
                raise Failure("the client showed no picture")
            time.sleep(0.0005)
        shown = time.perf_counter_ns()
        result["start"] = (shown - began) / 1e9
        time.sleep(1)
        for name, _title in CLICKS:
            number = window.number()
            node.ask("mode", name)
            window.until(window.number, number + 1)
            time.sleep(1)
            times = []
            for count in range(1, CLICK_COUNT + 1):
                time.sleep(0.1 + 0.05 * random.random())
                began = time.perf_counter_ns()
                window.click(True)
                if name == "letter":
                    ended = window.until(window.letter, count % 2 == 1)
                else:
                    ended = window.until(window.number, number + 1 + count)
                times.append((ended - began) / 1e6)
                time.sleep(0.03)
                window.click(False)
            result[name] = median(times)
        for name, _title in tests:
            node.ask("mode", name)
            if name == "gl":        # the program starts again, with VirtualGL and another window
                try:
                    window = Window(client, GL_TITLE)
                except Failure as failure:
                    result["no gl"] = node.ask("why")["why"] or str(failure)
                    break
            time.sleep(WARM_UP)
            ahead, _trips = node.clock()
            first, seen = node.ask("sample"), {}
            end = time.perf_counter_ns() + SECONDS * 10 ** 9
            while (now := time.perf_counter_ns()) < end:
                seen.setdefault(window.number(), now)
                time.sleep(0.0005)
            window.check()
            last = node.ask("sample")
            answer = node.ask("drawn")
            drawn = dict(answer["pictures"])
            if name == "gl":
                result["renderer"] = answer["renderer"]
            cpu = (last["cpu"] - first["cpu"]) / (last["at"] - first["at"])
            delays = [(when + ahead - drawn[number]) / 1e6
                      for number, when in list(seen.items())[1:] if number in drawn]
            if not delays:
                raise Failure(f"{kind}: no new picture in {SECONDS} seconds")
            result.update({
                name: median(delays), name + " shown": len(delays) / SECONDS,
                name + " cpu": 1000 * cpu / (len(delays) / SECONDS)})
            result.setdefault("memory", last["memory"] / 1e6)
        return result
    finally:
        try:
            node.ask("stop")
            client.wait(5)          # it leaves with its server
        except (SystemExit, subprocess.TimeoutExpired):
            kill(client.pid)


def this_pc():
    import winreg
    with winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE, r"HARDWARE\DESCRIPTION\System\CentralProcessor\0") as key:
        processor = winreg.QueryValueEx(key, "ProcessorNameString")[0].strip()
    return f"{processor}, {os.cpu_count()} threads; client {digest(XPRA)}"


def bench(args):
    if os.name != "nt":
        fail("bench runs on the PC, where the windows are")
    global deadline
    deadline = None
    ctypes.windll.user32.SetProcessDpiAwarenessContext(ctypes.c_void_p(-4))     # real pixels
    ctypes.windll.winmm.timeBeginPeriod(1)
    LOGS.mkdir(parents=True, exist_ok=True)
    here = this_pc()
    node = Node(args.node)
    results = {kind: [] for kind in KINDS}
    try:
        there = node.ask("about")
        trips = [trip / 1e6 for trip in node.clock()[1]]
        tests = [test for test in TESTS if test[0] != "gl" or there["gl"]]
        print("about two minutes; leave the PC alone meanwhile", flush=True)
        for turn in range(ROUNDS):
            for kind in KINDS[::-1] if turn % 2 else KINDS:
                print(f"  {kind}, {turn + 1} of {ROUNDS}", flush=True)
                results[kind].append(bench_round(node, kind, tests))
    except Failure as failure:
        fail(f"{failure}\nlogs: {LOGS}")
    finally:
        node.close()
    text = report(args.node, here, there, trips, results)
    path = LOGS / f"bench-{socket.gethostname()}-{args.node}-{time.strftime('%Y%m%d-%H%M%S')}.txt"
    path.write_text(text + "\n", encoding="utf-8")
    for log in LOGS.glob("bench-*.log"):        # those of a run that failed stay for a while
        log.unlink(missing_ok=True)
    print(f"\n{text}\n\nsaved in {path}")


def report(name, here, there, trips, results):
    """A table, where each number is the median of the rounds."""
    def row(title, key, form):
        cells = []
        for kind in KINDS:
            values = [result[key] for result in results[kind] if key in result]
            cells.append(form.format(median(values)) if values else "-")
        return f"{title:<32}{cells[0]:>10}{cells[1]:>10}"
    lines = [f"Xpra bench, {name}, {time.strftime('%Y-%m-%d %H:%M')}", "",
             f"PC       {here}", f"Node     {there['machine']}", f"Servers  {there['servers']}",
             f"Network  {median(trips):.1f} ms, there and back{', through a proxy' if PROXY else ''}", "",
             f"{'':<32}{KINDS[0]:>10}{KINDS[1]:>10}",
             row("Start", "start", "{:.1f} s"), row("Memory", "memory", "{:.0f} MB"),
             *(row(title, key, "{:.0f} ms") for key, title in CLICKS)]
    for key, title in TESTS:
        lines += ["", title, row("  pictures a second", key + " shown", "{:.0f}"),
                  row("  delay", key, "{:.0f} ms"), row("  CPU for each picture", key + " cpu", "{:.0f} ms")]
    if not there["gl"]:
        lines.append("  no vglrun on the node; XPRA_VGLRUN says where it is")
    lines += sorted({f"  {kind}: {result['no gl']}" for kind in KINDS for result in results[kind] if "no gl" in result})
    lines += sorted({f"  drawn by {result['renderer']}" for kind in KINDS for result in results[kind]
                     if "renderer" in result})
    ratios = []
    for key in ("start", *dict(CLICKS), *dict(TESTS)):      # every time above; that of a test is its delay
        portable, rust = ([result[key] for result in results[kind] if key in result] for kind in KINDS)
        if portable and rust:
            ratios.append(median(portable) / median(rust))
    times = math.prod(ratios) ** (1 / len(ratios))          # the geometric mean, as they are ratios
    return "\n".join([
        *lines, "", f"The program draws {RATE} pictures a second, at most. The CPU is the server's.", "",
        f"Xpra Rust is {max(times, 1 / times):.1f}x {'faster' if times >= 1 else 'slower'} than portable"
        f" (average of the {len(ratios)} times above: {min(ratios):.1f}x to {max(ratios):.1f}x)."])


CLUSTER = {"submit", "list", "attach", "detach", "stop", "status", "diagnose", "forget", "clients"}
DIRECT = {"start", "attach", "detach", "stop", "list", "apps", "windows", "info", "version", "bench"}
NEED_KEY = {"attach", "detach", "stop", "status", "diagnose", "forget"}


def parse(argv):
    # argparse has treated a `--` before the command in different ways over the years
    split = argv.index("--") if "--" in argv else len(argv)
    argv, command = argv[:split], argv[split + 1:]
    common = argparse.ArgumentParser(add_help=False, argument_default=argparse.SUPPRESS)
    common.add_argument("--node", help="use a display on this node, with no scheduler (XPRA_NODE)")
    common.add_argument("--display", type=int, help="the display on --node")
    common.add_argument("--timeout", type=int, metavar="SECONDS", help=f"wait longer than {LIMIT} seconds")
    common.add_argument("-v", "--verbose", action="store_true",
                        help="explain each step: what is run, and what it answers")
    parser = argparse.ArgumentParser(description=__doc__, parents=[common],
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    actions = parser.add_subparsers(dest="action", required=True, metavar="ACTION")
    for name in sorted(CLUSTER | DIRECT):
        action = actions.add_parser(name, parents=[common])
        if name == "submit":
            action.add_argument("--queue")
            action.add_argument("--resource", action="append", default=[], help="qsub -l; repeatable")
            action.add_argument("--app", help="a name for the session")
        if name in ("submit", "start"):
            action.add_argument("--no-attach", action="store_true")
            action.add_argument("command", nargs=argparse.REMAINDER)
        if name == "stop":
            action.add_argument("--all", action="store_true", help="every session on the cluster")
        if name in NEED_KEY:
            action.add_argument("key", nargs="?")
    args = parser.parse_args(argv)
    for name, default in (("node", NODE if args.action in DIRECT else None), ("display", None), ("verbose", False),
                          ("timeout", None),
                          ("key", None), ("all", False), ("command", [])):
        setattr(args, name, getattr(args, name, default))
    args.command += command
    if args.timeout is not None and args.timeout < LIMIT:
        parser.error(f"--timeout takes {LIMIT} seconds or more")
    if args.display is not None and not args.node:
        parser.error("--display needs --node")
    if args.node and args.action not in DIRECT:
        parser.error(f"{args.action} is for the cluster: leave --node out")
    if not args.node and args.action not in CLUSTER:
        parser.error(f"{args.action} needs --node or XPRA_NODE (on the cluster: submit and attach)")
    if args.node and (args.key or args.all):
        parser.error("a session key, or --all, goes without --node and XPRA_NODE")
    if not args.node and args.action in NEED_KEY and bool(args.key) == args.all:
        parser.error(f"{args.action} needs a session key" + (" or --all" if args.action == "stop" else ""))
    if args.key and not re.fullmatch(r"[0-9a-f]{8}", args.key):
        parser.error(f"not a session key: {args.key}")
    return args


def main():
    global verbose, LIMIT, deadline
    sys.stdout.reconfigure(errors="replace")        # a window title can be in any script
    args = parse(sys.argv[1:])
    verbose = args.verbose
    if args.timeout:
        LIMIT, deadline = args.timeout, time.monotonic() + args.timeout
    (bench if args.action == "bench" else direct if args.node else cluster)(args)


# --- on the cluster --------------------------------------------------------------------
#
# This same file, installed there at the path in XPRA_MANAGER. It runs as the user, never as root,
# with the Python of the portable xpra, which has the Xvfb too. The PC calls it over ssh:
#
#   xpra.py _cluster submit          run an application; the request is a line of JSON on stdin
#   xpra.py _cluster wait KEY        follow a session until it is ready or over
#   xpra.py _cluster status KEY
#   xpra.py _cluster list
#   xpra.py _cluster stop KEY|--all
#   xpra.py _cluster forget KEY      delete the files of a session that is over
#   xpra.py _cluster diagnose KEY    on the session's node: is there a window, a client, an error?
#
# Every answer is a JSON object on a line of its own; {"error": ...} is a failure.
# submit and wait stop following when their stdin closes, that is, when the ssh ends.
#
# A session is a directory, ~/.rust-xpra/KEY, in the home that the login host and the nodes
# share, and a job named xpra-KEY. Each file has one writer, so no update is ever lost:
#
#   session.json   submit    what was asked for
#   env.json       submit    the user's environment; the worker deletes it on reading it
#   state.json     worker    starting, ready, stopped or failed, and where (submit creates it)
#   stopped        stop      the session was ended on purpose
#   xpra           worker    what the client runs on the node (--remote-xpra)
#   app, exit      worker    starts the application; the status it ended with
#   app.log, xpra.log        what the application and the job printed
#
# The socket and the X authority stay on the node, in /tmp/xpra-server-UID/DISPLAY.

NODE_LIMIT = LIMIT - 2  # seconds to start or to answer; the PC gives up later, after hearing why
QSTAT_EVERY = 5         # seconds between questions to the scheduler while following

KEY_RE = re.compile(r"[0-9a-f]{8}")
WAITING = ("queued", "held", "starting")

# The login host's own: wrong on another node.
HOST_ONLY = re.compile(r"DISPLAY|XAUTHORITY|TMPDIR|HOST|HOSTNAME|PWD|OLDPWD|SHLVL|_|"
                       r"(SSH|DBUS)_.*|XDG_(RUNTIME_DIR|SEAT|VTNR|SESSION_.*)")
# The user's own: the application gets them, but they could break xpra and its Xvfb.
APP_ONLY = ("LD_LIBRARY_PATH", "LD_PRELOAD")

if os.name == "posix":
    OWNER = pwd.getpwuid(os.getuid())
    BASE = Path(OWNER.pw_dir) / ".rust-xpra"


class Failure(Exception):
    """An error to tell the user, in one line."""


def emit(value):
    print(json.dumps(value, sort_keys=True), flush=True)


def now():
    return datetime.now().astimezone().isoformat(timespec="seconds")


def read(path):
    try:
        return json.loads(Path(path).read_text())
    except FileNotFoundError:
        return {}


def write(path, text, mode=0o600):
    """Replace a file in one step: a reader sees the old one or the new one."""
    if not isinstance(text, str):
        text = json.dumps(text, sort_keys=True)
    temporary = path.with_name(path.name + ".new")
    temporary.write_text(text + "\n")
    temporary.chmod(mode)
    temporary.replace(path)


def last_lines(path, count=1):
    try:
        text = Path(path).read_bytes()[-8192:].decode(errors="replace")
    except OSError:
        return []
    return [line.strip()[:300] for line in text.splitlines() if line.strip()][-count:]


def run(command, timeout=NODE_LIMIT):
    try:
        return subprocess.run(command, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE, text=True, errors="replace", timeout=timeout)
    except OSError as error:
        raise Failure(f"cannot run {command[0]}: {error}")
    except subprocess.TimeoutExpired:
        raise Failure(f"{command[0]} did not answer in {timeout} seconds")


# --- on the cluster: the scheduler -----------------------------------------------------

def job_name(key):
    return "xpra-" + key


def user_jobs():
    """{job name: (id, state)}. A scheduler that does not answer is an error, never "no
    jobs": taken for that, every running session would look finished."""
    result = run(["qstat", "-u", OWNER.pw_name, "-xml"])
    try:
        if result.returncode != 0:
            raise ValueError(result.stderr.strip() or f"exit {result.returncode}")
        jobs = ET.fromstring(result.stdout).iter("job_list")
        return {job.findtext("JB_name"): (job.findtext("JB_job_number"), job.findtext("state"))
                for job in jobs}
    except (ValueError, ET.ParseError) as error:
        raise Failure(f"the scheduler does not answer: {error}")


def job_phase(state):
    """Grid Engine's state letters, which come combined (hqw, Eqw, dr, Rr, tS)."""
    for letters, phase in (("E", "error"), ("d", "stopping"), ("sSTNP", "suspended"),
                           ("rt", "running"), ("h", "held")):
        if any(letter in state for letter in letters):
            return phase
    return "queued"


# --- on the cluster: sessions ----------------------------------------------------------

def session_dir(key):
    if not KEY_RE.fullmatch(key or ""):
        raise Failure(f"not a session key: {key!r}")
    if not (BASE / key / "session.json").is_file():
        raise Failure(f"no session {key}")
    return BASE / key


def all_keys():
    return [path.parent.name for path in BASE.glob("*/session.json")
            if KEY_RE.fullmatch(path.parent.name)]


def status(key, jobs):
    """`jobs` has to be asked for before this reads the files: a worker writes its last
    state before its job goes away."""
    directory = session_dir(key)
    record = {**read(directory / "session.json"), **read(directory / "state.json")}
    job_id, letters = jobs.get(job_name(key), (None, ""))
    if job_id:
        record["job_id"] = job_id
    if record["state"] in OVER:
        return record
    if job_id is None:
        if (directory / "stopped").exists():
            record["state"] = "stopped"
        else:
            record.update(state="failed", error="the job was killed; see xpra.log")
        return record
    phase = job_phase(letters)
    if phase == "running":
        if record["state"] == "queued":     # the worker has not said anything yet
            record["state"] = "starting"
    elif phase != "queued":
        record["state"] = phase
        if phase == "error":
            record["error"] = f"the scheduler cannot run the job; see qstat -j {job_id}"
    return record


def hung_up(seconds):
    """Wait, and tell whether the client's ssh is gone."""
    return bool(select.select([0], [], [], seconds)[0]) and not os.read(0, 1024)


def follow(key):
    jobs, asked, shown = user_jobs(), time.monotonic(), None
    while True:
        if time.monotonic() - asked >= QSTAT_EVERY:
            asked = time.monotonic()
            try:
                jobs = user_jobs()
            except Failure:
                pass        # an outage: the session goes on, and so does the wait
        record = status(key, jobs)
        if record["state"] != shown:
            shown = record["state"]
            emit(record)
        if shown not in WAITING or hung_up(1):
            return


def submit():
    request = json.loads(sys.stdin.readline() or "{}")
    command = request.get("command")
    if not command or not all(isinstance(part, str) for part in command) or not command[0]:
        raise Failure("no command to run")
    BASE.mkdir(mode=0o700, parents=True, exist_ok=True)
    if BASE.is_symlink() or BASE.stat().st_uid != os.getuid():
        raise Failure(f"{BASE} is not yours")
    BASE.chmod(0o700)
    prune(user_jobs())

    key = uuid.uuid4().hex[:8]
    directory = BASE / key
    directory.mkdir(mode=0o700)
    # Not `qsub -V`: that publishes the environment to every user, in `qstat -j`.
    write(directory / "env.json", {name: value for name, value in os.environ.items()
                                   if not HOST_ONLY.fullmatch(name)})
    # Created here and not by the worker: over NFS, a file that was looked for and was not
    # there can take a minute to show up, while a replaced one is seen at once.
    write(directory / "state.json", {"state": "queued"})
    write(directory / "session.json", {
        "key": key, "app": request.get("app") or Path(command[0]).name, "command": command,
        "queue": request.get("queue"), "submitted_at": now()})

    # -notify: SIGUSR2 comes a while before SIGKILL, so the worker can close the session.
    qsub = ["qsub", "-terse", "-notify", "-r", "no", "-N", job_name(key),
            "-j", "y", "-o", str(directory / "xpra.log")]
    if request.get("queue"):
        qsub += ["-q", request["queue"]]
    for resource in request.get("resources") or []:
        qsub += ["-l", resource]
    qsub += ["-v", f"XPRA_SERVER={REMOTE_XPRA}", "-shell", "n", "-b", "y", sys.executable, "-Es", os.path.abspath(__file__),
             "_cluster", "_worker", key]
    result = run(qsub)
    if result.returncode != 0:
        shutil.rmtree(directory)
        raise Failure("qsub: " + (result.stderr.strip() or result.stdout.strip()))
    follow(key)


def prune(jobs):
    for key in all_keys():
        age = time.time() - (BASE / key / "state.json").stat().st_mtime
        if job_name(key) not in jobs and age > KEEP_DAYS * 86400:
            shutil.rmtree(BASE / key, ignore_errors=True)


def stop(key):
    """End a session, or every active one when there is no key."""
    jobs = user_jobs()
    records = [status(each, jobs) for each in ([key] if key else all_keys())]
    for record in records if key else [each for each in records if each["state"] not in OVER]:
        if record["state"] not in OVER + ("stopping",):
            result = run(["qdel", record["job_id"]])
            if result.returncode == 0:
                (session_dir(record["key"]) / "stopped").touch()
                record["state"] = "stopping"
            else:
                record["error"] = "qdel: " + (result.stderr.strip() or result.stdout.strip())
        emit(record)


def forget(key):
    record = status(key, user_jobs())
    if record["state"] not in OVER:
        raise Failure(f"session {key} is {record['state']}; stop it first")
    shutil.rmtree(session_dir(key))
    emit({**record, "state": "forgotten"})


def examine(key):
    """What `xpra info` says, and what was printed."""
    directory = session_dir(key)
    record = read(directory / "state.json")
    report = {"key": key, "host": hostname(), "app_log": last_lines(directory / "app.log", 5),
              "xpra_log": last_lines(directory / "xpra.log", 5)}
    if record["state"] == "ready" and record["node"] == hostname():
        info = run([record["xpra"], "info", ":" + record["display"]], timeout=NODE_LIMIT - 2)
        report["xpra"] = "answers" if info.returncode == 0 else "does not answer"
        report["windows"] = re.findall(r"^windows\.\d+\.title=(.*)$", info.stdout, re.M)
        report["clients"] = "".join(re.findall(r"^clients=(\d+)$", info.stdout, re.M))
        report["app_running"] = "command.0.dead=False" in info.stdout.splitlines()
    emit(report)


# --- on the cluster: the job -----------------------------------------------------------

def hostname():
    return socket.gethostname().split(".", 1)[0]


def app_script(directory, command, environment):
    """The application goes through a script, for what it prints and the status it ends with."""
    exports = [f"export {name}={shlex.quote(value)}" for name, value in environment.items()]
    log, status_file = (shlex.quote(str(directory / name)) for name in ("app.log", "exit"))
    return "\n".join(["#!/bin/sh", *exports,
                      f"{shlex.join(command)} > {log} 2>&1",
                      f"status=$?; echo $status > {status_file}; exit $status"])


def die_with_worker():
    ctypes.CDLL(None).prctl(1, signal.SIGTERM)      # PR_SET_PDEATHSIG


def read_display(descriptor, limit=NODE_LIMIT):
    """xpra writes its display there once it takes connections; it closes it if it fails."""
    text, deadline = b"", time.monotonic() + limit
    while not text.endswith(b"\n"):
        if not select.select([descriptor], [], [], max(0, deadline - time.monotonic()))[0]:
            raise Failure(f"xpra was not ready after {limit} seconds")
        chunk = os.read(descriptor, 64)
        if not chunk:
            raise Failure("xpra ended before it was ready")
        text += chunk
    if text.startswith(b"error: "):
        raise Failure(text.decode().strip().removeprefix("error: "))
    return text.decode().strip()


def worker(key):
    os.umask(0o077)
    directory = session_dir(key)
    session = read(directory / "session.json")
    state = {"job_id": os.environ.get("JOB_ID"), "node": hostname()}
    process, stopping = None, False

    def report(name, **more):
        state.update(state=name, updated_at=now(), **more)
        write(directory / "state.json", state)

    def on_stop(_signal, _frame):
        nonlocal stopping
        stopping = True
        if process:
            process.terminate()

    for number in (signal.SIGUSR2, signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
        signal.signal(number, on_stop)
    signal.signal(signal.SIGUSR1, signal.SIG_IGN)   # -notify's word before a suspension

    report("starting")
    # There for as long as the session is. In TMPDIR, which goes with the job.
    runtime = Path(tempfile.mkdtemp(prefix="rust-xpra-"))
    # systemd-tmpfiles leaves a locked directory alone, and deletes any other after ten days
    lock = os.open(runtime, os.O_RDONLY)
    fcntl.flock(lock, fcntl.LOCK_SH)
    try:
        environment = {**os.environ, **read(directory / "env.json")}
        (directory / "env.json").unlink()
        application = {name: environment.pop(name) for name in APP_ONLY if name in environment}
        write(directory / "app", app_script(directory, session["command"], application))
        write(directory / "xpra", "\n".join([
            "#!/bin/sh", "unset " + " ".join(APP_ONLY),
            # its display may be somebody else's by now
            f'[ -d {shlex.quote(str(runtime))} ] || {{ echo "the session is over" >&2; exit 1; }}',
            f'exec {shlex.quote(REMOTE_XPRA)} "$@"']), 0o700)

        reader, writer = os.pipe()
        process = subprocess.Popen(
            [REMOTE_XPRA, "start", f"--displayfd={writer}", "--session-name=" + session["app"],
             "--", "/bin/sh", str(directory / "app")],
            stdin=subprocess.DEVNULL, env=environment, pass_fds=(writer,), preexec_fn=die_with_worker)
        os.close(writer)
        if stopping:
            process.terminate()
        display = read_display(reader)
        report("ready", display=display, xpra=str(directory / "xpra"))
        process.wait()
        exited = read(directory / "exit")
        if stopping or exited == process.returncode == 0:
            report("stopped")
        elif exited == 0:
            raise Failure(f"{session['app']} ended without opening a window")
        elif exited == {}:
            raise Failure(f"xpra ended with status {process.returncode}")
        else:
            reason = "".join(last_lines(directory / "app.log")) or "it printed nothing"
            report("failed", error=f"{session['app']} ended with status {exited}: {reason}")
    except Exception as error:
        if stopping:
            report("stopped")
        else:
            report("failed", error=str(error) or repr(error))
    finally:
        if process and process.poll() is None:
            process.terminate()
            try:
                process.wait(10)
            except subprocess.TimeoutExpired:
                process.kill()
        shutil.rmtree(runtime, ignore_errors=True)


# --- on the node: bench ----------------------------------------------------------------
#
# The other half of bench, above. `_bench DIR` runs in the directory that the PC made for it and
# copied this file to; it reads a question in each line, and ends, and cleans up, with its stdin.

def digest(path):
    """The client and the Rust server call all their builds 0.5.0."""
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()[:8]


def about():
    system = dict(re.findall(r'^(\w+)="?([^"\n]*)', Path("/etc/os-release").read_text(), re.M))
    processor = Path("/proc/cpuinfo").read_text()
    model = re.search(r"^model name\s*: (.*)", processor, re.M)
    portable = Path(shutil.which(REMOTE_PORTABLE) or REMOTE_PORTABLE).resolve().parent.parent.name
    return {"machine": f"{model.group(1) if model else os.uname().machine}, {os.cpu_count()} threads"
                       f"{', a virtual machine' if ' hypervisor' in processor else ''}, {system.get('PRETTY_NAME')},"
                       f" load {os.getloadavg()[0]:.1f}",
            "servers": f"portable {run([REMOTE_PORTABLE, '--version']).stdout.strip()} ({portable}); rust"
                       f" {run([REMOTE_XPRA, '--version']).stdout.strip()} ({digest(REMOTE_XPRA)})",
            "gl": bool(vglrun())}


def vglrun():
    places = [REMOTE_VGLRUN] if REMOTE_VGLRUN else ["~/virtualgl/bin/vglrun", "/opt/VirtualGL/bin/vglrun", "vglrun"]
    return next(filter(None, (shutil.which(os.path.expanduser(place)) for place in places)), None)


def draw_sources(directory):
    """What the program shows, as tall pictures: a surface that turns, with light on it, as in a 3D
    view; the same with its 256 colours only, as in a seismic section; and a page of text."""
    from PIL import Image, ImageChops, ImageDraw, ImageFont
    width, height = SIZE
    chance = random.Random(1)
    wide, high = width + 400, height + 700      # its corners stay out of sight when it turns

    def waves(across):
        down = across * high // wide
        noise = bytes(chance.randrange(256) for _ in range(across * down))
        return Image.frombytes("L", (across, down), noise).resize((wide, high), Image.BICUBIC)
    surface, middle = Image.blend(waves(12), waves(90), 0.15), (200, 350, 200 + width, 350 + height)
    light = waves(30).crop(middle).point([90 + level * 165 // 255 for level in range(256)])
    light = Image.merge("RGB", [light] * 3)
    colours = [[round(255 * min(1, max(0, 1.5 - abs(level / 255 * 4 - peak)))) for level in range(256)]
               for peak in (3, 2, 1)]
    with (directory / "map").open("wb") as plain, (directory / "view").open("wb") as lit:
        for step in range(TURN):
            turned = surface.rotate(step / 2, Image.BICUBIC).crop(middle)
            turned = Image.merge("RGB", [turned.point(colour) for colour in colours])
            plain.write(turned.tobytes("raw", "BGRX"))
            lit.write(ImageChops.multiply(turned, light).tobytes("raw", "BGRX"))
    text = Image.new("RGB", (width, 3 * height), (30, 30, 30))
    pen, font = ImageDraw.Draw(text), ImageFont.load_default(size=15)
    for line in range(3 * height // 20):
        words = " ".join(f"{chance.choice('depth flow well rate layer time value node'.split())}"
                         f"={chance.randrange(100000)}" for _ in range(chance.randrange(4, 13)))
        pen.text((8, line * 20), f"{line:5}  {words}", fill=(220, 220, 200), font=font)
    (directory / "scroll").write_bytes(text.tobytes("raw", "BGRX"))


class Surface:
    """With OpenGL: a surface that turns, with light on it."""

    def __init__(self, display, window):
        gl = self.gl = ctypes.CDLL("libGL.so.1")
        self.display, self.window = display, window
        pointer, number, real, natural = ctypes.c_void_p, ctypes.c_int, ctypes.c_float, ctypes.c_ulong
        for name, result, arguments in (
                ("glXChooseVisual", pointer, [pointer, number, pointer]),
                ("glXCreateContext", pointer, [pointer, pointer, pointer, number]),
                ("glXMakeCurrent", number, [pointer, natural, pointer]),
                ("glXSwapBuffers", None, [pointer, natural]), ("glGetString", ctypes.c_char_p, [number]),
                ("glFrustum", None, [ctypes.c_double] * 6), ("glTranslatef", None, [real] * 3),
                ("glRotatef", None, [real] * 4), ("glClearColor", None, [real] * 4),
                ("glInterleavedArrays", None, [number, number, pointer]),
                ("glDrawElements", None, [number, number, number, pointer])):
            function = getattr(gl, name)
            function.restype, function.argtypes = result, arguments
        visual = gl.glXChooseVisual(display, 0, (number * 5)(4, 5, 12, 16, 0))  # RGBA, DOUBLEBUFFER, DEPTH_SIZE
        context = visual and gl.glXCreateContext(display, visual, None, 1)
        if not context or not gl.glXMakeCurrent(display, window, context):
            raise Failure("no OpenGL")
        self.renderer = gl.glGetString(0x1F01).decode(errors="replace")

        def height(x, y):
            waves = math.sin(5 * x + 2 * y) + math.sin(4 * y - 3 * x)
            return 0.1 * waves + 0.02 * math.sin(25 * x) * math.sin(23 * y)
        side, step, corners = 150, 0.001, []
        for place in range(side * side):
            x, y = place % side * 2 / (side - 1) - 1, place // side * 2 / (side - 1) - 1
            z = height(x, y)
            level = min(1, max(0, 0.5 + 2.5 * z))
            corners += (level, 1 - abs(2 * level - 1), 1 - level, 1,                # the colour
                        (z - height(x + step, y)) / step, (z - height(x, y + step)) / step, 1,     # the normal
                        x, y, z)
        squares = [place + corner for place in range(side * (side - 1)) if (place + 1) % side
                   for corner in (0, 1, side + 1, side)]
        # DEPTH_TEST, LIGHTING, LIGHT0, COLOR_MATERIAL, NORMALIZE
        for what in (0x0B71, 0x0B50, 0x4000, 0x0B57, 0x0BA1):
            gl.glEnable(what)
        gl.glMatrixMode(0x1701)                     # PROJECTION
        gl.glFrustum(-0.4, 0.4, -0.3, 0.3, 1, 10)
        gl.glMatrixMode(0x1700)                     # MODELVIEW
        corners = (real * len(corners))(*corners)   # read by glDrawElements
        gl.glNewList(1, 0x1300)                     # COMPILE: it goes to the GPU once
        gl.glInterleavedArrays(0x2A26, 0, corners)  # C4F_N3F_V3F
        gl.glDrawElements(7, len(squares), 0x1405, (ctypes.c_uint * len(squares))(*squares))    # QUADS, UNSIGNED_INT
        gl.glEndList()

    def draw(self, shown):
        gl = self.gl
        gl.glDisable(0x0C11)                        # SCISSOR_TEST
        gl.glClearColor(0.1, 0.1, 0.15, 1)
        gl.glClear(0x4100)                          # COLOR and DEPTH
        gl.glLoadIdentity()
        gl.glTranslatef(0, 0, -2.8)
        gl.glRotatef(-50, 1, 0, 0)
        gl.glRotatef(shown, 0, 0, 1)
        gl.glCallList(1)
        gl.glEnable(0x0C11)
        for i in range(16):
            bit = shown >> i & 1
            gl.glScissor(i * BLOCK, SIZE[1] - BLOCK, BLOCK, BLOCK)
            gl.glClearColor(bit, bit, bit, 1)
            gl.glClear(0x4000)
        gl.glXSwapBuffers(self.display, self.window)


def scene(directory, vglrun=None):
    """The program in the window. A picture is drawn off the window and copied there at once, with
    its number in it. `mode` says what comes next: a page or a letter for each click, or pictures
    that move by themselves. For OpenGL it starts itself again with `vglrun`, which is then none."""
    x11 = ctypes.CDLL("libX11.so.6")
    pointer, number, natural = ctypes.c_void_p, ctypes.c_int, ctypes.c_ulong
    for name, result, arguments in (
            ("XOpenDisplay", pointer, [pointer]), ("XDefaultScreen", number, [pointer]),
            ("XRootWindow", natural, [pointer, number]), ("XDefaultVisual", pointer, [pointer, number]),
            ("XDefaultGC", pointer, [pointer, number]), ("XConnectionNumber", number, [pointer]),
            ("XCreateSimpleWindow", natural, [pointer, natural, *[number] * 5, natural, natural]),
            ("XCreatePixmap", natural, [pointer, natural, number, number, number]),
            ("XCreateImage", pointer, [pointer, pointer, *[number] * 3, pointer, *[number] * 4]),
            ("XPutImage", number, [pointer, natural, pointer, pointer, *[number] * 6]),
            ("XCopyArea", number, [pointer, natural, natural, pointer, *[number] * 6]),
            ("XFillRectangle", number, [pointer, natural, pointer, *[number] * 4]),
            ("XSetForeground", number, [pointer, pointer, natural]),
            ("XStoreName", number, [pointer, natural, pointer]),
            ("XSelectInput", number, [pointer, natural, ctypes.c_long]),
            ("XMapWindow", number, [pointer, natural]), ("XFlush", number, [pointer]),
            ("XPending", number, [pointer]), ("XNextEvent", number, [pointer, pointer])):
        function = getattr(x11, name)
        function.restype, function.argtypes = result, arguments
    display = x11.XOpenDisplay(None)
    if not display:
        raise Failure("no display")
    screen, (width, height) = x11.XDefaultScreen(display), SIZE
    root, pen = x11.XRootWindow(display, screen), x11.XDefaultGC(display, screen)
    window = x11.XCreateSimpleWindow(display, root, 0, 0, width, height, 0, 0, 0)
    x11.XStoreName(display, window, (TITLE if vglrun else GL_TITLE).encode())
    x11.XSelectInput(display, window, 1 << 2 | 1 << 15)        # ButtonPress, Expose
    sources = {}
    back = x11.XCreatePixmap(display, root, width, height, 24)
    log = (directory / "pictures").open("w", buffering=1)
    orders = os.open(directory / "mode", os.O_RDWR | os.O_NONBLOCK)
    mode, shown, light = "page" if vglrun else "gl", 0, False
    surface = None if vglrun else Surface(display, window)
    if surface:
        (directory / "renderer").write_text(surface.renderer)

    def fill(colour, *where):
        x11.XSetForeground(display, pen, 0xffffff if colour else 0)
        x11.XFillRectangle(display, back, pen, *where)

    def picture():
        nonlocal shown
        shown += 1
        log.write(f"{shown} {time.time_ns()}\n")
        if surface:
            return surface.draw(shown)
        source = {"page": "view", "letter": "scroll"}.get(mode, mode)
        if source not in sources:       # not all at the start, which is timed
            data = (directory / source).read_bytes()
            tall = len(data) // (4 * width)
            sources[source] = x11.XCreatePixmap(display, root, width, tall, 24)
            x11.XPutImage(display, sources[source], pen, x11.XCreateImage(
                display, x11.XDefaultVisual(display, screen), 24, 2, 0, data, width, tall, 32, 0),
                0, 0, 0, 0, width, tall)
        if source == "scroll":
            top = shown * 40 % (2 * height)
        else:
            step = shown * (5 if mode == "page" else 1) % (2 * TURN - 2)
            top = height * min(step, 2 * TURN - 2 - step)
        x11.XCopyArea(display, sources[source], back, pen, 0, top, width, height, 0, 0)
        for i in range(16):
            fill(shown >> i & 1, i * BLOCK, 0, BLOCK, BLOCK)
        if mode == "letter":
            fill(light, *LETTER)
        x11.XCopyArea(display, back, window, pen, 0, 0, width, height, 0, 0)

    picture()
    x11.XMapWindow(display, window)
    event, connection = (ctypes.c_long * 24)(), x11.XConnectionNumber(display)
    due = time.monotonic()
    while True:
        moving = mode in dict(TESTS)
        x11.XFlush(display)
        if not x11.XPending(display):
            wait = max(0, due - time.monotonic()) if moving else None
            ready = select.select([connection, orders], [], [], wait)[0]
            if orders in ready:
                mode, light = os.read(orders, 64).decode().split()[-1], False
                if mode == "gl":
                    errors = os.open(directory / "gl.log", os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
                    os.dup2(errors, 1)
                    os.dup2(errors, 2)
                    os.execv(vglrun, [vglrun, "-d", "egl", sys.executable, "-Es", __file__, "_scene", str(directory)])
                picture()
                due = time.monotonic() + 1 / RATE
                continue
        while x11.XPending(display):
            x11.XNextEvent(display, event)
            kind = ctypes.cast(event, ctypes.POINTER(number))[0]
            if kind == 12 and not surface:          # Expose
                x11.XCopyArea(display, back, window, pen, 0, 0, width, height, 0, 0)
            elif kind == 4 and mode == "page":      # ButtonPress
                picture()
            elif kind == 4 and mode == "letter":
                light = not light
                fill(light, *LETTER)
                x, y, across, down = LETTER
                x11.XCopyArea(display, back, window, pen, x, y, across, down, x, y)
        if moving and time.monotonic() >= due:
            picture()
            due = max(due + 1 / RATE, time.monotonic())


class Bench:
    def __init__(self, directory):
        self.directory, self.server = directory, None
        draw_sources(directory)
        os.mkfifo(directory / "mode")
        self.orders = os.open(directory / "mode", os.O_RDWR | os.O_NONBLOCK)

    def start(self, kind):
        (self.directory / "pictures").write_text("")
        # out of the way of everybody's displays
        self.display = next(number for number in range(999, 100, -1)
                            if not os.path.exists(f"/tmp/.X11-unix/X{number}")
                            and not os.path.exists(f"/tmp/.X{number}-lock"))
        program = [sys.executable, "-Es", str(self.directory / "xpra.py"), "_scene", str(self.directory),
                   vglrun() or "vglrun"]
        reader, writer = os.pipe()
        if kind == "rust":
            xpra = REMOTE_XPRA
            command = [xpra, "start", f":{self.display}", f"--displayfd={writer}", "--session-name=bench",
                       "--", *program]
        else:                   # as a session of its own, like the other
            runtime, xpra = self.directory / "portable", str(self.directory / "portable.sh")
            runtime.mkdir(mode=0o700, exist_ok=True)
            write(Path(xpra), f'#!/bin/sh\nexec {REMOTE_PORTABLE} --socket-dirs={runtime} "$@"', 0o700)
            command = [REMOTE_PORTABLE, "start", f":{self.display}", f"--displayfd={writer}", "--daemon=no",
                       "--source=no", "--session-name=bench", "--bind=noabstract,auth=peercred",
                       f"--socket-dirs={runtime}", f"--sessions-dir={runtime}", "--socket-permissions=600",
                       "--start-child=" + shlex.join(program), "--exit-with-children=yes",
                       "--terminate-children=yes", "--start-new-commands=no", "--exit-with-client=no"]
        with (self.directory / "server.log").open("wb") as log:
            self.server = subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=log, stderr=log,
                                           pass_fds=(writer,), preexec_fn=die_with_worker)
        os.close(writer)
        try:
            read_display(reader, 25)        # nobody is waiting for a window
        except Failure as failure:
            raise Failure(f"{kind}: {failure}: {''.join(last_lines(self.directory / 'server.log'))}")
        finally:
            os.close(reader)
        return {"display": self.display, "xpra": xpra}

    def processes(self):
        """The server's, its X server's and its proxy's: all but the program's own."""
        everything = {}
        for path in Path("/proc").glob("[0-9]*"):
            try:
                words = (path / "cmdline").read_bytes().decode(errors="replace").split("\0")
                fields = (path / "stat").read_text().rpartition(")")[2].split()
            except OSError:
                continue        # it ended
            everything[int(path.name)] = (int(fields[1]), words, int(fields[11]) + int(fields[12]))
        found = {self.server.pid}
        while more := {pid for pid, (parent, words, _ticks) in everything.items()
                       if parent in found and "_scene" not in " ".join(words)} - found:
            found |= more
        proxies = {pid for pid, (_parent, words, _ticks) in everything.items() if "_proxy" in words
                   and words[words.index("_proxy") + 1].lstrip(":") == str(self.display)}
        return {pid: everything[pid][2] for pid in found | proxies if pid in everything}

    def sample(self):
        ticks, memory = self.processes(), 0
        for pid in ticks:
            try:
                status = Path(f"/proc/{pid}/status").read_text()
                if not status.startswith("Name:\tXvfb"):        # it holds our own pictures
                    memory += int(re.search(r"^VmRSS:\s+(\d+)", status, re.M)[1]) * 1024
            except (OSError, TypeError):
                pass            # it ended
        return {"at": time.monotonic(), "cpu": sum(ticks.values()) / os.sysconf("SC_CLK_TCK"),
                "memory": memory}

    def stop(self):
        started = self.processes() if self.server else ()
        if self.server and self.server.poll() is None:
            self.server.terminate()
            try:
                self.server.wait(8)
            except subprocess.TimeoutExpired:
                self.server.kill()
        for pid in started:     # a portable one that was not ready yet leaves its X server behind
            try:
                os.kill(pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
        self.server = None
        return {}

    def answer(self, action, argument=None):
        if action == "about":
            return about()
        if action == "clock":
            return {"ns": time.time_ns()}
        if action == "start":
            return self.start(argument)
        if action == "mode":
            os.write(self.orders, argument.encode() + b"\n")
            return {}
        if action == "why":
            return {"why": " ".join(last_lines(self.directory / "gl.log", 2))}
        if action == "drawn":
            lines = (self.directory / "pictures").read_text().splitlines()
            renderer = "".join(last_lines(self.directory / "renderer"))
            if re.search("llvmpipe|softpipe|swrast", renderer):
                renderer += ", on the CPU: no GPU"
            return {"pictures": [[int(word) for word in line.split()] for line in lines], "renderer": renderer}
        return {"sample": self.sample, "stop": self.stop}[action]()


def bench_node(directory):
    worker_bench = None
    try:
        worker_bench = Bench(directory)
        for line in sys.stdin:
            try:
                emit(worker_bench.answer(*json.loads(line)))
            except Failure as failure:
                emit({"error": str(failure)})
    finally:
        if worker_bench:
            worker_bench.stop()
        shutil.rmtree(directory, ignore_errors=True)


def manage(argv):
    parser = argparse.ArgumentParser(prog="xpra.py _cluster")
    parser.add_argument("action", choices=("submit", "wait", "status", "list", "stop", "forget",
                                           "diagnose", "_worker"))
    parser.add_argument("key", nargs="?")
    parser.add_argument("--all", action="store_true")
    args = parser.parse_args(argv)
    if os.getuid() == 0:
        raise Failure("xpra.py _cluster runs as the user, not as root")
    if args.action == "submit":
        submit()
    elif args.action == "wait":
        follow(args.key)
    elif args.action == "status":
        emit(status(args.key, user_jobs()))
    elif args.action == "list":
        jobs = user_jobs()
        for record in sorted((status(key, jobs) for key in all_keys()),
                             key=lambda record: record["submitted_at"]):
            emit(record)
    elif args.action == "stop":
        stop(None if args.all else args.key or "-")
    elif args.action == "forget":
        forget(args.key)
    elif args.action == "diagnose":
        examine(args.key)
    else:
        worker(args.key)


if __name__ == "__main__":
    try:
        if sys.argv[1:2] == ["_cluster"]:
            manage(sys.argv[2:])
        elif sys.argv[1:2] == ["_bench"]:
            bench_node(Path(sys.argv[2]))
        elif sys.argv[1:2] == ["_scene"]:
            scene(Path(sys.argv[2]), *sys.argv[3:])
        else:
            main()
    except Failure as failure:
        emit({"error": str(failure)})
        sys.exit(1)
    except (BrokenPipeError, KeyboardInterrupt):
        sys.exit(1)

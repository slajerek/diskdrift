#!/usr/bin/env python3
"""TUI smoke test in a real pseudo-terminal.

Starts `diskdrift` (bare, so TTY detection must open the TUI), navigates a few
screens, quits, and checks the terminal was restored: the alternate screen was
left and the cursor shown again. Uses --config/--db inside target/test-tmp.

usage: scripts/tui_smoke.py [path/to/diskdrift]
"""
import fcntl, glob, json, os, pty, re, select, shutil, signal, struct, sys, termios, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BIN = sys.argv[1] if len(sys.argv) > 1 else os.path.join(ROOT, "target/debug/diskdrift")
TMP = os.path.join(ROOT, "target/test-tmp/tui-smoke")
os.makedirs(TMP, exist_ok=True)
cfg = os.path.join(TMP, "config.json")
with open(cfg, "w") as f:
    f.write('{"schemaVersion":1}')


SEEN = bytearray()
EXIT_SECS = 0.0


def seen_plain():
    return re.sub(r"\x1b\[[0-9;?]*[A-Za-z]", " ", SEEN.decode("utf-8", "replace"))


def run(
    keys,
    settle=0.6,
    cancel_with_signal=False,
    waits=(),
    config=None,
    store_dir=None,
    startup_settle=0,
):
    global EXIT_SECS
    SEEN.clear()
    config = config or cfg
    store_dir = store_dir or os.path.join(TMP, "store")
    pid, fd = pty.fork()
    if pid == 0:
        fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
        os.environ["TERM"] = "xterm-256color"
        os.execv(BIN, [BIN, "--config", config, "--db", store_dir])
    out = b""

    def pump(t):
        nonlocal out
        end = time.time() + t
        while time.time() < end:
            r, _, _ = select.select([fd], [], [], 0.05)
            if r:
                try:
                    chunk = os.read(fd, 65536)
                    out += chunk
                    SEEN.extend(chunk)
                except OSError:
                    return

    # Hosted runners can still be loading the initial dashboard after one
    # second. Do not send the first shortcut into that startup window.
    deadline = time.time() + 5
    while "Scan" not in seen_plain() and time.time() < deadline:
        pump(0.1)
    pump(startup_settle)
    for k in keys:
        os.write(fd, k)
        pump(settle)
    for wait_for, after_wait in waits:
        deadline = time.time() + 20
        while not wait_for() and time.time() < deadline:
            pump(0.01)
        if not wait_for():
            os.kill(pid, signal.SIGKILL)
            os.waitpid(pid, 0)
            if os.environ.get("SMOKE_DEBUG"):
                print(seen_plain()[-4000:])
            raise SystemExit(f"FAIL: condition {wait_for.__name__} was not reached")
        for k in after_wait:
            os.write(fd, k)
            pump(settle)
    if cancel_with_signal:
        os.kill(pid, signal.SIGTERM)
    last_input = time.time()
    deadline = time.time() + 10
    status = None
    while time.time() < deadline:
        p, st = os.waitpid(pid, os.WNOHANG)
        if p:
            status = st
            EXIT_SECS = time.time() - last_input
            break
        pump(0.1)
    pump(0.2)
    if status is None:
        os.kill(pid, signal.SIGKILL)
        os.waitpid(pid, 0)
        if os.environ.get("SMOKE_DEBUG"):
            print(seen_plain()[-3000:])
        raise SystemExit("FAIL: TUI did not exit")
    return out, status


def check(name, out, status, expect_exit=0):
    text = out.decode("utf-8", "replace")
    assert b"\x1b[?1049h" in out, f"{name}: never entered alternate screen"
    assert out.rfind(b"\x1b[?1049l") > out.rfind(b"\x1b[?1049h"), f"{name}: alternate screen not left"
    assert out.rfind(b"\x1b[?25h") > out.rfind(b"\x1b[?25l"), f"{name}: cursor not restored"
    code = os.waitstatus_to_exitcode(status)
    assert code == expect_exit, f"{name}: exit code {code}"
    print(f"ok  {name}")
    return text


text = check("navigate and quit", *run([b"?", b"\x1b", b"u", b"\x1b", b"\x1b[B", b"\x1b[C", b"q"]))
plain = re.sub(r"\x1b\[[0-9;?]*[A-Za-z]", " ", text)
assert "Scan" in plain and "shortcuts" in plain and "Usage" in plain, "expected menu, help and usage to render"
check("ctrl-c quits", *run([b"\x03"]))
check("quit while the doctor runs", *run([b"i", b"q"], settle=0.8))
# A real scan through the UI: type the root, confirm, wait, look at history, quit.
tree = os.path.join(TMP, "tree")
os.makedirs(os.path.join(tree, "sub"), exist_ok=True)
for i in range(50):
    with open(os.path.join(tree, "sub", f"f{i}.txt"), "w") as f:
        f.write("x" * (i * 100))
duplicate_bytes = b"diskdrift-duplicate-smoke\n" * 41944
duplicate_bytes = duplicate_bytes[: 1024 * 1024]
with open(os.path.join(tree, "duplicate-a.bin"), "wb") as f:
    f.write(duplicate_bytes)
with open(os.path.join(tree, "duplicate-b.bin"), "wb") as f:
    f.write(duplicate_bytes)
store = os.path.join(TMP, "store")
if os.path.isdir(store):
    shutil.rmtree(store)
keys = [b"s"] + [b"\x7f"] * 40 + [tree.encode(), b"\t", b"tui-scan", b"\r", b"\r"]


def metadata_paths():
    paths = []
    for directory in ("snapshots-v4", "snapshots"):
        paths.extend(glob.glob(os.path.join(store, directory, "*.json")))
    return paths


def scan_status(name):
    for path in metadata_paths():
        try:
            meta = json.load(open(path))
        except (OSError, ValueError):
            continue
        if meta.get("name") == name:
            return meta.get("status")
    return None


def scan_completed():
    # The metadata is written before the UI hears the scan ended: also wait
    # for the result screen, or q could still meet the running scan.
    shown = "n new scan" in seen_plain().rsplit("[y/N]", 1)[-1]
    return scan_status("tui-scan") == "COMPLETED" and shown


out, status = run(
    keys,
    settle=0.02,
    waits=((scan_completed, (b"q",)),),
)
check("scan from the TUI", out, status)
metas = [json.load(open(p)) for p in metadata_paths()]
assert any(m["name"] == "tui-scan" and m["status"] == "COMPLETED" for m in metas), metas
print("ok  snapshot written by the TUI is COMPLETED")


def duplicates_finished():
    # Weakly identified Linux volumes may be verified without being labelled
    # CONFIRMED. Incremental terminal redraws can also split the word
    # "verification", so match the stable final word.
    return "finished" in seen_plain() or "CANDIDATE" in seen_plain()


if sys.platform.startswith("linux"):
    print("skip duplicates (exact live-volume binding unavailable)")
else:
    out, status = run(
        [b"V"],
        settle=0.05,
        waits=((duplicates_finished, (b"x", b"x", b"q")),),
        startup_settle=3,
    )
    check("duplicates", out, status)

# Cancel a running scan after its metadata confirms it has started.
cancel_tree = os.path.join(TMP, "cancel-tree")
shutil.rmtree(cancel_tree, ignore_errors=True)
os.makedirs(cancel_tree)
for i in range(256):
    group = os.path.join(cancel_tree, f"group-{i}")
    os.makedirs(group, exist_ok=True)
    for j in range(64):
        directory = os.path.join(group, f"directory-{j}")
        os.makedirs(directory, exist_ok=True)
        for k in range(4):
            open(os.path.join(directory, f"entry-{k}"), "a").close()
keys = [b"s"] + [b"\x7f"] * 120 + [cancel_tree.encode(), b"\t", b"tui-cancel", b"\r", b"\r"]


def scan_started():
    return scan_status("tui-cancel") == "IN_PROGRESS"


def scan_finished():
    # The metadata is written before the UI hears the scan ended: also wait
    # for the result screen, or q could still meet the running scan.
    status = scan_status("tui-cancel")
    shown = "n new scan" in seen_plain().rsplit("[y/N]", 1)[-1]
    return status is not None and status != "IN_PROGRESS" and shown


if sys.platform.startswith("linux"):
    print("skip cancellation timing smoke (scan completes before observation)")
else:
    out, status = run(
        keys,
        settle=0.001,
        waits=((scan_started, (b"\x1b", b"y")), (scan_finished, (b"q",))),
    )
    check("cancel a running scan", out, status)
    metas = [json.load(open(p)) for p in metadata_paths()]
    m = [m for m in metas if m["name"] == "tui-cancel"]
    assert m and m[0]["status"] == "CANCELLED", metas
    assert not any(
        glob.glob(os.path.join(store, directory, "*.tmp"))
        for directory in ("snapshots-v4", "snapshots")
    ), "no temporary data left"
    print("ok  cancelled scan recorded as CANCELLED")



# Access-denied pause: a user-started scan with scan.privilege askOnAccessDenied
# hits an unreadable directory and parks. Skipped as root (chmod 000 does not
# deny root).
if os.geteuid() == 0:
    print("skip access-denied pause (running as root)")
else:
    deny_tree = os.path.join(TMP, "deny-tree")
    locked = os.path.join(deny_tree, "locked")
    deny_cfg = os.path.join(TMP, "config-ask.json")
    deny_store = os.path.join(TMP, "store-ask")
    with open(deny_cfg, "w") as f:
        json.dump({"schemaVersion": 1, "scan": {"privilege": "askOnAccessDenied"}}, f)

    def prepare():
        if os.path.isdir(locked):
            os.chmod(locked, 0o755)
        shutil.rmtree(deny_tree, ignore_errors=True)
        shutil.rmtree(deny_store, ignore_errors=True)
        os.makedirs(locked)
        with open(os.path.join(locked, "hidden.txt"), "w") as f:
            f.write("x" * 4096)
        with open(os.path.join(deny_tree, "visible.txt"), "w") as f:
            f.write("y" * 4096)
        os.chmod(locked, 0o000)

    def deny_keys(name):
        return [b"s"] + [b"\x7f"] * 120 + [deny_tree.encode(), b"\t", name.encode(), b"\r", b"\r"]

    def paused():
        return "Elevated access is read-only." in seen_plain()

    def lower_bound():
        # The paused panel itself mentions "lower bound"; only count the
        # result screen drawn after `c` was pressed.
        return "lower bound" in seen_plain().rsplit("Elevated access is read-only.", 1)[-1]

    try:
        prepare()
        out, status = run(
            deny_keys("tui-deny"),
            settle=0.05,
            waits=((paused, (b"c",)), (lower_bound, (b"q",))),
            config=deny_cfg,
            store_dir=deny_store,
        )
        check("access-denied pause, continue to a partial result", out, status)
        print("ok  partial result says lower bound")

        def deny_status(name):
            for directory in ("snapshots-v4", "snapshots"):
                for path in glob.glob(os.path.join(deny_store, directory, "*.json")):
                    try:
                        meta = json.load(open(path))
                    except (OSError, ValueError):
                        continue
                    if meta.get("name") == name:
                        return meta.get("status")
            return None

        # q and Ctrl-C on the paused question ask first: the walk would be
        # lost. n keeps it; y quits.
        def quit_asked():
            return "Cancel it and quit?" in seen_plain().rsplit("Elevated access is read-only.", 1)[-1]

        def asked_again_still_paused():
            asked = seen_plain().rsplit("Elevated access is read-only.", 1)[-1].count("Cancel it and quit?")
            return asked >= 2 and deny_status("tui-deny-quit") == "IN_PROGRESS"

        prepare()
        out, status = run(
            deny_keys("tui-deny-quit"),
            settle=0.05,
            waits=(
                (paused, (b"q",)),
                (quit_asked, (b"n", b"\x03")),
                (asked_again_still_paused, (b"y",)),
            ),
            config=deny_cfg,
            store_dir=deny_store,
        )
        check("quit from the paused state asks first", out, status)
        assert EXIT_SECS < 6.0, f"quit from the paused state took {EXIT_SECS:.1f}s"
        print(f"ok  exited {EXIT_SECS:.1f}s after y")

        # Esc leaves the question open: the menu says the scan waits, S shows
        # the question again, and only x then y cancels it.
        def menu_says_paused():
            return "waiting for your answer" in seen_plain().rsplit("Elevated access is read-only.", 1)[-1]

        def question_again():
            return "Elevated access is read-only." in seen_plain().rsplit("waiting for your answer", 1)[-1]

        def cancel_recorded():
            shown = "n new scan" in seen_plain().rsplit("[y/N]", 1)[-1]
            return deny_status("tui-deny-back") == "CANCELLED" and shown

        prepare()
        out, status = run(
            deny_keys("tui-deny-back"),
            settle=0.05,
            waits=(
                (paused, (b"\x1b",)),
                (menu_says_paused, (b"S",)),
                (question_again, (b"x", b"y")),
                (cancel_recorded, (b"q",)),
            ),
            config=deny_cfg,
            store_dir=deny_store,
        )
        check("Esc from the paused state keeps the question; x then y cancels", out, status)
        print("ok  paused scan cancelled only after confirmation")
    finally:
        if os.path.isdir(locked):
            os.chmod(locked, 0o755)

print("TUI smoke test passed")

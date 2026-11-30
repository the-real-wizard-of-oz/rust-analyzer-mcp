#!/usr/bin/env python3
"""A scripted stand-in for rust-analyzer, for tests that need rust-analyzer to
misbehave on cue: stay busy loading, refuse a request, never answer, or exit.

It speaks just enough LSP for the MCP server to start against it. What it does
beyond that comes from the JSON in $FAKE_RA_SCENARIO:

  quiescent_after_ms  number | null   when to report the workspace as loaded;
                                      null (default) means never
  loading_again_after_ms  number      when to report the workspace as loading
                                      again, the way a reload does; absent
                                      means never
  responses           {method: [step, ...]}
                                      what to do with each request of a method,
                                      one step per request; the last step repeats.
                                      A step is one of
                                        {"result": <json>}
                                        {"error": {"code": n, "message": "..."}}
                                        {"hang": true}          never answer
                                        {"die": {"stderr": "...", "code": n}}
                                      A result or an error can carry
                                      "after_ms": n to be sent that much later.
  checks              {"runs": [run, ...], "uri": "file://..."} | absent
                                      what a request for a cargo check
                                      (`rust-analyzer/runFlycheck`) sets off;
                                      absent means no check is ever reported.
                                      Each run is reported as one check:
                                        {"begin_after_ms": n,   pause, then begin
                                         "end_after_ms": n | null,
                                                                pause, then end;
                                                                null: never ends
                                         "publish": [diagnostic, ...]}
                                                                published just
                                                                before the end
                                      A run can carry "die_after_ms": n instead
                                      of an end: the process exits that long
                                      after the check began.
                                      Several runs play one after the other, the
                                      way a cancelled check is followed by the
                                      one it made way for. Diagnostics are
                                      published for the document the request
                                      names; when it names none, for "uri", or
                                      without that for every document opened.
                                      Further keys of "checks":
                                        "saves_check_too": true
                                            a save sets off a check of the saved
                                            document, as a request for one does
                                        "newest_wins": true
                                            a check set off while another is in
                                            flight ends that one at once, with
                                            nothing published, and takes its
                                            place: one package checked at a time
                                        "publish_only_for": "suffix"
                                            only a check of a document whose URI
                                            ends like this publishes anything

  stop_reading_after  method          once a message of this method arrived,
                                      nothing more is read from stdin and
                                      nothing is answered: a process that is
                                      alive and no longer listens, so that
                                      whatever is written to it piles up in
                                      the pipe until a writer blocks

Requests without a scripted step are answered with `null` (`initialize` with
empty capabilities). Every message
received, and each status sent, is appended to $FAKE_RA_LOG as one JSON line,
after a first line with the process id.
"""
import json
import os
import sys
import threading
import time

scenario = json.loads(os.environ.get("FAKE_RA_SCENARIO", "{}"))
log_path = os.environ.get("FAKE_RA_LOG")
responses = {m: list(steps) for m, steps in scenario.get("responses", {}).items()}
write_lock = threading.Lock()


def log(entry):
    if log_path:
        with open(log_path, "a") as f:
            f.write(json.dumps(entry) + "\n")


log({"started": os.getpid()})
started_by = os.getppid()


def send(message):
    body = json.dumps(message).encode()
    with write_lock:
        sys.stdout.buffer.write(b"Content-Length: %d\r\n\r\n" % len(body) + body)
        sys.stdout.buffer.flush()


def send_status(quiescent):
    log({"sent": "serverStatus", "quiescent": quiescent})
    send({
        "jsonrpc": "2.0",
        "method": "experimental/serverStatus",
        "params": {"health": "ok", "quiescent": quiescent, "message": None},
    })


def check_progress(kind):
    log({"sent": "flycheck", "kind": kind})
    value = {"kind": kind}
    if kind == "begin":
        value["title"] = "cargo check"
    send({
        "jsonrpc": "2.0",
        "method": "$/progress",
        "params": {"token": "rust-analyzer/flycheck/0", "value": value},
    })


check_lock = threading.Lock()
opened = []
# Counts the checks set off; with "newest_wins" only the latest goes on.
newest = [0]


def superseded(mine):
    return scenario["checks"].get("newest_wins") and newest[0] != mine


def pause(ms, mine):
    """Sleeps `ms`, or less when the check was superseded. True if it was."""
    until = time.time() + ms / 1000.0
    while time.time() < until:
        if superseded(mine):
            return True
        time.sleep(0.005)
    return superseded(mine)


def publish(uri, diagnostics):
    send({
        "jsonrpc": "2.0",
        "method": "textDocument/publishDiagnostics",
        "params": {"uri": uri, "diagnostics": diagnostics},
    })


def play_runs(uri, mine):
    checks = scenario["checks"]
    targets = [uri] if uri else ([checks["uri"]] if checks.get("uri") else list(opened))
    only_for = checks.get("publish_only_for")
    for run in checks.get("runs", []):
        if pause(run.get("begin_after_ms", 0), mine):
            return
        check_progress("begin")
        if "die_after_ms" in run:
            time.sleep(run["die_after_ms"] / 1000.0)
            sys.stderr.write("the check took rust-analyzer down with it\n")
            sys.stderr.flush()
            os._exit(101)
        if run.get("end_after_ms") is None:
            return
        if pause(run["end_after_ms"], mine):
            check_progress("end")  # cancelled: over, with nothing to show
            return
        if "publish" in run:
            for target in targets:
                if only_for is None or target.endswith(only_for):
                    publish(target, run["publish"])
        check_progress("end")


def run_checks(uri):
    newest[0] += 1
    mine = newest[0]
    if scenario["checks"].get("newest_wins"):
        play_runs(uri, mine)
    else:
        with check_lock:
            play_runs(uri, mine)


def read_message():
    length = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        line = line.strip()
        if not line:
            break
        if line.lower().startswith(b"content-length:"):
            length = int(line.split(b":")[1])
    return json.loads(sys.stdin.buffer.read(length))


def next_step(method):
    steps = responses.get(method)
    if not steps:
        return {"result": None}
    return steps.pop(0) if len(steps) > 1 else steps[0]


while True:
    message = read_message()
    if message is None:
        break
    method = message.get("method")
    if method is None:
        continue  # an answer to one of our own requests; none are sent
    log({"received": method, "params": message.get("params")})
    if scenario.get("stop_reading_after") == method:
        # Not reading, it would never learn that the server is gone; a test
        # that ends by killing the server must not leave this process behind.
        while os.getppid() == started_by:
            time.sleep(0.1)
        os._exit(0)

    if "id" not in message:
        document = (message.get("params") or {}).get("textDocument") or {}
        if method == "initialized":
            send_status(False)
            delay = scenario.get("quiescent_after_ms")
            if delay is not None:
                threading.Timer(delay / 1000.0, send_status, args=(True,)).start()
            again = scenario.get("loading_again_after_ms")
            if again is not None:
                threading.Timer(again / 1000.0, send_status, args=(False,)).start()
        elif method == "textDocument/didOpen":
            opened.append(document.get("uri"))
        elif "checks" in scenario and (
            method == "rust-analyzer/runFlycheck"
            or (method == "textDocument/didSave" and scenario["checks"].get("saves_check_too"))
        ):
            threading.Thread(target=run_checks, args=(document.get("uri"),), daemon=True).start()
        elif method == "exit":
            break
        continue

    if method == "initialize" and method not in responses:
        send({"jsonrpc": "2.0", "id": message["id"], "result": {"capabilities": {}}})
        continue

    step = next_step(method)
    if "die" in step:
        sys.stderr.write(step["die"].get("stderr", ""))
        sys.stderr.flush()
        os._exit(step["die"].get("code", 1))
    if step.get("hang"):
        continue
    if "error" in step:
        answer = {"jsonrpc": "2.0", "id": message["id"], "error": step["error"]}
    else:
        answer = {"jsonrpc": "2.0", "id": message["id"], "result": step.get("result")}
    if step.get("after_ms"):
        threading.Timer(step["after_ms"] / 1000.0, send, args=(answer,)).start()
    else:
        send(answer)

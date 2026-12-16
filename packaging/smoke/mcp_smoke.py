#!/usr/bin/env python3
"""Exercise all four MCP servers over stdio with disposable fixtures."""

import base64
import hashlib
import json
import os
import queue
import subprocess
import sys
import tempfile
import threading
import time
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path

BIN = Path(sys.argv[1] if len(sys.argv) > 1 else "./target/debug/hyprpilot").resolve()
STUB = Path(__file__).resolve().with_name("stub-agent.sh")
TASKS_EXT = "io.modelcontextprotocol/tasks"
CLIENT = {"name": "smoke", "version": "1"}
META = {
    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
    "io.modelcontextprotocol/clientInfo": CLIENT,
    "io.modelcontextprotocol/clientCapabilities": {"extensions": {TASKS_EXT: {}}},
}


def check(label, ok, detail=""):
    if not ok:
        raise AssertionError(f"{label}: {detail}")
    print(f"  [PASS] {label}")


class Server:
    def __init__(self, process, modern):
        self.p = process
        self.modern = modern
        self.q = queue.Queue()
        self.events = queue.Queue(maxsize=256)
        self.n = 0
        threading.Thread(target=self.read, daemon=True).start()

    def read(self):
        for line in self.p.stdout:
            self.q.put(line)
        self.q.put(None)

    def send(self, method, params, *, notification=False):
        message = {"jsonrpc": "2.0", "method": method}
        if not notification:
            self.n += 1
            message["id"] = self.n
        if self.modern:
            params = {**params, "_meta": META}
        message["params"] = params
        self.p.stdin.write(json.dumps(message) + "\n")
        self.p.stdin.flush()

    def receive(self, deadline):
        line = self.q.get(timeout=max(0, deadline - time.monotonic()))
        if line is None:
            raise EOFError("MCP server closed stdout")
        msg = json.loads(line)
        if "method" in msg:
            self.events.put_nowait(msg)
        return msg

    def call(self, method, params=None, *, expect_error=False):
        self.send(method, params or {})
        deadline = time.monotonic() + 10
        while True:
            msg = self.receive(deadline)
            if "method" in msg:
                continue
            if msg.get("id") != self.n or ("error" in msg) != expect_error:
                raise AssertionError(f"{method}: {msg}")
            if not expect_error and "result" not in msg:
                raise AssertionError(f"{method}: missing result")
            return msg

    def check_tools(self, *expected):
        names = [tool["name"] for tool in self.call("tools/list")["result"]["tools"]]
        check("tool catalogue", sorted(names) == sorted(expected), names)

    def tool(self, name, **arguments):
        reply = self.call("tools/call", {"name": name, "arguments": arguments})["result"]
        if reply.get("isError"):
            raise AssertionError(f"{name}: {reply}")
        return reply

    def initialize(self):
        info = self.call("initialize", {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": CLIENT,
        })["result"]
        self.send("notifications/initialized", {}, notification=True)
        return info

    def notifications(self, expected):
        seen = set()
        deadline = time.monotonic() + (5 if expected else 1)
        while True:
            if self.events.empty():
                try:
                    msg = self.receive(deadline)
                except queue.Empty:
                    break
                if "method" not in msg:
                    raise AssertionError(msg)
            msg = self.events.get_nowait()
            method = msg["method"].removeprefix("notifications/")
            seen.add(msg["params"]["uri"] if method == "resources/updated" else method)
            if expected and seen == expected:
                break
        check("watch notifications", seen == expected, f"{seen} != {expected}")


@contextmanager
def server(name, *args, modern=False):
    with tempfile.TemporaryDirectory() as home:
        env = {k: v for k, v in os.environ.items()
               if not k.startswith(("HYPRPILOT_", "XDG_"))}
        env.update(HOME=home, TMPDIR=home, NO_PROXY="127.0.0.1")
        cmd = [BIN, "mcp", name, *args]
        with subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              cwd=home, env=env, text=True) as process:
            try:
                yield Server(process, modern)
            finally:
                process.stdin.close()
                try:
                    code = process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.kill()
                    raise
            if code:
                raise subprocess.CalledProcessError(code, cmd)


def general():
    with server("serve") as s:
        check("general server", s.initialize()["serverInfo"]["name"] == "hyprpilot")
        s.check_tools("open")


def reference_fixture(root):
    shared = root / "references"
    shared.mkdir()
    (shared / "output-diff.md").write_text("SHARED-OUTPUT-DIFF-BODY\n")
    (shared / "titled.md").write_text("---\nname: renamed\nowner: captain\n---\nTITLED-BODY\n")
    (shared / "dup.md").write_text("SHARED-DUP-BODY\n")
    skill = root / "refskill"
    (skill / "local").mkdir(parents=True)
    (skill / "local/dup.md").write_text("LOCAL-DUP-BODY\n")
    (skill / "binary").write_bytes(b"\xff\x00")
    (skill / "SKILL.md").write_text(
        "---\nname: refskill\ntitle: Ref Skill\ndescription: fixture\nreferences:\n"
        "  - ../references/output-diff.md\n"
        "  - ../references/titled.md\n"
        "  - ../references/dup.md\n"
        "  - ./local/dup.md\n"
        "  - ../references/gone.md\n"
        "---\nSKILL-BODY-MARKER\n"
    )
    other = root / "otherskill"
    other.mkdir()
    (other / "SKILL.md").write_text(
        "---\nname: otherskill\ndescription: fixture\nreferences:\n"
        "  - ../references/output-diff.md\n---\nOTHER-BODY\n"
    )


def references(s, refroot):
    check("skills server", s.initialize()["serverInfo"]["name"] == "hyprpilot-skills")
    s.check_tools("list_skills", "read_skill", "list_skill_references", "read_skill_references",
                  "read_skill_files", "list_prompts", "read_prompt", "reload")
    listed = s.tool("list_skills")
    check("list_skills returns text and structured data",
          listed["content"][0]["type"] == "text" and len(listed["structuredContent"]["skills"]) == 2)
    read = s.tool("read_skill", slug="refskill")
    sc = read["structuredContent"]
    manifest = sc["references"]
    text = read["content"][0]["text"]
    check("manifest without bodies", "skill_references:" in text and "SHARED-OUTPUT-DIFF-BODY" not in text)
    check("declaration order", [r["name"] for r in manifest] == ["output-diff", "renamed", "dup", "dup", "gone"], manifest)
    check("reference metadata", manifest[1]["metadata"]["owner"] == "captain" and not manifest[0].get("metadata"))
    check("missing reference", manifest[4]["status"] == "not-found" and "path" not in manifest[4])
    paths = [r["path"] for r in manifest[:4]]
    check("canonical paths in manifest and footer",
          all(str(Path(p).resolve()) == p and p in text for p in paths))
    check("same label, distinct paths", paths[2] != paths[3])
    modified = manifest[0]["modified"]
    check("UTC timestamp", modified.endswith("Z") and len(modified) == 20)
    check("raw declarations not exposed",
          "references" not in sc["metadata"] and "../references/" not in json.dumps(sc))
    bundled = s.tool("read_skill", slug="refskill", bundle=True)
    check("bundle includes bodies", "SHARED-OUTPUT-DIFF-BODY" in bundled["content"][0]["text"])
    refs = s.tool("list_skill_references", slug="refskill")["structuredContent"]
    check("reference list scoped and body-free", refs["slug"] == "refskill"
          and refs["references"] == manifest and "SHARED-OUTPUT-DIFF-BODY" not in json.dumps(refs))
    other = s.tool("list_skill_references", slug="otherskill")["structuredContent"]
    check("both citations address one file", other["references"][0]["path"] == paths[0])

    def fetch(*requested):
        return s.tool("read_skill_references", references=requested)["structuredContent"]["body"]

    first = fetch(paths[0])
    check("one reference", "SHARED-OUTPUT-DIFF-BODY" in first and "TITLED-BODY" not in first)
    several = fetch(*paths[:2])
    check("selected references", "SHARED-OUTPUT-DIFF-BODY" in several and "TITLED-BODY" in several
          and "SHARED-DUP-BODY" not in several)
    check("one body per path", fetch(paths[0], paths[0]).count("SHARED-OUTPUT-DIFF-BODY") == 1)
    check("local duplicate addressable", "LOCAL-DUP-BODY" in fetch(paths[3]))
    alternate = refroot / "references/../references/output-diff.md"
    check("canonicalized request", "SHARED-OUTPUT-DIFF-BODY" in fetch(str(alternate)))
    for name, args in [
        ("list_skill_references", {"slug": "nope"}),
        ("read_skill_references", {}),
        ("read_skill_references", {"references": [str(refroot / "refskill/SKILL.md")]}),
        ("read_skill_references", {"references": [str(refroot.parent / "prompt.md")]}),
    ]:
        result = s.call("tools/call", {"name": name, "arguments": args})["result"]
        check(f"{name} refuses {args}", result.get("isError") is True)

    templates = s.call("resources/templates/list")["result"]["resourceTemplates"]
    check("file template", [t["uriTemplate"] for t in templates] == ["skill://{+path}"])
    listed = s.call("resources/list")["result"]["resources"]
    check("only index and skills listed", {r["uri"] for r in listed} == {
        "hyprpilot://skills", "skill://refskill/SKILL.md", "skill://otherskill/SKILL.md"})
    s.call("resources/read", {"uri": "hyprpilot://references/refskill/output-diff"}, expect_error=True)


def watch(s, root, prompt):
    skills = s.call("skills/list")["result"]["skills"]
    check("both bundles listed", len(skills) == 2)
    raw = {}
    for skill in skills:
        for entry in skill["resources"]:
            uri = entry["uri"]
            content = s.call("resources/read", {"uri": uri})["result"]["contents"][0]
            data = content["text"].encode() if "text" in content else base64.b64decode(content["blob"], validate=True)
            check(uri, len(data) == entry["size"] and "sha256:" + hashlib.sha256(data).hexdigest() == entry["digest"])
            raw[uri] = data
    uri = "skill://refskill/SKILL.md"
    skill = root / "refskill/SKILL.md"
    check("raw skill bytes", raw[uri] == skill.read_bytes())
    check("binary bytes", raw["skill://refskill/binary"] == b"\xff\x00")
    index = "hyprpilot://skills"
    shared = root / "references/titled.md"
    copy = "skill://refskill/references/titled.md"
    prompt_uri = "hyprpilot://prompts/prompt"
    s.send("subscriptions/listen", {"notifications": {
        "resourcesListChanged": True, "promptsListChanged": True,
        "resourceSubscriptions": [index, uri, shared.as_uri(), copy, prompt_uri],
    }})
    s.notifications({"subscriptions/acknowledged"})
    s.notifications(set())
    (root / "refskill/.SKILL.md.swp").write_text("noise")
    s.notifications(set())
    skill.write_bytes(raw[uri].replace(b"MARKER", b"EDITED"))
    s.notifications({"resources/list_changed", uri, index})
    shared.write_text("changed")
    s.notifications({"resources/list_changed", shared.as_uri(), uri, copy, index})
    prompt.write_text("changed")
    s.notifications({"resources/list_changed", "prompts/list_changed", prompt_uri})
    s.notifications(set())
    s.send("notifications/cancelled", {"requestId": s.n}, notification=True)


def skills(home):
    root = home / "skills"
    root.mkdir()
    prompt = home / "prompt.md"
    prompt.write_text("initial")
    reference_fixture(root)
    with server("skills", "--skill-dir", json.dumps({"dir": str(root)})) as s:
        references(s, root)
    with server("skills", "--skill-dir", json.dumps({"dir": str(root)}),
                "--prompt-file", prompt, modern=True) as s:
        watch(s, root, prompt)
    with server("skills", "--skill-dir", json.dumps({"dir": str(home / "missing")})) as s:
        s.initialize()
        check("tools still served", bool(s.call("tools/list")["result"]["tools"]))
        state = s.tool("list_skills")["structuredContent"]["watch"]
        check("missing root degraded", not state["active"] and state["roots"][0]["state"] == "degraded")


def passthrough():
    class Handler(BaseHTTPRequestHandler):
        def do_POST(self):
            data = self.rfile.read(int(self.headers["Content-Length"]))
            self.send_response(503 if json.loads(data)["fail"] else 200)
            self.end_headers()
            self.wfile.write(data)

    with HTTPServer(("127.0.0.1", 0), Handler) as http:
        url = f"http://127.0.0.1:{http.server_port}/"
        tool = {"name": "echo", "url": url, "inputSchema": {"type": "object"}}
        threading.Thread(target=http.serve_forever, daemon=True).start()
        try:
            with server("passthrough", "--tool", json.dumps(tool)) as s:
                check("passthrough server", s.initialize()["serverInfo"]["name"] == "hyprpilot-passthrough")
                s.check_tools("echo")
                reply = s.tool("echo", fail=False)
                check("verbatim success", reply["content"][0]["text"] == '{"fail":false}')
                error = s.call("tools/call", {"name": "echo", "arguments": {"fail": True}})["result"]
                check("upstream error", error["isError"] and url in error["content"][0]["text"]
                      and "503" in error["content"][0]["text"])
        finally:
            http.shutdown()


def tasks(s):
    def completed(task, answer):
        check("task minted", task["resultType"] == "task")
        deadline = time.monotonic() + 10
        while True:
            result = s.call("tasks/get", {"taskId": task["taskId"]})["result"]
            if result["status"] != "working" or time.monotonic() >= deadline:
                break
            time.sleep(0.05)
        check("task completed", result["status"] == "completed", result)
        check("stable creation time", result["createdAt"] == task["createdAt"])
        check("handle in metadata", result["_meta"]["io.hyprpilot/session"] == handle)
        inner = result["result"]
        data = inner["structuredContent"]
        check("completed turn", inner["content"][0]["type"] == "text" and data["session"] == handle
              and data["exitCode"] == 0 and data["answer"] == answer, data)
        return result

    first = s.tool("spawn", profile="smoke", prompt="go")
    handle = first["_meta"]["io.hyprpilot/session"]
    check("session handle", bool(handle))
    original = completed(first, "STUB OK")
    second = s.tool("session_send", session=handle, prompt="again")
    check("new task, same session", second["taskId"] != first["taskId"]
          and second["_meta"]["io.hyprpilot/session"] == handle)
    s.call("tasks/cancel", {"taskId": first["taskId"]})
    completed(second, "RESUMED")
    check("finished task immutable after resume and cancel",
          s.call("tasks/get", {"taskId": first["taskId"]})["result"] == original)
    s.tool("session_status", session=handle)


def harness(home):
    config = home / "config.toml"
    profiles = ["personal/one", "personal/two", "smoke", "work/one"]
    config.write_text(
        f'[[agents]]\nid = "stub"\nprovider = "claude-code"\ncommand = {json.dumps(str(STUB))}\n'
        + "".join(f'\n[[profiles]]\nid = "{p}"\nagent = "stub"\nharness.enabled = true\nmcp.enabled = false\n'
                  for p in profiles)
    )

    def listed(s):
        reply = s.tool("list_profiles")
        check("legacy tool result", "resultType" not in reply and bool(reply["content"]))
        return sorted(row["id"] for row in reply["structuredContent"]["profiles"])

    def refused(s, profile):
        reply = s.call("tools/call", {"name": "spawn", "arguments": {"profile": profile, "prompt": "go"}})["result"]
        check(f"refused {profile}", reply.get("isError") and "includeProfiles" in reply["content"][0]["text"], reply)

    with server("harness", "--config", config) as s:
        info = s.initialize()
        check("harness server", info["serverInfo"]["name"] == "hyprpilot-harness")
        s.check_tools("list_profiles", "spawn", "session_send", "session_status",
                      "session_list", "session_read", "session_kill")
        caps = info["capabilities"]
        check("channel and tasks", "claude/channel" in caps["experimental"] and TASKS_EXT in caps["extensions"])
        check("unrestricted scope", listed(s) == profiles)

    with server("harness", "--config", config, "--include-profile", "personal/*",
                "--exclude-profile", "personal/two") as s:
        s.initialize()
        check("narrow scope", listed(s) == ["personal/one"])
        refused(s, "work/one")
        refused(s, "personal/two")
        started = s.tool("spawn", profile="personal/one", prompt="go", wait=True)["structuredContent"]
        check("first turn", started["exitCode"] == 0 and started["answer"] == "STUB OK")
        resumed = s.tool("session_send", session=started["session"], prompt="again", wait=True)["structuredContent"]
        check("resume in scope", resumed["exitCode"] == 0 and resumed["session"] == started["session"]
              and resumed["answer"] == "RESUMED", resumed)

    with server("harness", "--config", config, "--no-delegates") as s:
        s.initialize()
        check("empty scope", listed(s) == [] and "includeProfiles" in s.tool("list_profiles")["content"][0]["text"])
        refused(s, "personal/one")

    with server("harness", "--config", config, modern=True) as s:
        tasks(s)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as home:
        general()
        skills(Path(home).resolve())
        harness(Path(home).resolve())
        passthrough()
    print("all checks passed")

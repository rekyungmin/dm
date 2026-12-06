"""Exercise the installed Claude CLI against a loopback mock model.

Run from the repository root with DM_BIN=target/release/dm python3 -B tests/claude_lifecycle.py.
"""

import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from contextlib import ExitStack, contextmanager, suppress
from http.server import ThreadingHTTPServer
from pathlib import Path

from native_roundtrip import MockModel, ModelTraffic, claude_packet, host_process, inbox_result


COMPACTION_SUMMARY = "The fixture conversation was compacted successfully."
CONTEXT_COMMAND = re.compile(r"\bRun (.+? inbox --context --session \S+ --json)\b")


def message_text(content):
    if isinstance(content, str):
        return content
    return "\n".join(block.get("text", "") for block in content)


def context_command(content):
    match = CONTEXT_COMMAND.search(message_text(content))
    return match.group(1) if match else None


class ClaudeTraffic(ModelTraffic):
    def __init__(self, dm):
        super().__init__(dm)
        self.compactions = 0
        self.pending_recovery = None
        self.context_tools = {}
        self.context_reads = []

    def recover_next(self, mailbox, question, answer):
        with self.changed:
            assert self.pending_recovery is None
            self.pending_recovery = mailbox, question, answer

    def record(self, host, messages, claude_tool_id=None):
        latest = next((item for item in reversed(messages) if item.get("role") == "user"), {})
        content = latest.get("content", [])
        with self.changed:
            if isinstance(content, list):
                for block in content:
                    if block.get("type") != "tool_result":
                        continue
                    tool = self.context_tools.pop(block.get("tool_use_id"), None)
                    if tool is not None:
                        return self.answer_context(tool, inbox_result(block["content"]))
            if self.pending_recovery is not None:
                for message in reversed(messages):
                    command = context_command(message.get("content", []))
                    if command:
                        mailbox, question, answer = self.pending_recovery
                        args = shlex.split(command)
                        assert Path(args[0]).samefile(self.dm), command
                        assert args[1:] == ["inbox", "--context", "--session", mailbox, "--json"], command
                        self.context_tools[claude_tool_id] = command, mailbox, question, answer
                        self.pending_recovery = None
                        return command
        return super().record(host, messages, claude_tool_id)

    def answer_context(self, tool, messages):
        command, mailbox, question, answer = tool
        recovered = [row for row in messages if row.get("body") == question]
        assert len(recovered) == 1, messages
        message = recovered[0]
        assert (message["kind"], message["direction"], message["recipient"]) == (
            "ask", "incoming", mailbox,
        ), message
        self.context_reads.append((command, messages))
        self.seen["claude"].extend(messages)
        self.changed.notify_all()
        return shlex.join([
            str(self.dm), "reply", "--session", mailbox, "--to-message", message["id"], "--json", answer,
        ])


class ClaudeModel(MockModel):
    def claude(self, payload):
        latest = next((item for item in reversed(payload["messages"]) if item.get("role") == "user"), {})
        text = message_text(latest.get("content", []))
        self.summarizing = "<summary>" in text and "<analysis>" in text
        if self.summarizing:
            self.server.traffic.compactions += 1
        super().claude(payload)

    def respond(self, content_type, body):
        if getattr(self, "summarizing", False):
            summary = (
                "<analysis>Review the fixture turns.</analysis>\n"
                f"<summary>{COMPACTION_SUMMARY}</summary>"
            )
            body = body.replace(b"Received.", json.dumps(summary)[1:-1].encode())
        super().respond(content_type, body)


def observe_hook(dm, log):
    raw = sys.stdin.read()
    payload = json.loads(raw)
    event = payload["hook_event_name"]
    report = {key: payload.get(key) for key in ("hook_event_name", "session_id", "source", "trigger")}
    report["summarized"] = COMPACTION_SUMMARY in payload.get("compact_summary", "")
    socket_path = os.environ.get("CLAUDE_CODE_MESSAGING_SOCKET", "").removeprefix("uds:")
    if socket_path:
        with suppress(FileNotFoundError):
            metadata = Path(socket_path).stat()
            report["socket"] = [socket_path, metadata.st_dev, metadata.st_ino]

    if event == "SessionStart":
        result = subprocess.run(
            [dm, "connect", "--hook"], input=raw, text=True, capture_output=True, timeout=15,
        )
        report.update(stdout=result.stdout, stderr=result.stderr, exit_code=result.returncode)
    with Path(log).open("a") as handle:
        handle.write(json.dumps(report) + "\n")
    if event == "SessionStart":
        sys.stdout.write(result.stdout)
        sys.stderr.write(result.stderr)
        raise SystemExit(result.returncode)


class ClaudeProcess:
    def __init__(self, child):
        self.child = child
        self.changed = threading.Condition()
        self.results = []
        self.closed = False
        self.reader = threading.Thread(target=self.read_results, daemon=True)
        self.reader.start()

    def read_results(self):
        try:
            for line in self.child.stdout:
                with suppress(json.JSONDecodeError):
                    result = json.loads(line)
                    if result.get("type") == "result":
                        with self.changed:
                            self.results.append(result)
                            self.changed.notify_all()
        finally:
            with self.changed:
                self.closed = True
                self.changed.notify_all()

    def wait_for_result(self, previous):
        with self.changed:
            self.changed.wait_for(lambda: len(self.results) > previous or self.closed, timeout=15)
            assert len(self.results) > previous, self.results
            result = self.results[previous]
            assert result["subtype"] == "success", result

    def prompt(self, text):
        previous = len(self.results)
        self.child.stdin.write(claude_packet(text))
        self.child.stdin.flush()
        self.wait_for_result(previous)

    def finish(self):
        self.child.stdin.close()
        assert self.child.wait(timeout=12) == 0
        self.reader.join(timeout=5)


class Lifecycle:
    def __init__(self, root, dm, claude, server, traffic):
        self.config = root / "claude"
        self.config.mkdir()
        self.work = root / "work"
        self.work.mkdir()
        self.hook_log = root / "hooks.jsonl"
        self.dm = dm
        self.traffic = traffic
        self.env = {
            "HOME": str(root),
            "TMPDIR": str(root),
            "PATH": os.pathsep.join((str(Path(claude).parent), os.defpath)),
            "LANG": "en_US.UTF-8",
            "PYTHONDONTWRITEBYTECODE": "1",
            "CLAUDE_CONFIG_DIR": str(self.config),
            "DM_HOME": str(root / "mail"),
            "ORCA_CLI_COMMAND": "/usr/bin/false",
            "GIT_CONFIG_COUNT": "1",
            "GIT_CONFIG_KEY_0": "protocol.allow",
            "GIT_CONFIG_VALUE_0": "never",
            "ANTHROPIC_BASE_URL": f"http://127.0.0.1:{server.server_port}",
            "ANTHROPIC_API_KEY": "local-fixture",
            "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1",
            "DISABLE_AUTOUPDATER": "1",
            "DISABLE_AUTO_COMPACT": "1",
        }
        self.claude = [
            claude, "-p", "--input-format", "stream-json", "--output-format", "stream-json",
            "--verbose", "--strict-mcp-config", "--tools", "Bash", "--allowedTools",
            f"Bash({dm} inbox *)", f"Bash({dm} reply *)", "--setting-sources", "user",
        ]

    @contextmanager
    def session(self, session_id, *, resume=False):
        option = "--resume" if resume else "--session-id"
        argv = [*self.claude, option, session_id]
        with host_process(argv, self.work, self.env, capture_stdout=True) as child:
            yield ClaudeProcess(child)

    def mail(self, *args, error=None):
        out = subprocess.run(
            [self.dm, *args, "--json"], cwd=self.work, env=self.env,
            text=True, capture_output=True, timeout=20,
        )
        if error is None:
            assert out.returncode == 0, (args, out.stdout, out.stderr)
        else:
            assert out.returncode != 0, (args, out.stdout, out.stderr)
        result = json.loads(out.stdout)
        if error is not None:
            assert result["error"]["code"] == error, result
        return result

    def discovered(self, session_id):
        cutoff = time.monotonic() + 12
        listing = self.mail("list", "--all")
        while time.monotonic() < cutoff:
            for peer in listing["sessions"]:
                if peer["address"] == f"claude/{session_id}" and peer.get("reachable"):
                    assert peer["state"] == "discovered" and not peer["registered"], peer
                    return peer["address"]
            time.sleep(0.05)
            listing = self.mail("list", "--all")
        raise AssertionError(f"Claude did not publish a reachable session: {listing!r}")

    def enable_hooks(self):
        command = shlex.join((
            sys.executable, str(Path(__file__).resolve()), "--hook", str(self.dm), str(self.hook_log),
        ))
        hooks = {event: [{"hooks": [{"type": "command", "command": command}]}] for event in (
            "SessionStart", "PreCompact", "PostCompact",
        )}
        (self.config / "settings.json").write_text(json.dumps({"hooks": hooks}))

    def hook(self, session, event="SessionStart", source=None):
        reports = [json.loads(line) for line in self.hook_log.read_text().splitlines()]
        matches = [row for row in reports if row["session_id"] == session
                   and row["hook_event_name"] == event and row["source"] == source]
        assert len(matches) == 1, (session, event, source, reports)
        report = matches[0]
        if event == "SessionStart":
            assert report["exit_code"] == 0 and report.get("socket"), report
        return report

    def await_reply(self, message, answer):
        result = self.mail("wait", message["id"], "--timeout", "10s")
        reply = result["questions"][0]["reply"]
        assert reply["in_reply_to"] == message["id"] and reply["body"] == answer, reply
        assert reply["sender"] == message["recipient"], reply

    def read_question(self, session, target, question):
        previous = len(session.results)
        message = self.mail("ask", target, question)
        assert message["notify_state"] == "submitted", message
        self.traffic.expect_notice("claude", "ask", question, message_id=message["id"])
        session.wait_for_result(previous)
        assert not self.mail("status", message["id"])["answered"]
        self.mail(
            "inbox", "--session", message["recipient"], "--wait", "--timeout", "0s", error="wait_timeout",
        )
        return message

    def recovered(self, message, report):
        output = json.loads(report["stdout"])["hookSpecificOutput"]
        assert output["hookEventName"] == "SessionStart", output
        command, messages = self.traffic.context_reads[-1]
        assert command == context_command(output["additionalContext"]), output
        assert {"id": message["id"], "conversation_id": message["conversation_id"]} in [
            {key: row[key] for key in ("id", "conversation_id")} for row in messages
        ], messages


def test_hookless(lifecycle):
    for first_turn in (True, False):
        session_id = str(uuid.uuid4())
        requests = len(lifecycle.traffic.requests["claude"])
        with lifecycle.session(session_id) as session:
            if not first_turn:
                session.prompt("A regular user turn before any dm activity.")
            target = lifecycle.discovered(session_id)
            if first_turn:
                assert len(lifecycle.traffic.requests["claude"]) == requests
            phase = "before any prompt" if first_turn else "after a prompt"
            question = f"A question for the hookless Claude session {phase}."
            answer = f"Answered by the hookless Claude session {phase}."
            lifecycle.traffic.answer_next("claude", question, answer)
            previous = len(session.results)
            message = lifecycle.mail("ask", target, question)
            assert message["notify_state"] == "submitted", message
            lifecycle.await_reply(message, answer)
            session.wait_for_result(previous)
            session.finish()
    print("Claude first message without hooks, before and after an ordinary prompt: OK", flush=True)


def test_compaction(lifecycle):
    session_id = str(uuid.uuid4())
    question = "An already-read question to answer after compaction."
    answer = "Recovered the original question after compaction."
    with lifecycle.session(session_id) as session:
        session.prompt("Start the conversation that will be compacted.")
        startup = lifecycle.hook(session_id, source="startup")
        assert not startup["stdout"], startup
        message = lifecycle.read_question(session, f"claude/{session_id}", question)
        before = lifecycle.traffic.compactions
        session.prompt("/compact")
        assert lifecycle.traffic.compactions > before
        pre = lifecycle.hook(session_id, "PreCompact")
        post = lifecycle.hook(session_id, "PostCompact")
        assert pre["trigger"] == post["trigger"] == "manual" and post["summarized"], (pre, post)
        compact = lifecycle.hook(session_id, source="compact")
        assert compact["socket"] == startup["socket"], (startup, compact)
        lifecycle.traffic.recover_next(message["recipient"], question, answer)
        session.prompt("Continue after compaction.")
        lifecycle.await_reply(message, answer)
        lifecycle.recovered(message, compact)
        session.finish()
    print("Claude /compact restored an already-read question and its exact reply: OK", flush=True)


def test_resume(lifecycle):
    session_id = str(uuid.uuid4())
    question = "An already-read question to answer when the session returns."
    answer = "Recovered the original question after restarting Claude."
    with lifecycle.session(session_id) as session:
        session.prompt("Start the conversation that will be resumed.")
        startup = lifecycle.hook(session_id, source="startup")
        assert not startup["stdout"], startup
        message = lifecycle.read_question(session, f"claude/{session_id}", question)
        session.finish()

    offline = lifecycle.mail("send", message["recipient"], "Notice sent while Claude is offline.")
    assert offline["notify_state"] in ("mailbox", "unavailable"), offline
    retained = lifecycle.mail("status", offline["id"])
    assert retained["body"] == offline["body"], retained
    lifecycle.traffic.recover_next(message["recipient"], question, answer)
    with lifecycle.session(session_id, resume=True) as session:
        session.prompt("Continue after resuming the session.")
        resumed = lifecycle.hook(session_id, source="resume")
        assert resumed["socket"] != startup["socket"], (startup, resumed)
        lifecycle.await_reply(message, answer)
        lifecycle.recovered(message, resumed)
        lifecycle.traffic.expect_notice("claude", "send", offline["body"], message_id=offline["id"])
        session.finish()
    print("Claude --resume restored an already-read question and recovered offline mail: OK", flush=True)


def main():
    if len(sys.argv) == 4 and sys.argv[1] == "--hook":
        observe_hook(*sys.argv[2:])
        return
    if not os.environ.get("DM_BIN"):
        raise SystemExit("Set DM_BIN to the newly built dm executable.")
    dm = Path(os.environ["DM_BIN"]).expanduser().resolve(strict=True)
    if not dm.is_file() or not os.access(dm, os.X_OK):
        raise SystemExit(f"DM_BIN is not executable: {dm}")
    claude = shutil.which("claude")
    if not claude:
        raise SystemExit("Install Claude Code first.")

    with tempfile.TemporaryDirectory(prefix="dm-claude-", dir="/tmp") as directory, ExitStack() as stack:
        server = stack.enter_context(ThreadingHTTPServer(("127.0.0.1", 0), ClaudeModel))
        server.traffic = ClaudeTraffic(dm)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        stack.callback(server.shutdown)
        lifecycle = Lifecycle(Path(directory), dm, claude, server, server.traffic)
        test_hookless(lifecycle)
        lifecycle.enable_hooks()
        test_compaction(lifecycle)
        test_resume(lifecycle)


if __name__ == "__main__":
    main()

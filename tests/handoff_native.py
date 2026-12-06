"""Exercise dm handoffs using persisted native histories and a loopback model.

Run with DM_BIN=target/debug/dm python3 -B tests/handoff_native.py.
Pass --pull-only to test explicit context restoration without background launch.
"""

import argparse
import json
import os
import re
import shlex
import shutil
import subprocess
import tempfile
import threading
import uuid
from contextlib import ExitStack
from dataclasses import dataclass, field
from http.server import ThreadingHTTPServer
from pathlib import Path

from claude_lifecycle import ClaudeProcess
from codex_lifecycle import app_server
from native_roundtrip import MockModel, codex_idle, host_process, wrapped_objects


WAKE_MARKER = re.compile(r"\[dm handoff ([a-f0-9-]{36})\]")
RESUME_COMMAND = re.compile(
    r"(?:^|[\s\x60])((?:'[^'\n]+'|\"[^\"\n]+\"|[^\s\x60]+)"
    r"\s+resume\s+--ticket\s+[a-f0-9-]{36}\s+--context\s+--json)\b"
)
SOURCE_TEXT = {
    "claude": "Claude source fixture\n다음 담당자는 냉장 주문을 확인한다.",
    "codex": "Codex source fixture\n다음 담당자는 환불 마감 시간을 확인한다.",
}
HOST_VARIABLE = {"claude": "CLAUDE_CODE_SESSION_ID", "codex": "CODEX_THREAD_ID"}


def text_parts(value):
    if isinstance(value, str):
        yield value
    elif isinstance(value, list):
        for child in value:
            yield from text_parts(child)
    elif isinstance(value, dict):
        for key in ("text", "content", "output"):
            if key in value:
                yield from text_parts(value[key])


def tool_output(host, messages):
    if host == "codex":
        for item in messages:
            if item.get("type") == "function_call_output" and item.get("call_id"):
                yield from text_parts(item.get("output", ""))
        return
    for message in messages:
        content = message.get("content")
        if isinstance(content, list):
            for block in content:
                if block.get("type") == "tool_result":
                    yield from text_parts(block.get("content", []))


@dataclass
class Transfer:
    target: str
    release: threading.Event = field(default_factory=threading.Event)
    inline: tuple[str, str] | None = None
    issued: bool = False
    ticket: str | None = None
    notice: str | None = None
    context: dict | None = None
    error: Exception | None = None


class Traffic:
    def __init__(self, dm):
        self.dm = dm
        self.changed = threading.Condition()
        self.calls = []
        self.transfer = None

    def arm(self, target, *, inline=None):
        with self.changed:
            assert self.transfer is None
            self.transfer = Transfer(target, inline=inline)
            return self.transfer

    def record(self, host, messages, _claude_tool_id=None):
        command = None
        with self.changed:
            self.calls.append(host)
            self.changed.notify_all()
            transfer = self.transfer
            if transfer is None or host != transfer.target or not messages:
                return None
            try:
                if not transfer.issued:
                    if transfer.inline:
                        marker, restore = transfer.inline
                        if any(marker in text for text in text_parts(messages)):
                            command = restore
                    else:
                        command = self.read_prompt(transfer, messages)
                    transfer.issued = command is not None
                elif transfer.context is None:
                    self.read_context(transfer, messages)
            except (AssertionError, KeyError, OSError, ValueError) as error:
                transfer.error = error
            finally:
                self.changed.notify_all()
        if command and not transfer.release.wait(timeout=25):
            with self.changed:
                transfer.error = TimeoutError("The fixture did not release the target handoff turn")
                self.changed.notify_all()
            return None
        return command

    def read_prompt(self, transfer, messages):
        for text in text_parts(messages):
            marker = WAKE_MARKER.search(text)
            if not marker:
                continue
            ticket = marker.group(1)
            match = RESUME_COMMAND.search(text)
            assert match, f"Handoff wake has no usable resume command: {text!r}"
            args = shlex.split(match.group(1))
            executable = shutil.which(args[0]) if not Path(args[0]).is_absolute() else args[0]
            assert executable and Path(executable).samefile(self.dm), args
            assert args[1:] == ["resume", "--ticket", ticket, "--context", "--json"], args
            transfer.ticket = ticket
            transfer.notice = text
            return match.group(1)
        return None

    def read_context(self, transfer, messages):
        for text in tool_output(transfer.target, messages):
            for result in wrapped_objects(text):
                if result.get("source") == "dm-handoff-context":
                    transfer.context = result
                    return
                if "error" in result:
                    raise AssertionError(f"Target could not restore its own handoff: {result}")

    def wait_for_activity(self, host, offset):
        with self.changed:
            assert self.changed.wait_for(lambda: host in self.calls[offset:], timeout=12), (
                f"The {host} fixture did not reach the loopback model"
            )

    def wait_for(self, transfer, attribute):
        with self.changed:
            ready = self.changed.wait_for(
                lambda: transfer.error is not None or getattr(transfer, attribute) is not None,
                timeout=18,
            )
            if transfer.error is not None:
                raise transfer.error
            assert ready, f"The {transfer.target} model did not receive handoff {attribute}"
            return getattr(transfer, attribute)

    def close(self, transfer):
        transfer.release.set()
        with self.changed:
            assert self.transfer is transfer
            self.transfer = None


class Fixture:
    def __init__(self, root, dm, claude, codex, server):
        self.root = root
        self.dm = dm
        self.claude = claude
        self.codex = codex
        self.work = root / "work"
        self.codex_home = root / "codex"
        self.claude_home = root / "claude"
        for path in (self.work, self.codex_home, self.claude_home):
            path.mkdir()
        self.socket = root / "app.sock"
        url = f"http://127.0.0.1:{server.server_port}"
        self.env = {
            "HOME": str(root),
            "TMPDIR": str(root),
            "PATH": os.pathsep.join((str(dm.parent), str(Path(claude).parent),
                                    str(Path(codex).parent), os.defpath)),
            "LANG": "en_US.UTF-8",
            "PYTHONDONTWRITEBYTECODE": "1",
            "DM_HOME": str(self.work / ".dm-state"),
            "DM_CODEX_SOCKET": str(self.socket),
            "SESSION_MAIL_CODEX_SOCKET": str(self.socket),
            "CODEX_HOME": str(self.codex_home),
            "CLAUDE_CONFIG_DIR": str(self.claude_home),
            "ORCA_CLI_COMMAND": "/usr/bin/false",
            "ANTHROPIC_BASE_URL": url,
            "ANTHROPIC_API_KEY": "local-fixture",
            "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1",
            "DISABLE_AUTOUPDATER": "1",
            "GIT_CONFIG_COUNT": "1",
            "GIT_CONFIG_KEY_0": "protocol.allow",
            "GIT_CONFIG_VALUE_0": "never",
        }
        self.traffic = server.traffic = Traffic(dm)
        (self.codex_home / "config.toml").write_text(
            'model = "gpt-5.4"\nmodel_provider = "fixture"\n'
            'default_permissions = "fixture_workspace"\n'
            '[model_providers.fixture]\nname = "fixture"\n'
            f'base_url = "{url}/v1"\nwire_api = "responses"\nsupports_websockets = false\n'
            '[features]\nplugins = false\n'
            '[permissions.fixture_workspace]\nextends = ":workspace"\n',
            encoding="utf-8",
        )
        (self.claude_home / "settings.json").write_text(json.dumps(
            {"permissions": {"allow": [f"Bash({dm} resume *)"]}}
        ), encoding="utf-8")
        # A real Claude background run requires an onboarded, trusted checkout.
        # Apply this only to the deliberately disposable profile and dummy key.
        (self.claude_home / ".claude.json").write_text(json.dumps({
            "projects": {str(self.work.resolve()): {"hasTrustDialogAccepted": True}},
            "hasCompletedOnboarding": True,
            "theme": "dark",
            "customApiKeyResponses": {
                "approved": [self.env["ANTHROPIC_API_KEY"]], "rejected": [],
            },
        }), encoding="utf-8")
        subprocess.run(
            ["git", "init", "-q", "-b", "native-handoff-fixture"],
            cwd=self.work, env=self.env, check=True, timeout=8,
        )
        subprocess.run(
            ["git", "-c", "user.name=DM Fixture", "-c", "user.email=dm@example.invalid",
             "-c", "core.hooksPath=/dev/null", "commit", "-qm", "Fixture root", "--allow-empty"],
            cwd=self.work, env=self.env, check=True, timeout=8,
        )
        self.other_worktree = root / "linked-worktree"
        subprocess.run(
            ["git", "worktree", "add", "-qb", "fixture-other", str(self.other_worktree)],
            cwd=self.work, env=self.env, check=True, timeout=8,
        )

    def run_dm(self, *args, identity=None, expect_error=None, cwd=None):
        env = self.env.copy()
        if identity:
            env[HOST_VARIABLE[identity["provider"]]] = identity["id"]
        result = subprocess.run(
            [str(self.dm), *args, "--json"], cwd=cwd or self.work, env=env,
            stdin=subprocess.DEVNULL, capture_output=True, text=True,
            encoding="utf-8", timeout=40,
        )
        assert (result.returncode == 0) == (expect_error is None), (
            args, result.returncode, result.stdout, result.stderr,
        )
        response = json.loads(result.stdout)
        if expect_error:
            assert response["error"]["code"] == expect_error, response
        return response

    def claude_turn(self, session, text, *, tools=""):
        argv = [
            self.claude, "-p", "--session-id", session, "--input-format", "stream-json",
            "--output-format", "stream-json", "--verbose", "--strict-mcp-config",
            "--setting-sources", "user", "--tools", tools,
        ]
        with host_process(argv, self.work, self.env, capture_stdout=True) as child:
            process = ClaudeProcess(child)
            process.prompt(text)
            process.finish()
        assert any(self.claude_home.rglob(f"{session}.jsonl")), session

    def seed_claude(self):
        session = str(uuid.uuid4())
        self.claude_turn(session, SOURCE_TEXT["claude"])
        return {"provider": "claude", "id": session}

    def new_codex(self, client):
        return client.request("thread/start", {
            "cwd": str(self.work), "model": "gpt-5.4", "modelProvider": "fixture",
            "approvalPolicy": "never",
        })["thread"]["id"]

    def codex_turn(self, client, thread, text):
        offset = len(self.traffic.calls)
        client.request("turn/start", {
            "threadId": thread,
            "input": [{"type": "text", "text": text, "text_elements": []}],
        })
        self.traffic.wait_for_activity("codex", offset)
        codex_idle(client, thread)
        assert any(self.codex_home.rglob(f"*{thread}.jsonl")), thread

    def seed_codex(self, client):
        thread = self.new_codex(client)
        self.codex_turn(client, thread, SOURCE_TEXT["codex"])
        return {"provider": "codex", "id": thread}

    def check_context(self, context, source, target, *, ticket=None, task=None):
        assert context["source"] == "dm-handoff-context", context
        assert context["from"] == source and context["to"] == target, context
        assert context.get("ticket") == ticket and context.get("task") == task, context
        assert Path(context["workspace"]["cwd"]).samefile(self.work), context
        assert Path(context["workspace"]["root"]).samefile(self.work), context
        assert Path(context["workspace"]["git_dir"]).samefile(self.work / ".git"), context
        assert context["workspace"]["branch"] == "native-handoff-fixture", context
        entries = context["entries"]
        assert entries and len({row["key"] for row in entries}) == len(entries), entries
        original_request = [
            row for row in entries
            if row["role"] == "user" and SOURCE_TEXT[source["provider"]] in row["text"]
        ]
        assert len(original_request) == 1, entries
        assert any(row["role"] == "assistant" and "Received." in row["text"] for row in entries), entries
        assert all(SOURCE_TEXT[target["provider"]] not in row["text"] for row in entries), entries

    @staticmethod
    def selector(session):
        return f"{session['provider']}/{session['id']}"

    def pull(self, source, target, client):
        native_id = self.new_codex(client) if target == "codex" else str(uuid.uuid4())
        receiver = {"provider": target, "id": native_id}
        marker = f"restore handoff context in this turn {uuid.uuid4()}"
        command = shlex.join([
            str(self.dm), "resume", "--from", self.selector(source), "--context", "--json",
        ])
        transfer = self.traffic.arm(target, inline=(marker, command))
        transfer.release.set()
        offset = len(self.traffic.calls)
        try:
            if target == "codex":
                self.codex_turn(client, native_id, marker)
            else:
                self.claude_turn(native_id, marker, tools="Bash")
            context = self.traffic.wait_for(transfer, "context")
            ticket = context["ticket"]
            uuid.UUID(ticket)
            self.check_context(context, source, receiver, ticket=ticket)
            calls = self.traffic.calls[offset:]
            assert source["provider"] not in calls, calls
            replay = self.run_dm("resume", "--context", identity=receiver)
            self.check_context(replay, source, receiver, ticket=ticket)
        finally:
            self.traffic.close(transfer)
        print(f"{source['provider']} -> {target}, restore saved context in an existing turn: OK", flush=True)

    def stop_background_claude(self, native_id=None):
        listing = subprocess.run(
            [self.claude, "agents", "--json", "--cwd", str(self.work)],
            cwd=self.work, env=self.env, stdin=subprocess.DEVNULL,
            capture_output=True, text=True, timeout=10,
        )
        if listing.returncode != 0:
            return
        for row in json.loads(listing.stdout):
            if (row.get("kind") != "background" or not row.get("id")
                    or not re.fullmatch(r"dm-[a-f0-9-]{36}", row.get("name", ""))
                    or Path(row.get("cwd", "")).resolve() != self.work.resolve()):
                continue
            if native_id is None or row.get("sessionId") == native_id:
                subprocess.run(
                    [self.claude, "stop", row["id"]], cwd=self.work, env=self.env,
                    stdin=subprocess.DEVNULL, capture_output=True, timeout=10,
                )

    def switch(self, source, other_target):
        target = other_target["provider"]
        task = f"{source['provider']} 인계 작업을 이어서 처리"
        transfer = self.traffic.arm(target)
        offset = len(self.traffic.calls)
        destination = None
        try:
            if source["provider"] == "claude":
                result = self.run_dm("switch", target, "--task", task, identity=source)
            else:
                result = self.run_dm("switch", target, "--from", self.selector(source), "--task", task)
            destination = result["to"]["id"]
            assert result["from"] == source, result
            assert result["to"]["provider"] == target and result["to"] != other_target, result
            assert Path(result["cwd"]).samefile(self.work), result
            ticket = self.traffic.wait_for(transfer, "ticket")
            assert result["ticket"] == ticket, result
            assert result["status"] in {"submitted", "received"}, result
            assert SOURCE_TEXT[source["provider"]] not in transfer.notice, transfer.notice
            assert task not in transfer.notice, transfer.notice
            self.run_dm(
                "resume", "--ticket", ticket, "--context", identity=other_target,
                expect_error="wrong_recipient",
            )
            self.run_dm(
                "resume", "--ticket", ticket, "--context", identity=result["to"],
                expect_error="wrong_worktree", cwd=self.other_worktree,
            )
            transfer.release.set()
            context = self.traffic.wait_for(transfer, "context")
            self.check_context(context, source, result["to"], ticket=ticket, task=task)
            assert source["provider"] not in self.traffic.calls[offset:], self.traffic.calls[offset:]
        finally:
            self.traffic.close(transfer)
            if target == "claude" and destination:
                self.stop_background_claude(destination)
        print(f"{source['provider']} -> {target}, open native target and redeem exact ticket: OK", flush=True)


    def resume_scheduled(self, source, client):
        recipient = {"provider": "codex", "id": self.new_codex(client)}
        transfer = self.traffic.arm("codex")
        offset = len(self.traffic.calls)
        try:
            receipt = self.run_dm("resume", identity=recipient)
            assert receipt["from"] == source and receipt["to"] == recipient, receipt
            assert receipt["status"] in {"submitted", "received"}, receipt
            ticket = self.traffic.wait_for(transfer, "ticket")
            assert receipt["ticket"] == ticket, receipt
            transfer.release.set()
            restored = self.traffic.wait_for(transfer, "context")
            self.check_context(restored, source, recipient, ticket=ticket)
            assert "claude" not in self.traffic.calls[offset:], self.traffic.calls[offset:]
            codex_idle(client, recipient["id"])
        finally:
            self.traffic.close(transfer)
        print("Existing Codex dm resume scheduled a native turn and restored the source: OK", flush=True)

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pull-only", action="store_true")
    args = parser.parse_args()
    dm_path = os.environ.get("DM_BIN")
    if not dm_path:
        parser.error("Set DM_BIN to the dm binary from this checkout.")
    dm = Path(dm_path).expanduser().resolve(strict=True)
    claude, codex = shutil.which("claude"), shutil.which("codex")
    if not (claude and codex):
        parser.error("Install Claude Code and Codex before running the native handoff fixture.")
    with ExitStack() as stack:
        folder = stack.enter_context(tempfile.TemporaryDirectory(prefix="dm-handoff-", dir="/tmp"))
        server = stack.enter_context(ThreadingHTTPServer(("127.0.0.1", 0), MockModel))
        threading.Thread(target=server.serve_forever, daemon=True).start()
        stack.callback(server.shutdown)
        test = Fixture(Path(folder), dm, claude, codex, server)
        if not args.pull_only:
            stack.callback(test.stop_background_claude)
        with app_server(test.work, codex, test.socket, test.env) as client:
            claude_source = test.seed_claude()
            codex_source = test.seed_codex(client)
            if not args.pull_only:
                test.resume_scheduled(claude_source, client)
                test.switch(test.seed_claude(), codex_source)
                undecided = {"provider": "codex", "id": test.new_codex(client)}
                ambiguous = test.run_dm("resume", identity=undecided, expect_error="source_required")
                assert len(ambiguous["error"]["candidates"]) >= 2, ambiguous
                test.pull(test.seed_claude(), "codex", client)
                test.pull(test.seed_codex(client), "claude", client)
            else:
                test.pull(claude_source, "codex", client)
                test.pull(codex_source, "claude", client)
        if not args.pull_only:
            # The Codex source's server is closed here. Its saved rollout is
            # enough to open and restore the background Claude destination.
            test.switch(codex_source, claude_source)


if __name__ == "__main__":
    main()

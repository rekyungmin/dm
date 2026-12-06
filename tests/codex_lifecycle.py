"""Exercise dm's installed Codex hook and native notifications against an isolated App Server."""

import json
import os
import shlex
import shutil
import sqlite3
import subprocess
import tempfile
import threading
import time
from contextlib import ExitStack, contextmanager
from http.server import ThreadingHTTPServer
from pathlib import Path

from native_roundtrip import (
    CodexTestClient, MockModel, codex_idle, connect_socket, envelopes, host_process, wrapped_objects,
)


class RecordingClient(CodexTestClient):
    def __init__(self, connection, reader):
        super().__init__(connection, reader)
        self.notifications = []

    def read_message(self):
        packet = super().read_message()
        if "method" in packet:
            self.notifications.append(packet)
        return packet

    def expect_compaction(self, thread, offset):
        deadline = time.monotonic() + 12
        while time.monotonic() < deadline:
            self.request("thread/read", {"threadId": thread, "includeTurns": False})
            events = self.notifications[offset:]
            turns = {
                event["params"]["turnId"] for event in events
                if event["method"] == "item/completed" and event["params"]["threadId"] == thread
                and event["params"]["item"]["type"] == "contextCompaction"
            }
            for event in events:
                if event["method"] == "turn/completed" and event["params"]["turn"]["id"] in turns:
                    assert event["params"]["turn"]["status"] == "completed", event
                    return
            time.sleep(0.05)
        raise AssertionError(f"Codex did not complete compaction on thread {thread}")

    def expect_context_hook(self, thread, offset, command):
        deadline = time.monotonic() + 8
        while time.monotonic() < deadline:
            self.request("thread/read", {"threadId": thread, "includeTurns": False})
            for event in self.notifications[offset:]:
                if event["method"] != "hook/completed" or event["params"]["threadId"] != thread:
                    continue
                run = event["params"]["run"]
                if run["eventName"] == "sessionStart" and run["status"] == "completed":
                    if any(command in entry["text"] for entry in run["entries"]):
                        return
            time.sleep(0.05)
        raise AssertionError(f"SessionStart did not restore the mailbox on thread {thread}")


class QueueClient(RecordingClient):
    def request(self, method, params):
        if method == "initialize":
            params = {**params, "capabilities": {"experimentalApi": True}}
        return super().request(method, params)


class LifecycleTraffic:
    """The model executes the CLI commands the real notification and hook supply."""

    def __init__(self, binary):
        self.binary = binary
        self.condition = threading.Condition()
        self.handled = set()
        self.read_calls = set()
        self.answers = {}
        self.reads = {}
        self.recovery = None
        self.queued_inbox_read = False
        self.error = None

    def record(self, host, items):
        assert host == "codex"
        with self.condition:
            try:
                return self.choose_command(items)
            except (AssertionError, KeyError, ValueError) as error:
                self.error = error
            finally:
                self.condition.notify_all()

    def choose_command(self, items):
        if self.recovery:
            marker, command, stage = self.recovery
            native_notice = any(
                notice.get("kind") == "send" and notice.get("body") == marker
                for notice in envelopes(items)
            )
            queued = next(
                (hint for item in items if item.get("role") == "user"
                 for hint in envelopes(item) if hint.get("kind") == "inbox" and "read_command" in hint),
                None,
            )
            if stage == "waiting" and queued:
                assert queued["read_command"] == command, queued
                self.queued_inbox_read = True
                self.recovery = (marker, command, "reading")
                return queued["read_command"]
            if stage == "waiting" and native_notice:
                developer = [item for item in items if item.get("role") == "developer"]
                assert command in json.dumps(developer), "Missing inbox command in developer context"
                self.recovery = (marker, command, "reading")
                return command
        for item in reversed(items):
            if item.get("type") == "function_call_output":
                call = item.get("call_id")
                if call in self.read_calls or (self.recovery and self.recovery[2] != "reading"):
                    break
                output = item.get("output", "")
                if isinstance(output, str):
                    for decoded in wrapped_objects(output):
                        if "messages" in decoded:
                            stage = self.recovery[0] if self.recovery else "original"
                            self.reads[stage] = decoded["messages"]
                            self.read_calls.add(call)
                break
        for notice in envelopes(items):
            if notice.get("kind") != "ask" or notice["id"] in self.handled:
                continue
            self.handled.add(notice["id"])
            assert "reply_with" in notice["instruction"], notice
            reply = shlex.split(notice["reply_with"])
            assert Path(reply[0]) == self.binary and reply[1] == "reply", reply
            assert reply[reply.index("--to-message") + 1] == notice["id"], reply
            assert "--session" in reply and reply[-1] == "answer", reply
            if notice["body"] in self.answers:
                reply[-1] = self.answers[notice["body"]]
                return shlex.join(reply)
            return notice["inbox_command"]
        return None

    def expect_read(self, stage, question):
        with self.condition:
            self.condition.wait_for(lambda: self.error or stage in self.reads, timeout=12)
            if self.error:
                raise self.error
            messages = self.reads.get(stage, [])
            assert any(
                m["id"] == question["id"] and m["body"] == question["body"]
                and m["direction"] == "incoming" for m in messages
            ), f"Missing previously read question in {stage}: {messages}"


@contextmanager
def app_server(root, codex, endpoint, env):
    with ExitStack() as stack:
        stack.enter_context(host_process([codex, "app-server", "--listen", f"unix://{endpoint}"], root, env))
        connection = stack.enter_context(connect_socket(endpoint))
        client = RecordingClient(connection, stack.enter_context(connection.makefile("rb")))
        client.handshake()
        yield client


def trust_installed_test_hook(client, root, codex_home, binary):
    def installed():
        hooks = client.request("hooks/list", {"cwds": [str(root)]})["data"][0]["hooks"]
        return next(
            hook for hook in hooks
            if Path(hook["sourcePath"]) == codex_home / "hooks.json"
            and hook["eventName"] == "sessionStart"
            and shlex.split(hook["command"]) == [str(binary), "connect", "--codex-hook"]
        )

    hook = installed()
    assert hook["trustStatus"] == "untrusted" and not hook["isManaged"], hook
    client.request("config/batchWrite", {
        "edits": [{"keyPath": "hooks.state", "value": {hook["key"]: {"trusted_hash": hook["currentHash"]}},
                   "mergeStrategy": "upsert"}],
        "reloadUserConfig": True,
    })
    assert installed()["trustStatus"] == "trusted"


def run_lifecycle(root, build, codex):
    codex_home = root / "codex"
    codex_home.mkdir()
    endpoint = root / "fixture.sock"
    env = {
        "HOME": str(root), "CODEX_HOME": str(codex_home), "DM_HOME": str(root / "mail"),
        "CLAUDE_CONFIG_DIR": str(root / "claude"), "ORCA_CLI_COMMAND": "/usr/bin/false",
        "DM_CODEX_SOCKET": str(endpoint), "LANG": "en_US.UTF-8",
        "PATH": os.pathsep.join((str(Path(codex).parent), os.defpath)),
        "PYTHONDONTWRITEBYTECODE": "1",
    }
    subprocess.run([str(build), "install", "--cli-only"], cwd=root, env=env, capture_output=True,
                   text=True, check=True, timeout=15)
    binary = root / ".local/bin/dm"
    traffic = LifecycleTraffic(binary)

    def dm(*args, sender=None, require_success=True):
        command_env = env | ({"CODEX_THREAD_ID": sender} if sender else {})
        result = subprocess.run([str(binary), *args, "--json"], cwd=root, env=command_env,
                                capture_output=True, text=True, timeout=18)
        if result.returncode and require_success:
            raise AssertionError(f"dm {args}: {result.stdout} {result.stderr}")
        return json.loads(result.stdout)

    def check_reply(receipt, answer):
        result = dm("wait", receipt["id"], "--timeout", "8s")
        reply = result["questions"][0]["reply"]
        assert reply["body"] == answer and reply["reply_to"] == receipt["id"], result

    def recover(client, thread, marker, offset, inbox_command, *questions):
        traffic.recovery = (marker, inbox_command, "waiting")
        delivered = dm("send", first["recipient"], marker, "--session", first["sender"])
        assert delivered["notify_state"] == "submitted", delivered
        for question in questions:
            traffic.expect_read(marker, question)
        codex_idle(client, thread)
        client.expect_context_hook(thread, offset, inbox_command)
        traffic.recovery = None

    def check_unloaded_queue(client, target, first, inbox_command, stage):
        read = {"threadId": target, "includeTurns": False}
        assert client.request("thread/read", read)["thread"]["status"]["type"] == "notLoaded"
        with connect_socket(endpoint) as connection, connection.makefile("rb") as reader:
            queue = QueueClient(connection, reader)
            queue.handshake()
            listing = {"threadId": target}
            assert queue.request("thread/queue/list", listing)["data"] == []
            args = ("ask", first["recipient"], f"question {stage}",
                    "--session", first["sender"], "--request-id", stage)
            new = dm(*args)
            assert new["notify_state"] == "queued", new
            assert dm(*args)["id"] == new["id"]
            submissions = queue.request("thread/queue/list", listing)["data"]
            assert len(submissions) == 1, submissions
            submission = submissions[0]
            assert submission["clientUserMessageId"] == new["id"], submission
            hint = json.loads(submission["input"][0]["text"])
            assert hint.get("source") == "session-mail" and hint.get("kind") == "inbox", hint
            assert hint.get("read_command") == inbox_command and hint.get("instruction"), hint
            assert new["body"] not in json.dumps(submission["input"])
            assert client.request("thread/read", read)["thread"]["status"]["type"] == "notLoaded"
            traffic.recovery = (stage, inbox_command, "waiting")
            traffic.queued_inbox_read = False
            offset = len(client.notifications)
            client.request("thread/resume", {"threadId": target, "approvalPolicy": "never"})
            traffic.expect_read(stage, new)
            assert traffic.queued_inbox_read, "The model did not execute the queued hint's read command"
            codex_idle(client, target)
            client.expect_context_hook(target, offset, inbox_command)
            assert not queue.request("thread/queue/list", listing)["data"]
            assert any(
                event["method"] == "item/started" and event["params"]["threadId"] == target
                and event["params"]["item"].get("clientId") == new["id"]
                for event in client.notifications[offset:]
            ), "The queued hint was not the input that started the resumed turn"
        traffic.recovery = None
        print(f"Resuming {stage} ran one queued dm hint and read the new question: OK", flush=True)

    with ExitStack() as stack:
        model = stack.enter_context(ThreadingHTTPServer(("127.0.0.1", 0), MockModel))
        model.traffic = traffic
        threading.Thread(target=model.serve_forever, daemon=True).start()
        stack.callback(model.shutdown)
        (codex_home / "config.toml").write_text(
            'model = "gpt-5.4"\nmodel_provider = "fixture"\ndefault_permissions = ":workspace"\n'
            'thread_unload_delay_secs = 0\n'
            '[model_providers.fixture]\nname = "Local fixture"\nsupports_websockets = false\n'
            f'base_url = "http://127.0.0.1:{model.server_port}/v1"\nwire_api = "responses"\n'
            '[features]\nplugins = false\n'
        )
        with app_server(root, codex, endpoint, env) as client:
            settings = {"cwd": str(root), "approvalPolicy": "never", "modelProvider": "fixture"}
            sender, target = (client.request("thread/start", settings)["thread"]["id"] for _ in range(2))
            traffic.answers["first question"] = "first answer"
            first = dm("ask", "codex/" + target, "first question", sender=sender)
            check_reply(first, "first answer")
            codex_idle(client, target)
            print("First DM and exact CLI reply on a fresh thread without a prompt or dm connect: OK", flush=True)

            pending = dm("ask", first["recipient"], "read but unanswered", sender=sender)
            traffic.expect_read("original", pending)
            codex_idle(client, target)
            unread = dm("inbox", "--session", first["recipient"], "--wait", "--timeout", "0s",
                        require_success=False)
            assert unread.get("error", {}).get("code") == "wait_timeout", unread
            assert not dm("status", pending["id"])["answered"]
            inbox_command = f"{binary} inbox --context --session {first['recipient']} --json"

            trust_installed_test_hook(client, root, codex_home, binary)
            offset = len(client.notifications)
            client.request("thread/compact/start", {"threadId": target})
            client.expect_compaction(target, offset)
            recover(client, target, "after-manual-compaction", offset, inbox_command, pending)
            print("Trusted compact SessionStart restored an already-read unanswered question: OK", flush=True)

            old_socket = root / "retired.sock"
            os.link(endpoint, old_socket)

        offline = dm("ask", first["recipient"], "arrived while offline", "--session", first["sender"])
        assert offline["notify_state"] in {"mailbox", "unavailable"}, offline
        with app_server(root, codex, endpoint, env) as client:
            assert not endpoint.samefile(old_socket)
            resumed = client.request("thread/resume", {"threadId": target, "approvalPolicy": "never"})
            assert resumed["thread"]["id"] == target, resumed
            recover(client, target, "after-server-restart", 0, inbox_command, pending, offline)
            traffic.answers["after restart"] = "same mailbox"
            new = dm("ask", first["recipient"], "after restart", "--session", first["sender"])
            assert new["recipient"] == first["recipient"] and new["notify_state"] == "submitted", new
            check_reply(new, "same mailbox")
            print("Restart on the same socket restored read and offline questions and the reply route: OK", flush=True)

            codex_idle(client, target)
            unsubscribed = client.request("thread/unsubscribe", {"threadId": target})
            assert unsubscribed["status"] == "unsubscribed", unsubscribed
            deadline = time.monotonic() + 8
            while client.request("thread/read", {"threadId": target, "includeTurns": False})["thread"]["status"]["type"] != "notLoaded":
                if time.monotonic() >= deadline:
                    raise AssertionError("Codex did not unload the unsubscribed thread")
                time.sleep(0.05)
            check_unloaded_queue(client, target, first, inbox_command, "without restarting the server")

        dm("cleanup")
        year_ago = time.time_ns() - 365 * 24 * 3600 * 1_000_000_000
        with sqlite3.connect(root / "mail/mail.sqlite3") as database:
            database.execute("UPDATE dm_routes SET missing_since=? WHERE mailbox_id=? AND missing_since IS NOT NULL",
                             (year_ago, first["recipient"]))
            database.execute("UPDATE dm_messages SET created_at=?,notify_at=? WHERE id=?",
                             (year_ago, year_ago, pending["id"]))
        cleanup = dm("cleanup")
        assert cleanup["registrations"] >= 1 and pending["id"] in cleanup["review_ids"], cleanup
        assert dm("status", pending["id"])["body"] == "read but unanswered"
        with app_server(root, codex, endpoint, env) as client:
            check_unloaded_queue(client, target, first, inbox_command, "after cleanup and socket replacement")


if __name__ == "__main__":
    codex_binary = shutil.which("codex")
    if not codex_binary or not os.environ.get("DM_BIN"):
        raise SystemExit("Set DM_BIN to the newly built dm executable and install Codex.")
    with tempfile.TemporaryDirectory(prefix="dm-life-", dir="/tmp") as directory:
        run_lifecycle(Path(directory).resolve(), Path(os.environ["DM_BIN"]).resolve(strict=True), codex_binary)

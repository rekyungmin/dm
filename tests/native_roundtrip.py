"""Run with DM_BIN set to the newly built dm binary. Uses no real model credentials."""

import base64
import hashlib
import json
import os
import secrets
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
from contextlib import ExitStack, contextmanager, suppress
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path


def wrapped_objects(text):
    decoder = json.JSONDecoder()
    for start, character in enumerate(text):
        if character == "{":
            with suppress(json.JSONDecodeError):
                decoded, _ = decoder.raw_decode(text, start)
                if isinstance(decoded, dict):
                    yield decoded


def envelopes(value):
    if isinstance(value, dict):
        if value.get("source") == "session-mail":
            yield value
        for child in value.values():
            yield from envelopes(child)
    elif isinstance(value, list):
        for child in value:
            yield from envelopes(child)
    elif isinstance(value, str) and "session-mail" in value:
        yield from (item for item in wrapped_objects(value) if item.get("source") == "session-mail")


def inbox_result(content):
    if isinstance(content, str):
        texts = [content]
    else:
        texts = [block.get("text", "") for block in content if block.get("type") == "text"]
    for text in texts:
        for item in wrapped_objects(text):
            if "messages" in item:
                return item["messages"]
            if item.get("error", {}).get("code") == "wait_timeout":
                return []
    raise AssertionError(f"Unexpected dm inbox tool result: {content!r}")


class ModelTraffic:
    def __init__(self, dm):
        self.dm = dm
        self.changed = threading.Condition()
        self.seen = {"claude": [], "codex": []}
        self.requests = {"claude": [], "codex": []}
        self.blockers = {}
        self.answers = {}
        self.codex_session_probe = None
        self.claude_inbox_tools = set()
        self.claude_inbox_errors = []

    def answer_next(self, host, question, answer):
        with self.changed:
            self.answers[host, question] = answer

    def probe_codex_session(self, marker):
        with self.changed:
            self.codex_session_probe = marker

    def expect_codex_session(self, address):
        def found():
            return any(
                item.get("type") == "function_call_output"
                and address in item.get("output", "").splitlines()
                for request in self.requests["codex"]
                for item in json.loads(request)
            )

        with self.changed:
            if not self.changed.wait_for(found, timeout=12):
                raise AssertionError("The Codex exec tool did not inherit DM_SESSION_ID")

    def read_claude_tool_results(self, latest):
        messages = []
        content = latest.get("content", [])
        if not isinstance(content, list):
            return messages
        for block in content:
            tool_id = block.get("tool_use_id")
            if block.get("type") != "tool_result" or tool_id not in self.claude_inbox_tools:
                continue
            self.claude_inbox_tools.remove(tool_id)
            try:
                items = inbox_result(block.get("content", []))
            except AssertionError as error:
                self.claude_inbox_errors.append(str(error))
            else:
                messages.extend(items)
        return messages

    def record(self, host, messages, claude_tool_id=None):
        raw = json.dumps(messages, ensure_ascii=False)
        received = list(envelopes(messages))
        with self.changed:
            self.requests[host].append(raw)
            if claude_tool_id:
                latest = next((item for item in reversed(messages) if item.get("role") == "user"), {})
                received.extend(self.read_claude_tool_results(latest))
            self.seen[host].extend(received)
            blocker = next((gate for text, gate in self.blockers.items() if text in raw), None)
            command = None
            for notice in received:
                if notice.get("kind") != "ask":
                    continue
                answer = self.answers.pop((host, notice.get("body")), None)
                if answer is not None:
                    if host == "codex":
                        parts = shlex.split(notice["reply_with"])
                        assert Path(parts[0]).samefile(self.dm)
                        assert parts[-2:] == [notice["id"], "answer"]
                        command = shlex.join([*parts[:-1], "--json", answer])
                    else:
                        command = shlex.join([str(self.dm), "reply", "--to-message", notice["id"], "--json", answer])
                    break
            if host == "codex" and self.codex_session_probe and self.codex_session_probe in raw:
                self.codex_session_probe = None
                command = "/usr/bin/printenv DM_SESSION_ID"
            if command is None and claude_tool_id:
                for notice in envelopes(latest):
                    if notice.get("kind") == "inbox":
                        self.claude_inbox_tools.add(claude_tool_id)
                        command = notice["read_command"]
                        assert Path(shlex.split(command)[0]).samefile(self.dm)
                        break
            self.changed.notify_all()
        if blocker:
            blocker.wait(25)
        return command

    def expect_input(self, host, text):
        with self.changed:
            found = self.changed.wait_for(
                lambda: any(text in request for request in self.requests[host]), timeout=12
            )
            if not found:
                raise AssertionError(f"{host} model did not receive input {text!r}")

    def expect_notice(self, host, kind, body, message_id=None, reply_to=None):
        def found():
            return any(
                item.get("kind") == kind
                and item.get("body") == body
                and (message_id is None or item.get("id") == message_id)
                and (reply_to is None or item.get("in_reply_to") == reply_to)
                for item in self.seen[host]
            )

        with self.changed:
            if not self.changed.wait_for(found, timeout=12):
                summary = [
                    {key: item.get(key) for key in ("id", "kind", "body", "in_reply_to")}
                    for item in self.seen[host]
                ]
                raise AssertionError(
                    f"{host} did not receive {kind} {body!r}. Notices {summary!r}. "
                    f"Claude inbox errors {self.claude_inbox_errors!r}"
                )

    @contextmanager
    def hold(self, text):
        gate = threading.Event()
        with self.changed:
            self.blockers[text] = gate
        try:
            yield
        finally:
            gate.set()
            with self.changed:
                del self.blockers[text]


class MockModel(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def respond(self, content_type, body):
        self.send_response(200)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        with suppress(BrokenPipeError, ConnectionResetError):
            self.wfile.write(body)

    def json_response(self, value):
        self.respond("application/json", json.dumps(value).encode())

    def do_GET(self):
        self.json_response({"data": []})

    def do_POST(self):
        payload = json.loads(self.rfile.read(int(self.headers.get("Content-Length", 0))) or b"{}")
        if self.path.endswith("/responses"):
            self.codex(payload)
        elif "messages" in payload and "count_tokens" not in self.path:
            self.claude(payload)
        else:
            self.json_response({"input_tokens": 8})

    def codex(self, payload):
        command = self.server.traffic.record("codex", payload.get("input"))
        if command:
            item = {
                "type": "function_call",
                "id": "fc_" + secrets.token_hex(8),
                "name": "exec_command",
                "call_id": "call_" + secrets.token_hex(8),
                "arguments": json.dumps({"cmd": command, "login": False}),
            }
        else:
            item = {
                "type": "message",
                "id": "msg_" + secrets.token_hex(8),
                "role": "assistant",
                "status": "completed",
                "content": [{"type": "output_text", "text": "Received."}],
            }
        events = [
            {"type": "response.created", "response": {"id": "resp_test"}},
            {"type": "response.output_item.done", "item": item, "output_index": 0},
            {
                "type": "response.completed",
                "response": {
                    "id": "resp_test",
                    "status": "completed",
                    "output": [item],
                    "usage": {"input_tokens": 8, "output_tokens": 2, "total_tokens": 10},
                },
            },
        ]
        self.respond(
            "text/event-stream", "".join(f"data: {json.dumps(event)}\n\n" for event in events).encode()
        )

    def claude(self, payload):
        tool_id = "toolu_" + secrets.token_hex(8)
        command = self.server.traffic.record("claude", payload["messages"], tool_id)
        message = {
            "type": "message",
            "id": "msg_" + secrets.token_hex(8),
            "model": payload.get("model"),
            "role": "assistant",
            "content": [],
            "stop_reason": None,
            "stop_sequence": None,
            "usage": {"input_tokens": 8, "output_tokens": 1},
        }
        if command:
            block = {
                "type": "tool_use",
                "name": "Bash",
                "id": tool_id,
                "input": {},
            }
            delta = {"type": "input_json_delta", "partial_json": json.dumps({"command": command})}
            reason = "tool_use"
        else:
            block = {"type": "text", "text": ""}
            delta = {"type": "text_delta", "text": "Received."}
            reason = "end_turn"
        if not payload.get("stream"):
            if command:
                block["input"] = {"command": command}
            else:
                block["text"] = delta["text"]
            self.json_response(dict(message, content=[block], stop_reason=reason))
            return
        events = [
            ("message_start", {"message": message}),
            ("content_block_start", {"index": 0, "content_block": block}),
            ("content_block_delta", {"index": 0, "delta": delta}),
            ("content_block_stop", {"index": 0}),
            ("message_delta", {"delta": {"stop_reason": reason}, "usage": {"output_tokens": 2}}),
            ("message_stop", {}),
        ]
        body = "".join(
            f"event: {name}\ndata: {json.dumps(dict(type=name, **fields))}\n\n"
            for name, fields in events
        )
        self.respond("text/event-stream", body.encode())


class CodexTestClient:
    """Minimal Unix WebSocket client for starting the isolated App Server test thread."""

    def __init__(self, connection, reader):
        self.connection = connection
        self.reader = reader
        self.sequence = 0

    def handshake(self):
        key = base64.b64encode(secrets.token_bytes(16)).decode()
        request = (
            "GET / HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\n"
            "Connection: Upgrade\r\nSec-WebSocket-Version: 13\r\n"
            f"Sec-WebSocket-Key: {key}\r\n\r\n"
        )
        self.connection.sendall(request.encode())
        handle = self.reader.readline()
        if b" 101 " not in handle:
            raise AssertionError(f"Codex WebSocket refused the fixture: {handle!r}")
        headers = {}
        while (line := self.reader.readline()) not in (b"", b"\r\n"):
            name, value = line.split(b":", 1)
            headers[name.lower()] = value.strip()
        accept = hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()
        assert headers.get(b"sec-websocket-accept") == base64.b64encode(accept)
        self.request("initialize", {"clientInfo": {"name": "dm-native-test", "version": "1.0.0"}})
        self.send_json({"method": "initialized"})

    def send_frame(self, opcode, payload):
        length = len(payload)
        if length < 126:
            header = bytes((0x80 | opcode, 0x80 | length))
        elif length <= 65535:
            header = bytes((0x80 | opcode, 0x80 | 126)) + struct.pack("!H", length)
        else:
            header = bytes((0x80 | opcode, 0x80 | 127)) + struct.pack("!Q", length)
        mask = secrets.token_bytes(4)
        encoded = bytes(byte ^ mask[offset % 4] for offset, byte in enumerate(payload))
        self.connection.sendall(header + mask + encoded)

    def send_json(self, value):
        self.send_frame(1, json.dumps(value).encode())

    def read_message(self):
        parts = []
        while True:
            header = self.reader.read(2)
            if len(header) != 2:
                raise EOFError("End of Codex WebSocket response")
            flags, size = header
            if size == 126:
                size = struct.unpack("!H", self.reader.read(2))[0]
            elif size == 127:
                size = struct.unpack("!Q", self.reader.read(8))[0]
            if size > 16 * 1024 * 1024:
                raise AssertionError(f"Unexpected Codex WebSocket payload size {size}")
            payload = self.reader.read(size)
            if len(payload) != size:
                raise EOFError("Truncated Codex WebSocket response")
            opcode = flags & 0x0F
            if opcode == 9:
                self.send_frame(10, payload)
                continue
            if opcode == 8:
                raise EOFError("Codex closed the fixture WebSocket")
            if opcode not in (0, 1):
                raise AssertionError(f"Unexpected Codex WebSocket frame {opcode}")
            parts.append(payload)
            if flags & 0x80:
                return json.loads(b"".join(parts))

    def request(self, method, params):
        self.sequence += 1
        self.send_json({"id": self.sequence, "method": method, "params": params})
        deadline = time.monotonic() + 10
        while (remaining := deadline - time.monotonic()) > 0:
            self.connection.settimeout(remaining)
            value = self.read_message()
            if value.get("id") != self.sequence:
                continue
            if "error" in value:
                raise AssertionError(f"{method} failed: {value['error']!r}")
            return value["result"]
        raise TimeoutError(f"Codex did not answer {method}")


@contextmanager
def host_process(argv, cwd, env, *, capture_stdout=False):
    with tempfile.TemporaryFile() as log:
        child = subprocess.Popen(
            argv, cwd=cwd, env=env, stdin=subprocess.PIPE,
            stdout=subprocess.PIPE if capture_stdout else log, stderr=log,
            text=True, start_new_session=True,
        )
        try:
            yield child
        except Exception as error:
            size = log.seek(0, os.SEEK_END)
            log.seek(max(0, size - 7000))
            error.add_note(f"{Path(argv[0]).name} log tail\n{log.read().decode(errors='replace')}")
            raise
        finally:
            child.stdin.close()
            with suppress(ProcessLookupError):
                os.killpg(child.pid, signal.SIGTERM)
            try:
                child.wait(timeout=3)
            except subprocess.TimeoutExpired:
                with suppress(ProcessLookupError):
                    os.killpg(child.pid, signal.SIGKILL)
                child.wait()
            if child.stdout:
                child.stdout.close()


def check_claude_startup(stream, completed):
    for line in stream:
        with suppress(json.JSONDecodeError):
            if json.loads(line).get("type") == "result":
                completed.set()


def codex_idle(rpc, thread_id):
    deadline = time.monotonic() + 8
    while time.monotonic() < deadline:
        packet = rpc.request("thread/read", {"threadId": thread_id, "includeTurns": False})
        if packet["thread"]["status"]["type"] == "idle":
            return
        time.sleep(0.05)
    raise TimeoutError("Codex did not return to idle")


def socket_ready(path):
    deadline = time.monotonic() + 8
    while not path.is_socket():
        if time.monotonic() >= deadline:
            raise TimeoutError(f"Socket {path} was never created")
        time.sleep(0.05)


def connect_socket(path):
    deadline = time.monotonic() + 8
    while True:
        connection = socket.socket(socket.AF_UNIX)
        connection.settimeout(8)
        try:
            connection.connect(str(path))
            return connection
        except (FileNotFoundError, ConnectionRefusedError):
            connection.close()
            if time.monotonic() >= deadline:
                raise
            time.sleep(0.05)
        except BaseException:
            connection.close()
            raise


def claude_packet(text):
    return json.dumps({"type": "user", "message": {"role": "user", "content": text}}) + "\n"


def claude_hook(dm, report):
    socket_path = Path(os.environ["CLAUDE_CODE_MESSAGING_SOCKET"].removeprefix("uds:"))
    payload = sys.stdin.read()
    hook = json.loads(payload)
    metadata = socket_path.stat()
    binding = {
        "session_id": hook["session_id"],
        "socket": str(socket_path),
        "fingerprint": [metadata.st_dev, metadata.st_ino],
    }
    report_path = Path(report)
    if hook.get("source") == "clear":
        write_report(report_path.with_suffix(".before.json"), binding)
        deadline = time.monotonic() + 15
        while not report_path.with_suffix(".resume").exists():
            if time.monotonic() >= deadline:
                raise TimeoutError("The fixture did not release the Claude /clear hook")
            time.sleep(0.01)
    subprocess.run(
        [dm, "connect", "--hook", "--name", "claude-fixture", "--json"],
        input=payload, text=True, check=True, timeout=12,
    )
    write_report(report_path, binding)


def write_report(path, binding):
    updated = path.with_suffix(".tmp")
    updated.write_text(json.dumps(binding))
    updated.replace(path)


def cleared_binding(report, original_id):
    deadline = time.monotonic() + 12
    while time.monotonic() < deadline:
        if report.exists():
            binding = json.loads(report.read_text())
            if binding["session_id"] != original_id:
                return binding
        time.sleep(0.05)
    raise TimeoutError("Claude /clear did not register its new session")


def test_roundtrips(root, dm, claude_binary, codex_binary):
    claude_home = root / "claude"
    codex_home = root / "codex"
    claude_home.mkdir()
    codex_home.mkdir()
    endpoint = root / "codex.sock"
    claude_socket_file = root / "claude-binding.json"
    claude_id = str(uuid.uuid4())
    traffic = ModelTraffic(dm)
    hook = shlex.join(
        [sys.executable, str(Path(__file__).resolve()), "--claude-hook", str(dm), str(claude_socket_file)]
    )
    (claude_home / "settings.json").write_text(json.dumps(
        {"hooks": {"SessionStart": [{"hooks": [{"type": "command", "command": hook}]}]}}
    ))

    with ExitStack() as stack:
        server = stack.enter_context(ThreadingHTTPServer(("127.0.0.1", 0), MockModel))
        server.traffic = traffic
        threading.Thread(target=server.serve_forever, daemon=True).start()
        stack.callback(server.shutdown)
        model_url = f"http://127.0.0.1:{server.server_port}"
        state_dir = str(root / "mail")
        env = {
            "HOME": str(root),
            "PATH": os.pathsep.join(
                (str(Path(claude_binary).parent), str(Path(codex_binary).parent), os.defpath)
            ),
            "LANG": "en_US.UTF-8",
            "PYTHONDONTWRITEBYTECODE": "1",
            "CLAUDE_CONFIG_DIR": str(claude_home),
            "CODEX_HOME": str(codex_home),
            "DM_HOME": state_dir,
            "SESSION_MAIL_HOME": state_dir,
            "SESSION_MAIL_CODEX_SOCKET": str(endpoint),
            "DM_CODEX_SOCKET": str(endpoint),
            "ORCA_CLI_COMMAND": "/usr/bin/false",
            "GIT_CONFIG_COUNT": "1",
            "GIT_CONFIG_KEY_0": "protocol.allow",
            "GIT_CONFIG_VALUE_0": "never",
            "ANTHROPIC_BASE_URL": model_url,
            "ANTHROPIC_API_KEY": "local-fixture",
            "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1",
            "DISABLE_AUTOUPDATER": "1",
        }
        def run_dm(*args, overrides=None, body=None):
            result = subprocess.run(
                [str(dm), *args, "--json"], cwd=root, env=env | (overrides or {}),
                input=body, capture_output=True, text=True, timeout=20,
            )
            if result.returncode != 0:
                raise AssertionError(f"dm {args[0]}: {result.stdout} {result.stderr}")
            return json.loads(result.stdout)

        claude = stack.enter_context(host_process(
            [
                claude_binary, "-p", "--session-id", claude_id, "--input-format", "stream-json",
                "--output-format", "stream-json", "--verbose", "--strict-mcp-config",
                "--tools", "Bash", "--allowedTools", f"Bash({dm} reply *)", f"Bash({dm} inbox *)",
                "--setting-sources", "user", "--no-session-persistence",
            ],
            root, env, capture_stdout=True,
        ))
        startup_complete = threading.Event()
        threading.Thread(
            target=check_claude_startup, args=(claude.stdout, startup_complete), daemon=True
        ).start()
        claude.stdin.write(claude_packet("fixture-startup"))
        claude.stdin.flush()
        traffic.expect_input("claude", "fixture-startup")
        if not startup_complete.wait(12):
            raise TimeoutError("Claude did not finish its startup turn")
        original_binding = json.loads(claude_socket_file.read_text())
        assert original_binding["session_id"] == claude_id, original_binding
        claude_socket = Path(original_binding["socket"])
        socket_ready(claude_socket)

        config_file = codex_home / "config.toml"
        config = (
            'model = "gpt-5.4"\nmodel_provider = "fixture"\ndefault_permissions = "mail"\n'
            '[model_providers.fixture]\nname = "fixture"\n'
            f'base_url = "{model_url}/v1"\nwire_api = "responses"\nsupports_websockets = false\n'
            '[features]\nplugins = false\nnetwork_proxy = true\n[permissions.mail]\nextends = ":workspace"\n'
            "[permissions.mail.network]\nenabled = true\n[permissions.mail.network.unix_sockets]\n"
            + f'{json.dumps(str(claude_socket.resolve()))} = "allow"\n'
        )
        config_file.write_text(config)
        codex_mailbox = run_dm("connect", "--name", "codex-fixture")["id"]
        server_command = [
            str(dm), "run", "--resume", codex_mailbox, "--",
            codex_binary, "app-server", "--listen", f"unix://{endpoint}",
        ]
        stack.enter_context(host_process(server_command, root, env))
        connection = stack.enter_context(connect_socket(endpoint))
        rpc = CodexTestClient(connection, stack.enter_context(connection.makefile("rb")))
        rpc.handshake()
        codex_id = rpc.request(
            "thread/start",
            {
                "cwd": str(root),
                "model": "gpt-5.4",
                "modelProvider": "fixture",
                "approvalPolicy": "never",
            },
        )["thread"]["id"]
        identities = {
            "claude": {
                "CLAUDE_CODE_SESSION_ID": claude_id,
                "CLAUDE_CODE_MESSAGING_SOCKET": str(claude_socket),
            },
            "codex": {"CODEX_THREAD_ID": codex_id},
        }

        def mail(host, *args, body=None):
            return run_dm(*args, overrides=identities.get(host), body=body)

        def make_busy(host, marker):
            if host == "codex":
                rpc.request(
                    "turn/start",
                    {"threadId": codex_id, "input": [{"type": "text", "text": marker, "text_elements": []}]},
                )
            else:
                with socket.socket(socket.AF_UNIX) as client:
                    client.settimeout(5)
                    client.connect(str(claude_socket))
                    client.sendall(claude_packet(marker).encode())
            traffic.expect_input(host, marker)

        joined = mail("codex", "connect", "--session", codex_mailbox, "--name", "codex-fixture")
        assert joined["id"] == codex_mailbox, joined
        probe = "fixture-DM_SESSION_ID-probe"
        traffic.probe_codex_session(probe)
        make_busy("codex", probe)
        traffic.expect_codex_session(codex_mailbox)
        codex_idle(rpc, codex_id)
        claude_messages = []
        for origin, target in (("codex", "claude"), ("claude", "codex")):
            sessions = mail(origin, "list")["sessions"]
            targets = [row["address"] for row in sessions if row["name"] == f"{target}-fixture"]
            assert len(targets) == 1, sessions
            address = targets[0]
            for busy in (False, True):
                if not busy and target == "codex":
                    codex_idle(rpc, codex_id)
                token = secrets.token_hex(8)
                question, answer = f"질문 {token}\n다음 줄", f"답변 {token}"
                marker = f"working-{token}"
                traffic.answer_next(target, question, answer)
                with traffic.hold(marker):
                    if busy:
                        make_busy(target, marker)
                    receipt = mail(origin, "ask", address, "-", "--request-id", token, body=question)
                    assert receipt["recipient"] == address, receipt
                    if target == "claude":
                        claude_messages.append(receipt)
                traffic.expect_notice(target, "ask", question, message_id=receipt["id"])
                traffic.expect_notice(origin, "reply", answer, reply_to=receipt["id"])
                results = mail(origin, "wait", receipt["id"], "--timeout", "2s")
                assert results["questions"][0]["reply"]["body"] == answer, results
                print(f"{origin} -> {target} -> {origin}, {'working' if busy else 'idle'}: OK", flush=True)

        previous_mailbox = claude_messages[0]["recipient"]
        claude.stdin.write(claude_packet("/clear"))
        claude.stdin.flush()
        try:
            switching = cleared_binding(claude_socket_file.with_suffix(".before.json"), claude_id)
            assert switching["fingerprint"] == original_binding["fingerprint"], switching
            transition_question = "비공개 질문 during Claude /clear"
            during_clear = mail("codex", "ask", previous_mailbox, transition_question)
            assert during_clear["delivery"] == "submitted", during_clear
        finally:
            claude_socket_file.with_suffix(".resume").touch()
        cleared = cleared_binding(claude_socket_file, claude_id)
        assert cleared["socket"] == original_binding["socket"], cleared
        assert cleared["fingerprint"] == original_binding["fingerprint"], cleared

        sessions = mail("codex", "list")["sessions"]
        new_addresses = [
            row["address"] for row in sessions
            if row["name"] == "claude-fixture" and row["address"] != previous_mailbox
        ]
        assert len(new_addresses) == 1, sessions

        old_question = "질문 for Claude before /clear"
        saved = mail("codex", "ask", previous_mailbox, old_question)
        assert saved["recipient"] == previous_mailbox, saved
        assert saved["delivery"] == "submitted", saved
        assert saved["notify_state"] in ("mailbox", "unavailable"), saved
        new_question, answer = "질문 for Claude after /clear", "답변 after /clear"
        traffic.answer_next("claude", new_question, answer)
        fresh = mail("codex", "ask", new_addresses[0], new_question)
        traffic.expect_notice("claude", "ask", new_question, message_id=fresh["id"])
        traffic.expect_notice("codex", "reply", answer, reply_to=fresh["id"])
        with traffic.changed:
            assert all(
                notice.get("id") not in {saved["id"], during_clear["id"]}
                for notice in traffic.seen["claude"]
            ), saved
            assert not any(
                transition_question in request for request in traffic.requests["claude"]
            ), during_clear

        retained = mail("shell", "--session", previous_mailbox, "inbox")["messages"]
        by_id = {entry["id"]: entry for entry in retained}
        assert by_id[saved["id"]]["body"] == old_question, retained
        assert by_id[during_clear["id"]]["body"] == transition_question, retained
        assert all(entry["id"] in by_id for entry in claude_messages), retained
        print("Claude /clear preserved the old mailbox and woke only the new session: OK", flush=True)


def main():
    if len(sys.argv) == 4 and sys.argv[1] == "--claude-hook":
        claude_hook(*sys.argv[2:])
        return
    if not os.environ.get("DM_BIN"):
        raise SystemExit("Set DM_BIN to the new dm executable from this checkout.")
    dm = Path(os.environ["DM_BIN"]).expanduser().resolve(strict=True)
    if not dm.is_file() or not os.access(dm, os.X_OK):
        raise SystemExit(f"DM_BIN is not an executable file: {dm}")
    claude, codex = (shutil.which(host) for host in ("claude", "codex"))
    if not claude or not codex:
        raise SystemExit("Install Claude Code and Codex first.")
    with tempfile.TemporaryDirectory(prefix="dm-native-", dir="/tmp") as directory:
        test_roundtrips(Path(directory), dm, claude, codex)


if __name__ == "__main__":
    main()

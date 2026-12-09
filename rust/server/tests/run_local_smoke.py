"""Exercise the compiled Server and Agent using only ephemeral loopback sockets."""

import argparse
from contextlib import ExitStack
import hashlib
import os
from pathlib import Path
from queue import Empty, Queue
import secrets
import socket
import subprocess
import tempfile
from threading import Thread
from time import monotonic

TIMEOUT = 5


def openssl(directory, *args):
    result = subprocess.run(
        ["openssl", *args], cwd=directory, capture_output=True, text=True, timeout=20
    )
    if result.returncode != 0:
        raise RuntimeError(result.stderr)


def make_certs(directory):
    for name in ("ca", "untrusted"):
        openssl(
            directory, "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2",
            "-subj", f"/CN={name}", "-addext", "basicConstraints=critical,CA:TRUE",
            "-keyout", f"{name}.key", "-out", f"{name}.pem",
        )
    (directory / "extensions.cnf").write_text(
        "subjectAltName=DNS:localhost\nextendedKeyUsage=serverAuth\n"
        "basicConstraints=critical,CA:FALSE\n"
    )
    openssl(
        directory, "req", "-new", "-newkey", "rsa:2048", "-nodes",
        "-subj", "/CN=localhost", "-keyout", "server.key", "-out", "server.csr",
    )
    openssl(
        directory, "x509", "-req", "-in", "server.csr", "-CA", "ca.pem",
        "-CAkey", "ca.key", "-CAcreateserial", "-days", "2",
        "-extfile", "extensions.cnf", "-out", "server.pem",
    )


class Process:
    def __init__(self, stack, args, cwd, token):
        env = dict(os.environ, MUYUN_FRP_TOKEN=token)
        self.process = stack.enter_context(
            subprocess.Popen(
                args, cwd=cwd, env=env, stdout=subprocess.DEVNULL,
                stderr=subprocess.PIPE, text=True,
            )
        )
        stack.callback(self.stop)
        self.output = []
        self.lines = Queue()
        Thread(target=self.read_log, daemon=True).start()

    def read_log(self):
        for line in self.process.stderr:
            line = line.rstrip()
            self.output.append(line)
            self.lines.put(line)
        self.lines.put(None)

    def expect(self, prefix, timeout=TIMEOUT):
        deadline = monotonic() + timeout
        while True:
            try:
                line = self.lines.get(timeout=max(0, deadline - monotonic()))
            except Empty:
                line = None
            if line is None:
                raise AssertionError(f"missing {prefix!r} in {self.output!r}")
            if line.startswith(prefix):
                return line[len(prefix):]

    def stop(self):
        if self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(timeout=TIMEOUT)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait(timeout=TIMEOUT)


def connect(port):
    return socket.create_connection(("127.0.0.1", port), TIMEOUT)


def accepted(listener):
    conn, _ = listener.accept()
    conn.settimeout(TIMEOUT)
    return conn


def read_all(conn):
    data = bytearray()
    while chunk := conn.recv(16384):
        data.extend(chunk)
    return bytes(data)


def assert_closed(conn):
    try:
        assert conn.recv(1) == b"", "expected TCP EOF"
    except ConnectionResetError:
        pass


def exchange(client, target, payload):
    client.sendall(payload)
    client.shutdown(socket.SHUT_WR)
    assert read_all(target) == payload
    response = hashlib.sha256(payload).digest()
    target.sendall(response)
    target.shutdown(socket.SHUT_WR)
    assert read_all(client) == response


def fill_until_stalled(client):
    client.settimeout(0.3)
    sent = 0
    chunk = b"x" * (64 * 1024)
    try:
        while sent < 16 * 1024 * 1024:
            sent += client.send(chunk)
    except socket.timeout:
        assert sent > 64 * 1024, f"stalled unexpectedly early at {sent} bytes"
        return sent
    raise AssertionError("paused target did not backpressure source within 16 MiB")


def smoke(bin_dir, directory):
    token = secrets.token_urlsafe(24)
    make_certs(directory)
    with socket.socket() as reservation:
        reservation.bind(("127.0.0.1", 0))
        target_port = reservation.getsockname()[1]
    target_address = f"127.0.0.1:{target_port}"
    with ExitStack() as stack:
        server = Process(
            stack, [bin_dir / "muyun-frp-server", "127.0.0.1:0", "127.0.0.1:0",
                    "server.pem", "server.key"],
            directory, token,
        )
        agent_address = server.expect("Agent listener: ")
        tcp_port = int(server.expect("TCP listener: ").rsplit(":", 1)[1])

        def agent(password=token, name="localhost", ca="ca.pem"):
            return Process(
                stack, [bin_dir / "muyun-frp-agent", agent_address, name, target_address, ca],
                directory, password,
            )

        for options, stage in (
            ({"password": token + "-wrong"}, "Agent: Agent authentication rejected"),
            ({"ca": "untrusted.pem"}, "Agent: verify Server TLS:"),
            ({"name": "wrong.localhost"}, "Agent: verify Server TLS:"),
        ):
            candidate = agent(**options)
            candidate.expect(stage)
            assert candidate.process.wait(timeout=TIMEOUT) != 0
        with connect(tcp_port) as no_agent:
            assert_closed(no_agent)
        print("Rejected incorrect token, trust root and certificate name")

        primary = agent()
        primary.expect("Agent authenticated")
        server.expect("Agent authenticated")
        second = agent()
        assert second.process.wait(timeout=TIMEOUT) != 0

        # The target starts after this first dial fails.
        with connect(tcp_port) as refused:
            assert_closed(refused)
        primary.expect("stream 1: target dial:")
        server.expect("stream 1: Agent rejected target connection")
        listener = stack.enter_context(socket.socket())
        listener.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 8192)
        listener.bind(("127.0.0.1", target_port))
        listener.settimeout(TIMEOUT)
        listener.listen()
        print("Rejected a second Agent and recovered from a failed target dial")

        with ExitStack() as flows:
            idle = []
            for _ in range(32):
                client = flows.enter_context(connect(tcp_port))
                idle.append((client, flows.enter_context(accepted(listener))))
            with connect(tcp_port) as excess:
                assert_closed(excess)
            for client, upstream in idle:
                exchange(client, upstream, b"limit")
        print("Enforced the 32-stream limit and drained all admitted streams")

        with ExitStack() as flows:
            slow = flows.enter_context(connect(tcp_port))
            slow_target = flows.enter_context(accepted(listener))
            stalled_at = fill_until_stalled(slow)
            first = flows.enter_context(connect(tcp_port))
            first_target = flows.enter_context(accepted(listener))
            second = flows.enter_context(connect(tcp_port))
            second_target = flows.enter_context(accepted(listener))
            exchange(second, second_target, b"second request" * 800)
            exchange(first, first_target, b"first request\0" * 1600)
            print(f"Verified two half-closed exchanges while a third stalled at {stalled_at} bytes")
            slow.settimeout(TIMEOUT)
            slow.shutdown(socket.SHUT_WR)
            assert read_all(slow_target) == b"x" * stalled_at
            slow_target.shutdown(socket.SHUT_WR)
            assert_closed(slow)

            client = flows.enter_context(connect(tcp_port))
            flows.enter_context(accepted(listener))
            primary.stop()
            assert_closed(client)
            server.expect("Agent session ended:")
        print("Server closed live client sockets when Agent exited")

        replacement = agent()
        replacement.expect("Agent authenticated")
        server.expect("Agent authenticated")
        with connect(tcp_port), accepted(listener) as idle_target:
            server.process.kill()
            server.process.wait(timeout=TIMEOUT)
            assert_closed(idle_target)
            replacement.expect("Agent: Server session ended:")
            assert replacement.process.wait(timeout=TIMEOUT) != 0
        print("Agent closed the live target socket when the Server transport ended")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, default=Path("target/debug"))
    options = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="muyunfrp-smoke-") as scratch:
        smoke(options.bin_dir.resolve(), Path(scratch))

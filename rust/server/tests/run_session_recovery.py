"""Test Agent reconnect with the compiled binaries and a silent loopback partition."""

import argparse
from contextlib import ExitStack
from pathlib import Path
from select import select
import secrets
import socket
import tempfile
from threading import Event, Thread

from run_local_smoke import (
    Process, TIMEOUT, accepted, assert_closed, connect, exchange, make_certs,
)


class Proxy:
    def __init__(self, stack, listener, upstream):
        self.listener = listener
        self.upstream = upstream
        self.pause = Event()
        self.paused = Event()
        self.resume = Event()
        self.disconnect = Event()
        self.stop = Event()
        self.failure = None
        self.listener.settimeout(0.1)
        self.listener.listen()
        self.thread = Thread(target=self.run, daemon=True)
        self.thread.start()
        stack.callback(self.close)

    def run(self):
        try:
            while not self.stop.is_set():
                try:
                    client, _ = self.listener.accept()
                except socket.timeout:
                    continue
                with client, socket.create_connection(self.upstream, TIMEOUT) as server:
                    client.settimeout(TIMEOUT)
                    self.forward(client, server)
        except Exception as error:
            self.failure = error

    def forward(self, client, server):
        while not self.stop.is_set():
            if self.pause.is_set():
                # Leave both TCP connections open. Resuming discards this old
                # bridge and allows the next queued Agent attempt through.
                self.paused.set()
                self.resume.wait()
                self.pause.clear()
                return
            if self.disconnect.is_set():
                self.disconnect.clear()
                return
            readable, _, _ = select([client, server], [], [], 0.05)
            for source in readable:
                try:
                    data = source.recv(16384)
                    if not data:
                        return
                    destination = server if source is client else client
                    destination.sendall(data)
                except ConnectionError:
                    return

    def close(self):
        self.stop.set()
        self.resume.set()
        self.thread.join(timeout=TIMEOUT)
        assert not self.thread.is_alive(), "proxy worker failed to stop"
        if self.failure:
            raise self.failure


def recovery(bin_dir, directory):
    token = secrets.token_urlsafe(24)
    make_certs(directory)
    with ExitStack() as stack:
        target = stack.enter_context(socket.socket())
        target.bind(("127.0.0.1", 0))
        target.settimeout(TIMEOUT)
        target.listen()
        target_port = target.getsockname()[1]

        def agent(address, password=token, name="localhost", ca="ca.pem"):
            return Process(
                stack, [bin_dir / "muyun-frp-agent", "--reconnect", address, name,
                        f"127.0.0.1:{target_port}", ca],
                directory, password,
            )

        # Release the OS-selected port before dialing. A bound, non-listening
        # socket can leave the connect pending on Darwin instead of refusing.
        with socket.socket() as reservation:
            reservation.bind(("127.0.0.1", 0))
            proxy_port = reservation.getsockname()[1]
        primary = agent(f"127.0.0.1:{proxy_port}")
        # No Server process exists yet. Observe retries and the backoff cap.
        for delay in (250, 500, 1000, 2000, 4000, 4000):
            primary.expect(f"Agent reconnect in {delay} ms: connect Server TCP:")
        pid = primary.process.pid
        downstream = stack.enter_context(socket.socket())
        downstream.bind(("127.0.0.1", proxy_port))
        server = Process(
            stack, [bin_dir / "muyun-frp-server", "127.0.0.1:0", "127.0.0.1:0",
                    "server.pem", "server.key"],
            directory, token,
        )
        agent_address = server.expect("Agent listener: ")
        server_port = int(agent_address.rsplit(":", 1)[1])
        tcp_port = int(server.expect("TCP listener: ").rsplit(":", 1)[1])

        for options, message in (
            ({"password": token + "-wrong"}, "Agent: Agent authentication rejected"),
            ({"ca": "untrusted.pem"}, "Agent: verify Server TLS:"),
            ({"name": "wrong.localhost"}, "Agent: verify Server TLS:"),
        ):
            candidate = agent(agent_address, **options)
            candidate.expect(message)
            assert candidate.process.wait(timeout=TIMEOUT) != 0
            assert not any(line.startswith("Agent reconnect in ") for line in candidate.output)

        proxy = Proxy(stack, downstream, ("127.0.0.1", server_port))
        primary.expect("Agent authenticated", timeout=10)
        server.expect("Agent authenticated")
        with connect(tcp_port) as client, accepted(target) as upstream:
            exchange(client, upstream, b"Agent started before Server\x00")
        print("Agent recovered from connection refusal and forwarded after Server started", flush=True)

        with connect(tcp_port) as old_client, accepted(target) as old_target:
            old_target.sendall(b"a")
            assert old_client.recv(1) == b"a"
            old_client.sendall(b"b")
            assert old_target.recv(1) == b"b"

            proxy.pause.set()
            assert proxy.paused.wait(TIMEOUT), "proxy did not pause forwarding"
            # The proxy keeps both transport sockets open until these assertions finish.
            server.expect("Agent session ended: WebSocket Pong timed out", timeout=45)
            primary.expect("Agent reconnect in 250 ms: Server session ended: WebSocket Pong timed out")
            assert_closed(old_client)
            assert_closed(old_target)
            proxy.resume.set()
        print("Silent partition reclaimed the old client and target before restoring transport", flush=True)

        primary.expect("Agent authenticated", timeout=10)
        server.expect("Agent authenticated")
        assert primary.process.pid == pid and primary.process.poll() is None
        with connect(tcp_port) as client, accepted(target) as upstream:
            exchange(client, upstream, bytes(range(256)) * 128)
        print("The same Agent process reconnected and forwarded new traffic", flush=True)

        with connect(tcp_port) as client, accepted(target) as upstream:
            proxy.disconnect.set()
            server.expect("Agent session ended:")
            assert "Server session ended:" in primary.expect("Agent reconnect in ")
            assert_closed(client)
            assert_closed(upstream)
        primary.expect("Agent authenticated", timeout=10)
        server.expect("Agent authenticated")
        assert primary.process.pid == pid and primary.process.poll() is None
        with connect(tcp_port) as client, accepted(target) as upstream:
            exchange(client, upstream, b"reopened after transport closed")
        with connect(tcp_port) as client, accepted(target) as upstream:
            primary.stop()
            assert_closed(client)
            assert_closed(upstream)
        print("The same Agent also recovered from an ordinary transport close", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, default=Path("target/debug"))
    options = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="muyunfrp-recovery-") as scratch:
        recovery(options.bin_dir.resolve(), Path(scratch))

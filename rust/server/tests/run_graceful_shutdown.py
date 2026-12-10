"""Verify real Server SIGTERM with two isolated Agent tunnels."""

import argparse
from contextlib import ExitStack
import errno
from pathlib import Path
import secrets
import signal
import socket
import subprocess
import tempfile
from time import monotonic, sleep

from run_local_smoke import (
    Process, TIMEOUT, accepted, assert_closed, connect, make_certs, read_all,
)
from run_multi_tunnel import TLS, port, ready, reserve, tunnel

GRACE = 4


def refused(port_number):
    try:
        with connect(port_number):
            raise AssertionError(f"listener {port_number} still accepted TCP")
    except OSError as error:
        assert error.errno == errno.ECONNREFUSED, error


def assert_reset(conn):
    try:
        received = conn.recv(1)
    except ConnectionResetError:
        return
    raise AssertionError(f"expected TCP reset after a truncated response, got {received!r}")


def start_agent(stack, binary, directory, addresses, name, target, token):
    return Process(
        stack, [binary, f"127.0.0.1:{addresses[name, 'Agent listener']}",
                "localhost", f"127.0.0.1:{port(target)}", "ca.pem"],
        directory, token,
    )


def verify(bin_dir, directory):
    server_binary = bin_dir / "muyun-frp-server"
    agent_binary = bin_dir / "muyun-frp-agent"
    socket_path = directory / "diag.sock"
    config = directory / "tunnels.toml"
    alpha_token, beta_token = (secrets.token_urlsafe(24) for _ in range(2))
    (directory / "beta.token").write_text(beta_token)
    config.write_text(
        TLS + f'shutdown_grace_seconds = {GRACE}\ndiagnostics_socket = "diag.sock"\n'
        + tunnel("alpha", 0, 0, 'token_env = "MUYUN_FRP_TOKEN"')
        + tunnel("beta", 0, 0, 'token_file = "beta.token"')
    )

    with ExitStack() as stack:
        targets = {name: reserve(stack) for name in ("alpha", "beta")}
        for target in targets.values():
            target.listen()
        server = Process(stack, [server_binary, "--config", config], directory, alpha_token)
        addresses = ready(server, targets.keys())

        for name, token in (("alpha", alpha_token), ("beta", beta_token)):
            agent = start_agent(stack, agent_binary, directory, addresses, name, targets[name], token)
            agent.expect("Agent authenticated")
            server.expect(f"Tunnel {name}: Agent authenticated")

        def flow(name, marker):
            client = stack.enter_context(connect(addresses[name, "TCP listener"]))
            target = stack.enter_context(accepted(targets[name]))
            client.sendall(marker)
            assert target.recv(len(marker), socket.MSG_WAITALL) == marker
            return client, target

        status = [server_binary, "status", "--socket", socket_path]
        assert subprocess.run(status, capture_output=True, timeout=TIMEOUT).returncode == 0
        client, target = flow("alpha", b"alpha")
        held_client, held_target = flow("beta", b"beta")

        # Send and observe a live prefix, then pause this application until
        # both listeners are known to have closed.
        first_response = b"before SIGTERM"
        target.sendall(first_response)
        assert client.recv(len(first_response), socket.MSG_WAITALL) == first_response
        sent = monotonic()
        server.process.terminate()
        server.expect(f"Server: shutdown requested; drain deadline is {GRACE}s")
        draining = {server.expect("Tunnel ") for _ in range(2)}
        assert draining == {
            f"{name}: Listeners closed; draining admitted streams" for name in targets
        }
        for address in addresses.values():
            refused(address)
        for name, token in (("alpha", alpha_token), ("beta", beta_token)):
            rejected = start_agent(stack, agent_binary, directory, addresses, name, targets[name], token)
            assert rejected.process.wait(timeout=TIMEOUT) != 0
        assert subprocess.run(status, capture_output=True, timeout=TIMEOUT).returncode == 2

        # A repeated stop request must leave the original deadline in force.
        server.process.terminate()
        payload = b"client data and FIN after SIGTERM\0" * 4096
        client.sendall(payload)
        client.shutdown(socket.SHUT_WR)
        assert read_all(target) == payload
        response = b"responder data and FIN after request EOF\0" * 4096
        target.sendall(response)
        target.shutdown(socket.SHUT_WR)
        assert read_all(client) == response
        assert server.process.poll() is None

        server.expect("Server: drain deadline reached")
        assert server.process.wait(timeout=TIMEOUT) == 0
        elapsed = monotonic() - sent
        assert GRACE - 0.1 <= elapsed < GRACE + 1.5, elapsed
        assert_reset(held_client)
        assert_closed(held_target)
        assert not socket_path.exists()
        assert not any("drain complete" in line for line in server.output)
        print(f"Finished a half-closed transfer and enforced one {GRACE}s deadline across two tunnels ({elapsed:.2f}s)")

    with ExitStack() as stack:
        alpha_target, beta_target = (reserve(stack) for _ in range(2))
        alpha_target.listen()
        beta_target.listen()
        server = Process(stack, [server_binary, "--config", config], directory, alpha_token)
        addresses = ready(server, {"alpha", "beta"})
        alpha = start_agent(stack, agent_binary, directory, addresses, "alpha", alpha_target, alpha_token)
        start_agent(stack, agent_binary, directory, addresses, "beta", beta_target, beta_token)
        assert {server.expect("Tunnel ") for _ in range(2)} == {
            f"{name}: Agent authenticated" for name in ("alpha", "beta")
        }

        def response_stream(name, listener, payload):
            client = stack.enter_context(connect(addresses[name, "TCP listener"]))
            target = stack.enter_context(accepted(listener))
            target.sendall(payload)
            assert client.recv(len(payload), socket.MSG_WAITALL) == payload
            return client, target

        truncated, _ = response_stream("alpha", alpha_target, b"partial response")
        half_closed, half_target = response_stream("alpha", alpha_target, b"complete response")
        half_target.shutdown(socket.SHUT_WR)
        assert half_closed.recv(1) == b""
        sibling, sibling_target = response_stream("beta", beta_target, b"beta prefix")

        server.process.terminate()
        server.expect(f"Server: shutdown requested; drain deadline is {GRACE}s")
        draining = {server.expect("Tunnel ") for _ in range(2)}
        assert draining == {
            f"{name}: Listeners closed; draining admitted streams" for name in ("alpha", "beta")
        }
        for address in addresses.values():
            refused(address)
        alpha.process.kill()
        assert alpha.process.wait(timeout=TIMEOUT) < 0
        server.expect("Tunnel alpha: Agent session ended during shutdown:")
        assert_reset(truncated)
        assert half_closed.recv(1) == b""
        assert server.process.poll() is None

        sibling.sendall(b"beta request tail")
        sibling.shutdown(socket.SHUT_WR)
        assert read_all(sibling_target) == b"beta request tail"
        sibling_target.sendall(b"beta response tail")
        sibling_target.shutdown(socket.SHUT_WR)
        assert read_all(sibling) == b"beta response tail"
        server.expect("Server: drain interrupted")
        assert server.process.wait(timeout=TIMEOUT) == 1
        assert not any("drain complete" in line or "drain deadline reached" in line for line in server.output)
        assert not socket_path.exists()
        print("Agent loss reset the partial response, preserved the prior FIN and let the sibling tunnel drain")

    with ExitStack() as stack:
        targets = {name: reserve(stack) for name in ("alpha", "beta")}
        for target in targets.values():
            target.listen()
        server = Process(stack, [server_binary, "--config", config], directory, alpha_token)
        addresses = ready(server, targets.keys())
        flows = {}
        for name, token in (("alpha", alpha_token), ("beta", beta_token)):
            agent = start_agent(stack, agent_binary, directory, addresses, name, targets[name], token)
            agent.expect("Agent authenticated")
            server.expect(f"Tunnel {name}: Agent authenticated")
            client = stack.enter_context(connect(addresses[name, "TCP listener"]))
            target = stack.enter_context(accepted(targets[name]))
            client.sendall(b"active")
            assert target.recv(6, socket.MSG_WAITALL) == b"active"
            flows[name] = (client, target)

        restart = subprocess.run(
            [server_binary, "restart", "--socket", socket_path, "alpha"],
            capture_output=True, text=True, timeout=TIMEOUT,
        )
        assert restart.returncode == 0 and "draining" in restart.stdout
        server.expect("Tunnel alpha: Listeners closed; draining admitted streams")
        local_drain_seen = monotonic()
        sleep(GRACE / 2)
        sent = monotonic()
        server.process.send_signal(signal.SIGINT)
        server.expect(f"Server: shutdown requested; drain deadline is {GRACE}s")
        server.expect("Tunnel beta: Listeners closed; draining admitted streams")
        for address in addresses.values():
            refused(address)

        # The old tunnel deadline has passed. The global shutdown must still
        # allow the already admitted alpha flow to finish both directions.
        sleep(max(0, local_drain_seen + GRACE + 0.1 - monotonic()))
        client, target = flows["alpha"]
        client.sendall(b"alpha tail past the tunnel deadline")
        client.shutdown(socket.SHUT_WR)
        assert read_all(target) == b"alpha tail past the tunnel deadline"
        target.sendall(b"alpha response after global shutdown")
        target.shutdown(socket.SHUT_WR)
        assert read_all(client) == b"alpha response after global shutdown"

        server.expect("Server: drain deadline reached")
        assert server.process.wait(timeout=TIMEOUT) == 0
        elapsed = monotonic() - sent
        assert GRACE - 0.1 <= elapsed < GRACE + 1.5, elapsed
        assert_reset(flows["beta"][0])
        assert_closed(flows["beta"][1])
        assert not socket_path.exists()
        assert sum(line.startswith("Tunnel alpha: Agent listener:") for line in server.output) == 1
        print("Global shutdown superseded an in-flight tunnel restart without reopening listeners")

    # The deadline case above exercises a normal completion in one tunnel
    # while another stays open. Also test the final stream in a Server process.
    # Use the positional entry point here.
    args = [server_binary, "127.0.0.1:0", "127.0.0.1:0", "server.pem", "server.key"]
    with ExitStack() as stack:
        upstream = reserve(stack)
        upstream.listen()
        server = Process(stack, args, directory, alpha_token)
        agent_port = int(server.expect("Agent listener: ").rsplit(":", 1)[1])
        tcp_port = int(server.expect("TCP listener: ").rsplit(":", 1)[1])
        agent = Process(
            stack, [agent_binary, f"127.0.0.1:{agent_port}", "localhost",
                    f"127.0.0.1:{port(upstream)}", "ca.pem"],
            directory, alpha_token,
        )
        agent.expect("Agent authenticated")
        server.expect("Agent authenticated")
        with connect(tcp_port) as client, accepted(upstream) as target:
            target.sendall(b"!")  # the stream is established before SIGTERM
            assert client.recv(1) == b"!"
            server.process.terminate()
            server.expect("Listeners closed; draining admitted streams")
            # Send a response and close its write half before reading the
            # request. The Server may finish while the Agent is still writing
            # the request's tail to its target.
            request = b"last request\0" * 8192
            target.sendall(b"last response")
            target.shutdown(socket.SHUT_WR)
            client.sendall(request)
            client.shutdown(socket.SHUT_WR)
            assert read_all(client) == b"last response"
            assert read_all(target) == request
        server.expect("Server: drain complete")
        assert server.process.wait(timeout=2) == 0
        print("Delivered the final request, response and both EOFs before an early Server exit")

    with ExitStack() as stack:
        server = Process(stack, args, directory, alpha_token)
        agent_port = int(server.expect("Agent listener: ").rsplit(":", 1)[1])
        server.expect("TCP listener: ")
        # Complete TLS and leave the accepted connection waiting for Upgrade.
        incomplete = Process(
            stack, ["openssl", "s_client", "-connect", f"127.0.0.1:{agent_port}",
                    "-servername", "localhost", "-CAfile", "ca.pem", "-verify_hostname",
                    "localhost", "-verify_return_error", "-tls1_3", "-brief", "-ign_eof"],
            directory, alpha_token,
        )
        incomplete.expect("CONNECTION ESTABLISHED")
        assert incomplete.process.poll() is None
        server.process.terminate()
        assert server.process.wait(timeout=2) == 0
        incomplete.process.wait(timeout=2)
        server.expect("Server: drain complete")
        print("Exited promptly with no streams and an incomplete Agent handshake")

    for value in (0, 301):
        with ExitStack() as stack:
            config.write_text(
                TLS + f"shutdown_grace_seconds = {value}\n"
                + tunnel("alpha", 0, 0, 'token_env = "MUYUN_FRP_TOKEN"')
            )
            server = Process(stack, [server_binary, "--config", config], directory, alpha_token)
            server.expect("Server: shutdown_grace_seconds must be between 1 and 300")
            assert server.process.wait(timeout=TIMEOUT) == 1


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, default=Path("target/debug"))
    options = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="mfrp-drain-", dir="/tmp") as scratch:
        directory = Path(scratch)
        make_certs(directory)
        verify(options.bin_dir.resolve(), directory)

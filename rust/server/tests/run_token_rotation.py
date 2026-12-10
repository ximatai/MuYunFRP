"""Verify live per-tunnel credential rotation with the built Server and Agent."""

import argparse
from contextlib import ExitStack
import os
from pathlib import Path
import secrets
import socket
import subprocess
import tempfile

from run_graceful_shutdown import refused, start_agent
from run_local_smoke import (
    Process, TIMEOUT, accepted, assert_closed, connect, exchange, make_certs,
)
from run_multi_tunnel import TLS, forward, ready, reserve, tunnel

GRACE = 4
ROTATING = "Tunnel alpha: Admission paused for credential rotation; draining admitted streams"


def replace_token(path, value):
    temporary = path.with_suffix(".new")
    with os.fdopen(os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w") as output:
        output.write(value)
    temporary.replace(path)


def verify(bin_dir, directory):
    server_bin = bin_dir / "muyun-frp-server"
    agent_bin = bin_dir / "muyun-frp-agent"
    config = directory / "tunnels.toml"
    endpoint = directory / "rotate.sock"
    credential = directory / "alpha.token"
    contender = directory / "gamma.token"
    old, new, beta, final = tokens = tuple(secrets.token_urlsafe(24) for _ in range(4))
    replace_token(credential, old)
    settings = TLS + f'diagnostics_socket = "rotate.sock"\nshutdown_grace_seconds = {GRACE}\n'
    sibling = tunnel("beta", 0, 0, 'token_env = "MUYUN_FRP_TOKEN"')
    baseline = settings + tunnel("alpha", 0, 0, 'token_file = "alpha.token"') + sibling
    config.write_text(baseline)
    processes = []

    def query(expected, command, name="alpha"):
        result = subprocess.run(
            [server_bin, command, "--socket", endpoint, name],
            cwd=directory.parent, capture_output=True, text=True, timeout=TIMEOUT,
        )
        report = result.stdout + result.stderr
        assert not any(token in report for token in tokens)
        assert result.returncode == expected, (command, name, result.returncode, report)
        return report

    def start_server(stack):
        server = Process(stack, [server_bin, "--config", config], directory.parent, beta)
        processes.append(server)
        return server

    def connect_agent(stack, addresses, targets, name, token, expected=None):
        agent = start_agent(stack, agent_bin, directory, addresses, name, targets[name], token)
        processes.append(agent)
        if expected:
            agent.expect(expected)
        return agent

    def authenticate(stack, server, addresses, targets, name, token):
        agent = connect_agent(stack, addresses, targets, name, token, "Agent authenticated")
        server.expect(f"Tunnel {name}: Agent authenticated")
        return agent

    def reject_old(stack, server, addresses, targets, rejected_token):
        agent = connect_agent(stack, addresses, targets, "alpha", rejected_token,
                              "Agent: Agent authentication rejected")
        assert agent.process.wait(timeout=TIMEOUT) != 0
        server.expect("Tunnel alpha: Agent connection: Agent authentication rejected")

    with ExitStack() as stack:
        targets = {name: reserve(stack) for name in ("alpha", "beta")}
        for target in targets.values():
            target.listen()
        server = start_server(stack)
        addresses = ready(server, targets)
        alpha_port, beta_port = (addresses[name, "TCP listener"] for name in targets)
        authenticate(stack, server, addresses, targets, "alpha", old)
        authenticate(stack, server, addresses, targets, "beta", beta)
        assert "already applied" in query(0, "rotate")
        assert "updated process environment" in query(1, "rotate", "beta")
        assert "Unknown tunnel" in query(1, "rotate", "missing")

        with (connect(alpha_port) as old_client, accepted(targets["alpha"]) as old_target,
              connect(beta_port) as sibling_client, accepted(targets["beta"]) as sibling_target):
            credential.unlink()
            assert "inspect token_file" in query(1, "rotate")
            os.mkfifo(credential, 0o600)
            assert "must be a regular file" in query(1, "rotate")
            for invalid in ("", "x" * 257):
                replace_token(credential, invalid)
                assert "token must be 1 to 256 bytes" in query(1, "rotate")
            replace_token(credential, beta)
            assert "credential matches tunnel beta" in query(1, "rotate")
            assert "agent=online" in query(0, "status")
            forward(alpha_port, targets["alpha"], b"new stream after failed rotation")
            old_client.sendall(b"old session is still live")
            assert old_target.recv(25, socket.MSG_WAITALL) == b"old session is still live"

            # Change the on-disk entry's addresses and credential source.
            # Apply must still use the originally registered file and sockets.
            replace_token(contender, old)
            changed = (
                settings
                + tunnel("alpha", beta_port, beta_port, 'token_file = "gamma.token"')
                + sibling + tunnel("gamma", 0, 0, 'token_file = "gamma.token"')
            )
            config.write_text(changed)
            replace_token(credential, new)
            assert "rotation scheduled; draining" in query(0, "rotate")
            server.expect(ROTATING)
            assert "listeners=draining" in query(0, "status")
            for command in ("stop", "restart", "rotate"):
                query(1, command)
            assert "credential matches tunnel alpha" in query(1, "add", "gamma")
            replace_token(contender, new)
            assert "credential matches tunnel alpha" in query(1, "add", "gamma")
            with connect(alpha_port) as blocked_client:
                assert_closed(blocked_client)
            with connect(addresses["alpha", "Agent listener"]) as blocked_agent:
                assert_closed(blocked_agent)
            forward(beta_port, targets["beta"], b"sibling opened during rotation")
            exchange(old_client, old_target, b"previously admitted flow drains through old Agent")

            assert ready(server, {"alpha"}) == {
                key: value for key, value in addresses.items() if key[0] == "alpha"
            }
            reject_old(stack, server, addresses, targets, old)
            authenticate(stack, server, addresses, targets, "alpha", new)
            forward(alpha_port, targets["alpha"], b"new credential carries traffic")
            exchange(sibling_client, sibling_target, b"existing sibling flow survived rotation")
            assert "already applied" in query(0, "rotate")
            assert config.read_text() == changed
            assert credential.read_text() == new
            print("Invalid candidates preserved the old session; rotation drained it and kept the sibling live")

        config.write_text(baseline)
        assert "draining" in query(0, "stop")
        server.expect("Tunnel alpha: Listeners closed")
        assert "listeners=stopped" in query(0, "status")
        assert "must be running" in query(1, "rotate")
        assert "restarted" in query(0, "restart")
        ready(server, {"alpha"})
        reject_old(stack, server, addresses, targets, old)
        authenticate(stack, server, addresses, targets, "alpha", new)
        server.stop()
        assert server.process.returncode == 0

        server = start_server(stack)
        addresses = ready(server, targets)
        alpha_port = addresses["alpha", "TCP listener"]
        reject_old(stack, server, addresses, targets, old)
        authenticate(stack, server, addresses, targets, "alpha", new)
        forward(alpha_port, targets["alpha"], b"credential persists after Server restart")
        print("The old token was rejected after tunnel and Server restarts; the new token forwarded")

        with connect(alpha_port) as held, accepted(targets["alpha"]) as upstream:
            replace_token(credential, final)
            assert "rotation scheduled" in query(0, "rotate")
            server.expect(ROTATING)
            server.expect("Tunnel alpha: drain deadline reached")
            assert_closed(held)
            assert_closed(upstream)
        ready(server, {"alpha"})
        reject_old(stack, server, addresses, targets, new)
        authenticate(stack, server, addresses, targets, "alpha", final)

        with connect(alpha_port) as held, accepted(targets["alpha"]) as upstream:
            replace_token(credential, new)
            assert "rotation scheduled" in query(0, "rotate")
            server.expect(ROTATING)
            server.process.terminate()
            server.expect("Server: shutdown requested")
            query(2, "status")
            for address in addresses.values():
                refused(address)
            exchange(held, upstream, b"in-flight rotation kept draining during process shutdown")
        server.expect("Server: drain complete")
        assert server.process.wait(timeout=TIMEOUT) == 0
        assert sum(line.startswith("Tunnel alpha: Agent listener:") for line in server.output) == 2
        assert not endpoint.exists()
        print("A rotation enforced the configured drain timeout, and process shutdown suppressed a later cutover")

    assert not any(token in line for proc in processes for line in proc.output for token in tokens)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, default=Path("target/debug"))
    options = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="mfrp-rotate-", dir="/tmp") as scratch:
        directory = Path(scratch)
        make_certs(directory)
        verify(options.bin_dir.resolve(), directory)

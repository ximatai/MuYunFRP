"""Verify configured tunnel isolation with actual Server and Agent binaries."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from pathlib import Path
import secrets
import socket
import subprocess
import tempfile

from run_local_smoke import (
    Process, TIMEOUT, accepted, assert_closed, connect, exchange, make_certs,
)

TLS = 'cert = "server.pem"\nkey = "server.key"\n'


def tunnel(name, agent_port, tcp_port, credential):
    return f"""
[[tunnels]]
name = "{name}"
agent_listen = "127.0.0.1:{agent_port}"
tcp_listen = "127.0.0.1:{tcp_port}"
{credential}
"""


def reserve(stack):
    listener = stack.enter_context(socket.socket())
    listener.settimeout(TIMEOUT)
    listener.bind(("127.0.0.1", 0))
    return listener


def port(listener):
    return listener.getsockname()[1]


def ready(server, names):
    addresses = {}
    for _ in range(2 * len(names)):
        name, role, address = server.expect("Tunnel ").split(": ", 2)
        assert name in names and role in ("Agent listener", "TCP listener")
        assert (name, role) not in addresses
        addresses[name, role] = int(address.rsplit(":", 1)[1])
    return addresses


def forward(open_port, target, payload):
    with connect(open_port) as client, accepted(target) as upstream:
        exchange(client, upstream, payload)


def check_online_add(bin_dir, directory):
    config = directory / "online.toml"
    admin = directory / "online-admin"
    admin.mkdir(mode=0o700)
    endpoint = admin / "admin.sock"
    token = secrets.token_urlsafe(24)
    beta_token = secrets.token_urlsafe(24)
    (directory / "online-beta.token").write_text(beta_token)
    server_bin = bin_dir / "muyun-frp-server"
    agent_bin = bin_dir / "muyun-frp-agent"

    def query(command, name):
        result = subprocess.run(
            [server_bin, command, "--socket", endpoint, name],
            capture_output=True, text=True, timeout=TIMEOUT,
        )
        assert token not in result.stdout + result.stderr
        assert beta_token not in result.stdout + result.stderr
        return result.returncode, result.stdout + result.stderr

    def start_agent(stack, listen_port, target, credential):
        agent = Process(
            stack, [agent_bin, "--reconnect", f"127.0.0.1:{listen_port}", "localhost",
                    f"127.0.0.1:{port(target)}", "ca.pem"], directory, credential,
        )
        agent.expect("Agent authenticated")
        return agent

    with ExitStack() as stack:
        code, report = query("add", "beta")
        assert code == 2 and "Use status to check the tunnel before retrying" in report
        alpha_target, beta_target = reserve(stack), reserve(stack)
        alpha_target.listen()
        beta_target.listen()
        beta_agent_reservation, beta_tcp_reservation = reserve(stack), reserve(stack)
        beta_agent_port, beta_tcp_port = port(beta_agent_reservation), port(beta_tcp_reservation)
        initial = (TLS + 'diagnostics_socket = "online-admin/admin.sock"\nshutdown_grace_seconds = 2\n'
                   + tunnel("alpha", 0, 0, 'token_env = "MUYUN_FRP_TOKEN"'))
        beta = tunnel("beta", beta_agent_port, beta_tcp_port, 'token_file = "online-beta.token"')
        config.write_text(initial)
        server = Process(stack, [server_bin, "--config", config], directory.parent, token)
        addresses = ready(server, {"alpha"})
        beta_agent_reservation.close()
        beta_tcp_reservation.close()
        alpha_tcp = addresses["alpha", "TCP listener"]
        alpha_agent_port = addresses["alpha", "Agent listener"]
        alpha_agent = start_agent(stack, alpha_agent_port, alpha_target, token)
        server.expect("Tunnel alpha: Agent authenticated")

        with connect(alpha_tcp) as client, accepted(alpha_target) as upstream:
            assert query("preflight", "beta")[0] == 1
            config.write_text(initial + beta + beta)
            assert "duplicate tunnel name" in query("preflight", "beta")[1]
            config.write_text(initial + tunnel("beta", beta_agent_port, alpha_tcp,
                                               'token_file = "online-beta.token"'))
            assert "conflicts with tunnel alpha" in query("preflight", "beta")[1]
            config.write_text(initial + tunnel("beta", beta_agent_port, beta_tcp_port,
                                               'token_env = "MUYUN_FRP_TOKEN"'))
            assert "credential matches tunnel alpha" in query("add", "beta")[1]
            config.write_text(initial + beta)
            assert query("preflight", "beta")[0] == 0
            assert query("status", "beta")[0] == 2
            # Another owner can claim a port after preflight. Applying must
            # check both again and drop the first listener on any failure.
            with socket.create_server(("127.0.0.1", beta_tcp_port)):
                assert "bind TCP listener" in query("add", "beta")[1]
                with socket.create_server(("127.0.0.1", beta_agent_port)):
                    pass
            forward(alpha_tcp, alpha_target, b"existing tunnel accepts new flows after failed add")
            with ThreadPoolExecutor(max_workers=2) as pool:
                results = list(pool.map(lambda _: query("add", "beta"), range(2)))
            assert sorted(code for code, _ in results) == [0, 1], results
            assert any("has already been added" in report for _, report in results), results
            credential = directory / "online-beta.token"
            credential.unlink()
            assert "has already been added" in query("add", "beta")[1]
            credential.write_text(beta_token)
            assert "agent=offline" in query("status", "beta")[1]
            beta_agent = start_agent(stack, beta_agent_port, beta_target, beta_token)
            server.expect("Tunnel beta: Agent authenticated")
            assert "agent=online" in query("status", "beta")[1]
            forward(beta_tcp_port, beta_target, b"live-added tunnel forwards")
            exchange(client, upstream, b"existing stream survived all operations")

        assert query("stop", "uncatalogued")[0] == 1
        with (connect(alpha_tcp) as old_alpha, accepted(alpha_target) as target_alpha,
              connect(beta_tcp_port) as old_beta, accepted(beta_target) as target_beta):
            assert query("stop", "alpha") == (0, "alpha: draining. Use status to check the tunnel.\n")
            server.expect("Tunnel alpha: Listeners closed; draining admitted streams")
            assert "listeners=draining" in query("status", "alpha")[1]
            assert "already draining" in query("restart", "alpha")[1]
            forward(beta_tcp_port, beta_target, b"beta accepts a new flow during alpha stop")
            exchange(old_alpha, target_alpha, b"alpha completes a previously admitted flow")
            alpha_agent.expect("Agent reconnect in ")
            assert "listeners=stopped" in query("status", "alpha")[1]
            with socket.create_server(("127.0.0.1", alpha_tcp)):
                assert query("stop", "alpha")[0] == 0
                assert "bind TCP listener" in query("restart", "alpha")[1]
                with socket.create_server(("127.0.0.1", alpha_agent_port)):
                    pass
            assert query("restart", "alpha")[0] == 0
            alpha_agent.expect("Agent authenticated")
            assert "agent=online" in query("status", "alpha")[1]
            forward(alpha_tcp, alpha_target, b"alpha is back at its original address")
            exchange(old_beta, target_beta, b"beta original flow survived alpha stop and restart")

        with connect(alpha_tcp) as held, accepted(alpha_target) as upstream:
            assert query("restart", "alpha")[0] == 0
            server.expect("Tunnel alpha: drain deadline reached")
            assert_closed(held)
            assert_closed(upstream)
        alpha_agent.expect("Agent authenticated")
        forward(alpha_tcp, alpha_target, b"alpha restarted after a held connection expired")

        assert query("stop", "alpha")[0] == 0
        alpha_agent.expect("Agent reconnect in ")
        assert query("stop", "beta")[0] == 0
        beta_agent.expect("Agent reconnect in ")
        assert "listeners=stopped" in query("status", "alpha")[1]
        assert "listeners=stopped" in query("status", "beta")[1]
        assert server.process.poll() is None
        assert query("restart", "beta")[0] == 0
        beta_agent.expect("Agent authenticated")
        forward(beta_tcp_port, beta_target, b"Server still manages tunnels after the last one stops")

        assert config.read_text() == initial + beta
        server.stop()
        restarted = Process(stack, [server_bin, "--config", config], directory.parent, token)
        assert ready(restarted, {"alpha", "beta"})["beta", "TCP listener"] == beta_tcp_port
        beta_agent.expect("Agent authenticated")
        forward(beta_tcp_port, beta_target, b"file-backed entry restored after restart")
        print("Online preflight and add preserved existing connections and recovered from a late bind conflict")
        print("Individual stop and restart isolated the other tunnel and restored the original listeners")


def check_configured(bin_dir, directory):
    alpha_token, beta_token = (secrets.token_urlsafe(24) for _ in range(2))
    config = directory / "tunnels.toml"
    (directory / "beta.token").write_text(beta_token)
    server_binary = bin_dir / "muyun-frp-server"
    agent_binary = bin_dir / "muyun-frp-agent"

    def start_server(stack):
        # Launch outside the configuration directory to check relative paths.
        return Process(stack, [server_binary, "--config", config], directory.parent, alpha_token)

    def start_agent(stack, agent_port, target_port, token, reconnect=False):
        mode = ["--reconnect"] if reconnect else []
        return Process(
            stack, [agent_binary, *mode, f"127.0.0.1:{agent_port}", "localhost",
                    f"127.0.0.1:{target_port}", "ca.pem"],
            directory, token,
        )

    with ExitStack() as stack:
        alpha_target, beta_target = reserve(stack), reserve(stack)
        alpha_target_port, beta_target_port = port(alpha_target), port(beta_target)
        beta_target.listen()
        reservations = [reserve(stack) for _ in range(4)]
        alpha_agent, alpha_tcp, beta_agent, beta_tcp = map(port, reservations)
        config.write_text(
            TLS + tunnel("alpha", alpha_agent, alpha_tcp, 'token_env = "MUYUN_FRP_TOKEN"')
            + tunnel("beta", beta_agent, beta_tcp, 'token_file = "beta.token"')
        )
        for listener in reservations:
            listener.close()
        # A bound, non-listening macOS socket silently drops SYNs instead of
        # refusing them. Release the reservation to test an immediate failure.
        alpha_target.close()
        first_server = start_server(stack)
        expected = {("alpha", "Agent listener"): alpha_agent, ("alpha", "TCP listener"): alpha_tcp,
                    ("beta", "Agent listener"): beta_agent, ("beta", "TCP listener"): beta_tcp}
        assert ready(first_server, {"alpha", "beta"}) == expected

        for name, agent_port, target_port, wrong in (
            ("alpha", alpha_agent, alpha_target_port, secrets.token_urlsafe(24)),
            ("alpha", alpha_agent, alpha_target_port, beta_token),
            ("beta", beta_agent, beta_target_port, alpha_token),
        ):
            candidate = start_agent(stack, agent_port, target_port, wrong)
            candidate.expect("Agent: Agent authentication rejected")
            assert candidate.process.wait(timeout=TIMEOUT) != 0
            first_server.expect(f"Tunnel {name}: Agent connection: Agent authentication rejected")

        alpha = start_agent(stack, alpha_agent, alpha_target_port, alpha_token, reconnect=True)
        beta = start_agent(stack, beta_agent, beta_target_port, beta_token, reconnect=True)
        alpha.expect("Agent authenticated")
        beta.expect("Agent authenticated")
        assert {first_server.expect("Tunnel ") for _ in range(2)} == {
            "alpha: Agent authenticated", "beta: Agent authenticated",
        }

        with connect(alpha_tcp) as refused:
            assert_closed(refused)
        first_server.expect("Tunnel alpha: stream 1: Agent rejected target connection")
        forward(beta_tcp, beta_target, b"beta survives an alpha dial failure")
        alpha_target = stack.enter_context(socket.socket())
        alpha_target.settimeout(TIMEOUT)
        alpha_target.bind(("127.0.0.1", alpha_target_port))
        alpha_target.listen()
        # Keep both flows open before exchanging data with their respective targets.
        with (connect(alpha_tcp) as a, accepted(alpha_target) as upstream_a,
              connect(beta_tcp) as b, accepted(beta_target) as upstream_b):
            exchange(b, upstream_b, b"beta target")
            exchange(a, upstream_a, b"alpha target")
            print("Two configured tunnels forwarded distinct payloads concurrently and rejected wrong credentials")

        alpha.stop()
        first_server.expect("Tunnel alpha: Agent session ended:")
        forward(beta_tcp, beta_target, b"beta survives alpha disconnect")
        alpha = start_agent(stack, alpha_agent, alpha_target_port, alpha_token, reconnect=True)
        alpha.expect("Agent authenticated")
        first_server.expect("Tunnel alpha: Agent authenticated")
        forward(alpha_tcp, alpha_target, b"alpha Agent restored")

        first_server.stop()
        alpha.expect("Agent reconnect in ")
        beta.expect("Agent reconnect in ")
        restarted = start_server(stack)
        assert ready(restarted, {"alpha", "beta"}) == expected
        alpha.expect("Agent authenticated")
        beta.expect("Agent authenticated")
        assert {restarted.expect("Tunnel ") for _ in range(2)} == {
            "alpha: Agent authenticated", "beta: Agent authenticated",
        }
        forward(alpha_tcp, alpha_target, b"alpha survived Server restart")
        forward(beta_tcp, beta_target, b"beta survived Server restart")
        print("An isolated Agent disconnect and a full restart retained independent routing")

    with ExitStack() as stack:
        blocked, first_bind, target = (reserve(stack) for _ in range(3))
        blocked.listen()
        target.listen()
        first_port = port(first_bind)
        first_bind.close()
        config.write_text(
            TLS
            + tunnel("blocked", first_port, port(blocked), 'token_file = "beta.token"')
            + tunnel("healthy", 0, 0, 'token_env = "MUYUN_FRP_TOKEN"')
            + tunnel("collides", port(blocked), port(blocked), 'token_file = "beta.token"')
            + tunnel("duplicate", 0, 0, 'token_file = "beta.token"')
            + tunnel("duplicate", 0, 0, 'token_file = "beta.token"')
            + tunnel("shared-token", 0, 0, 'token_env = "MUYUN_FRP_TOKEN"')
            + tunnel("missing-token-file", 0, 0, 'token_file = "absent.token"')
        )
        server = start_server(stack)
        server.expect(f"Tunnel blocked: startup failed: bind TCP listener 127.0.0.1:{port(blocked)}:")
        server.expect("Tunnel collides: startup failed: Agent and TCP listeners both request")
        for _ in range(2):
            server.expect("Tunnel duplicate: startup failed: duplicate tunnel name")
        server.expect("Tunnel shared-token: startup failed: credential matches tunnel healthy")
        server.expect("Tunnel missing-token-file: startup failed: inspect token_file:")
        addresses = ready(server, {"healthy"})

        # A successful listen on the first address proves it was released while
        # the other tunnel and the external port holder were still alive.
        with socket.socket() as recovered:
            recovered.bind(("127.0.0.1", first_port))
            recovered.listen()
            agent = start_agent(stack, addresses["healthy", "Agent listener"], port(target), alpha_token)
            agent.expect("Agent authenticated")
            server.expect("Tunnel healthy: Agent authenticated")
            forward(addresses["healthy", "TCP listener"], target, b"surviving tunnel")
        print("An externally occupied TCP port released the partial bind and healthy forwarding continued")

    with ExitStack() as stack:
        first, second = reserve(stack), reserve(stack)
        first_port, second_port = port(first), port(second)
        first.close()
        second.close()
        config.write_text(
            TLS + tunnel("owner", first_port, second_port, 'token_env = "MUYUN_FRP_TOKEN"')
            + tunnel("conflict", second_port, 0, 'token_file = "beta.token"')
        )
        server = start_server(stack)
        server.expect(
            f"Tunnel conflict: startup failed: Agent listener 127.0.0.1:{second_port} conflicts with tunnel owner"
        )
        assert ready(server, {"owner"}) == {
            ("owner", "Agent listener"): first_port, ("owner", "TCP listener"): second_port,
        }
        print("Configuration order resolved a cross-role listener conflict")

    healthy = tunnel("healthy", 0, 0, 'token_env = "MUYUN_FRP_TOKEN"')
    for body, diagnostic in (
        (healthy + f'inline_token = "{beta_token}" invalid\n', "invalid Server TOML"),
        (healthy + tunnel("inline", 0, 0, f'token = "{beta_token}"'), "invalid Server TOML"),
        (healthy + tunnel("bad name", 0, 0, 'token_file = "beta.token"'), "tunnel name must be"),
        (tunnel("no-token", 0, 0, ""), "no configured tunnel started"),
    ):
        with ExitStack() as stack:
            config.write_text(TLS + body)
            server = start_server(stack)
            server.expect(f"Server: {diagnostic}")
            assert server.process.wait(timeout=TIMEOUT) != 0
            assert not any("listener: " in line for line in server.output)
            assert not any(token in line for line in server.output for token in (alpha_token, beta_token))
    print("Rejected malformed configuration and an empty startup without logging credential values")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, default=Path("target/debug"))
    options = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="muyunfrp-multi-tunnel-") as scratch:
        directory = Path(scratch) / "config"
        directory.mkdir(mode=0o700)
        make_certs(directory)
        check_configured(options.bin_dir.resolve(), directory)
    with tempfile.TemporaryDirectory(prefix="mfrp-add-", dir="/tmp") as scratch:
        directory = Path(scratch)
        make_certs(directory)
        check_online_add(options.bin_dir.resolve(), directory)

"""Verify configured tunnel isolation with actual Server and Agent binaries."""

import argparse
from contextlib import ExitStack
from pathlib import Path
import secrets
import socket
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

"""Verify live diagnostics through the built Server and Agent on loopback."""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import os
from pathlib import Path
from queue import Queue
import secrets
import shutil
import socket
import subprocess
import tempfile
from threading import Thread

from run_local_smoke import Process, TIMEOUT, accepted, assert_closed, make_certs
from run_multi_tunnel import forward, port, ready, reserve, tunnel, TLS


class Target(BaseHTTPRequestHandler):
    def do_GET(self):
        self.server.requests.put(self.path)
        if self.path == "/oversized":
            self.wfile.write(b"HTTP/1.0 200 " + b"x" * 1024 + b"\r\n")
            return
        code = {"/health": 204, "/redirect": 302}.get(self.path, 500)
        if self.path == "/vhost-health":
            code = 204 if self.headers.get("Host") == "app.example.test:8443" else 404
        self.send_response(code, self.server.synthetic_secret)
        if code == 302:
            self.send_header("Location", "/health")
        self.end_headers()

    def log_message(self, *_args):
        pass


def check_diagnostics(bin_dir, directory):
    config = directory / "tunnels.toml"
    admin = directory / "admin"
    admin.mkdir(mode=0o700)
    endpoint = admin / "live.sock"
    secrets_to_check = tuple(secrets.token_urlsafe(24) for _ in range(4))
    token, beta_token, blocked_token, target_secret = secrets_to_check
    (directory / "beta.token").write_text(beta_token)
    server_binary = bin_dir / "muyun-frp-server"
    agent_binary = bin_dir / "muyun-frp-agent"
    env = dict(os.environ)
    env.pop("MUYUN_FRP_TOKEN", None)

    def query(code, verb, *args):
        result = subprocess.run(
            [server_binary, verb, "--socket", endpoint, *args],
            cwd=directory.parent, env=env, capture_output=True, text=True, timeout=8,
        )
        report = result.stdout + result.stderr
        assert result.returncode == code, (args, result.returncode, report)
        assert all(secret not in report for secret in secrets_to_check)
        return report

    def start_server(stack):
        return Process(stack, [server_binary, "--config", config], directory.parent, token)

    def start_agent(stack, agent_port, target_port, credential):
        return Process(
            stack, [agent_binary, f"127.0.0.1:{agent_port}", "localhost",
                    f"127.0.0.1:{target_port}", "ca.pem"],
            directory, credential,
        )

    def save_config(body, socket="admin/live.sock"):
        setting = f'diagnostics_socket = "{socket}"\n' if socket else ""
        config.write_text(TLS + setting + body)

    assert "verify the Server is running" in query(2, "status")
    with ExitStack() as stack:
        blocked, beta_target, alpha_reservation = (reserve(stack) for _ in range(3))
        blocked.listen()
        beta_target.listen()
        alpha_target_port = port(alpha_reservation)
        alpha_reservation.close()
        (directory / "blocked.token").write_text(blocked_token)
        body = (
            tunnel("blocked", 0, port(blocked), 'token_file = "blocked.token"')
            + tunnel("alpha", 0, 0, 'token_env = "MUYUN_FRP_TOKEN"')
            + tunnel("beta", 0, 0, 'token_file = "beta.token"')
        )
        save_config(body)
        server = start_server(stack)
        server.expect("Tunnel blocked: startup failed: bind TCP listener")
        addresses = ready(server, {"alpha", "beta"})
        alpha_agent = addresses["alpha", "Agent listener"]
        alpha_tcp = addresses["alpha", "TCP listener"]
        beta_agent = addresses["beta", "Agent listener"]
        beta_tcp = addresses["beta", "TCP listener"]

        report = query(0, "status")
        assert f"alpha: listeners=ready agent_listen=127.0.0.1:{alpha_agent} tcp_listen=127.0.0.1:{alpha_tcp} agent=offline" in report
        assert f"beta: listeners=ready agent_listen=127.0.0.1:{beta_agent} tcp_listen=127.0.0.1:{beta_tcp} agent=offline" in report
        assert "blocked: listeners=failed agent=offline reason=bind TCP listener" in report
        assert "last_change=startup_failed" in query(0, "status", "blocked")
        assert "Entry: startup failed" in query(1, "check", "blocked", "--http-path", "/health")
        assert "Unknown tunnel" in query(2, "status", "missing")
        assert "Unknown tunnel" in query(2, "check", "missing")

        beta = start_agent(stack, beta_agent, port(beta_target), beta_token)
        beta.expect("Agent authenticated")
        server.expect("Tunnel beta: Agent authenticated")
        report = query(1, "check", "alpha", "--http-path", "/health")
        assert "Entry: listening" in report and "Agent: offline" in report and "Target: unverified" in report
        wrong = start_agent(stack, alpha_agent, alpha_target_port, beta_token)
        wrong.expect("Agent: Agent authentication rejected")
        server.expect("Tunnel alpha: Agent connection: Agent authentication rejected")
        assert "agent=offline last_change=listening" in query(0, "status", "alpha")
        forward(beta_tcp, beta_target, b"beta survives alpha with no Agent")

        alpha = start_agent(stack, alpha_agent, alpha_target_port, token)
        alpha.expect("Agent authenticated")
        server.expect("Tunnel alpha: Agent authenticated")
        assert "agent=online last_change=authenticated" in query(0, "status", "alpha")
        assert "Target: unverified" in query(3, "check", "alpha")
        report = query(1, "check", "alpha", "--http-path", "/health")
        assert "Agent: authenticated" in report and "Target: probe failed" in report
        server.expect("Tunnel alpha: stream 1: Agent rejected target connection")
        forward(beta_tcp, beta_target, b"beta survives alpha dial failure")

        with (socket.create_server(("127.0.0.1", alpha_target_port)) as stalled_target,
              ThreadPoolExecutor(max_workers=1) as executor):
            stalled_target.settimeout(TIMEOUT)
            pending = executor.submit(query, 1, "check", "alpha", "--http-path", "/stall")
            with accepted(stalled_target) as upstream:
                with upstream.makefile("rb") as request:
                    assert request.readline() == b"GET /stall HTTP/1.0\r\n"
                    while (line := request.readline()) != b"\r\n":
                        assert line, "probe closed before sending complete headers"
                forward(beta_tcp, beta_target, b"beta forwards while alpha probe is waiting")
                assert "Target: probe failed (timed out)" in pending.result(timeout=TIMEOUT)
                assert_closed(upstream)
                # The target never closes its write half. EOF alone could be a
                # forwarded FIN. The Server's relay error also proves it reset
                # the stream whose Agent socket just closed.
                server.expect("Tunnel alpha: stream 2: TCP relay: ")
                forward(alpha_tcp, stalled_target, b"alpha forwards after probe teardown")

        target = stack.enter_context(ThreadingHTTPServer(("127.0.0.1", alpha_target_port), Target))
        target.requests = Queue()
        target.synthetic_secret = target_secret
        worker = Thread(target=target.serve_forever, daemon=True)
        worker.start()
        stack.callback(worker.join, TIMEOUT)
        stack.callback(target.shutdown)
        for _ in range(3):
            assert "agent=online" in query(0, "status", "alpha")
            assert "Target: unverified" in query(3, "check", "alpha")
        assert target.requests.empty()
        for invalid in ("https://127.0.0.1/health", "//127.0.0.1/health", "/bad\r\nHeader: x", "/" + "x" * 1024):
            assert "invalid tunnel name or HTTP path" in query(2, "check", "alpha", "--http-path", invalid)
        assert target.requests.empty()
        assert "Target: HTTP 204 through tunnel" in query(0, "check", "alpha", "--http-path", "/health")
        assert target.requests.get(timeout=TIMEOUT) == "/health"
        assert "Target: probe failed (HTTP 302)" in query(1, "check", "alpha", "--http-path", "/redirect")
        assert target.requests.get(timeout=TIMEOUT) == "/redirect"
        assert target.requests.empty()
        report = query(1, "check", "alpha", "--http-path", "/oversized")
        assert "invalid or oversized HTTP status line" in report
        assert target.requests.get(timeout=TIMEOUT) == "/oversized"

        for invalid in (
            "", "https://app.example.test", "app.example.test/path",
            "other@app.example.test", "app.example.test\r\nX-Extra: x",
            "app.example.test:65536", "[::1]x", "a" * 64 + ".test",
        ):
            assert "invalid HTTP Host" in query(
                2, "check", "alpha", "--http-path", "/vhost-health", "--http-host", invalid
            )
        query(2, "check", "alpha", "--http-host", "app.example.test")
        with socket.socket(socket.AF_UNIX) as direct:
            direct.settimeout(TIMEOUT)
            direct.connect(str(endpoint))
            direct.sendall(b"check alpha /vhost-health host\rinvalid\n")
            assert direct.recv(1) == b"\x02"
        assert target.requests.empty()
        assert "Target: probe failed (HTTP 404)" in query(
            1, "check", "alpha", "--http-path", "/vhost-health"
        )
        assert target.requests.get(timeout=TIMEOUT) == "/vhost-health"
        assert "Target: HTTP 204 through tunnel" in query(
            0, "check", "alpha", "--http-host", "app.example.test:8443", "--http-path", "/vhost-health"
        )
        assert target.requests.get(timeout=TIMEOUT) == "/vhost-health"
        assert target.requests.empty()

        # A second launch must preserve the first Server's live socket.
        original = endpoint.stat()
        contender = start_server(stack)
        contender.expect("Server: bind diagnostics socket")
        assert contender.process.wait(timeout=TIMEOUT) == 1
        assert endpoint.stat().st_ino == original.st_ino
        assert "agent=online" in query(0, "status", "alpha")

        alpha.stop()
        server.expect("Tunnel alpha: Agent session ended:")
        assert "agent=offline last_change=disconnected" in query(0, "status", "alpha")
        alpha = start_agent(stack, alpha_agent, alpha_target_port, token)
        alpha.expect("Agent authenticated")
        server.expect("Tunnel alpha: Agent authenticated")
        assert "Target: HTTP 204 through tunnel" in query(0, "check", "alpha", "--http-path", "/health")
        forward(beta_tcp, beta_target, b"beta survives alpha reconnect and repeated diagnostics")
        def verify_restart():
            restarted = start_server(stack)
            restarted.expect("Tunnel blocked: startup failed: bind TCP listener")
            current = ready(restarted, {"alpha", "beta"})
            for name, target_port, credential in (
                ("alpha", alpha_target_port, token), ("beta", port(beta_target), beta_token)
            ):
                start_agent(stack, current[name, "Agent listener"], target_port, credential)
                restarted.expect(f"Tunnel {name}: Agent authenticated")
                assert "agent=online" in query(0, "status", name)
            assert "Target: HTTP 204 through tunnel" in query(0, "check", "alpha", "--http-path", "/health")
            forward(current["beta", "TCP listener"], beta_target, b"beta forwards after restart")
            return restarted

        server.stop()
        assert server.process.returncode == 0 and not endpoint.exists()
        assert "verify the Server is running" in query(2, "status")
        server = verify_restart()

        # Model a service manager's exclusive RuntimeDirectory lifecycle.
        # SIGKILL bypasses application cleanup. Recreate only the dedicated
        # runtime directory after the supervised process exits.
        server.process.kill()
        assert server.process.wait(timeout=TIMEOUT) < 0
        assert endpoint.is_socket()
        assert "verify the Server is running" in query(2, "status")
        contender = start_server(stack)
        contender.expect("Server: bind diagnostics socket")
        assert contender.process.wait(timeout=TIMEOUT) == 1
        assert endpoint.is_socket()
        shutil.rmtree(admin)
        admin.mkdir(mode=0o700)
        server = verify_restart()

        # A different live socket at the same pathname must survive cleanup.
        endpoint.rename(admin / "original.sock")
        with socket.socket(socket.AF_UNIX) as replacement:
            replacement.bind(str(endpoint))
            replacement.listen()
            replacement_stat = endpoint.stat()
            server.stop()
            assert server.process.returncode == 0
            assert endpoint.stat().st_ino == replacement_stat.st_ino
            with socket.socket(socket.AF_UNIX) as client:
                client.connect(str(endpoint))
        (admin / "original.sock").unlink()
        endpoint.unlink()

    healthy = tunnel("alpha", 0, 0, 'token_env = "MUYUN_FRP_TOKEN"')
    with ExitStack() as stack:
        save_config(healthy)
        endpoint.write_text("preserve existing file")
        server = start_server(stack)
        server.expect("Server: bind diagnostics socket")
        assert server.process.wait(timeout=TIMEOUT) == 1
        assert endpoint.read_text() == "preserve existing file"
        endpoint.unlink()

        admin.chmod(0o755)
        server = start_server(stack)
        server.expect("Server: diagnostics socket requires an owner-only directory")
        assert server.process.wait(timeout=TIMEOUT) == 1
        assert not endpoint.exists()
        admin.chmod(0o700)

        save_config(healthy)
        server = start_server(stack)
        ready(server, {"alpha"})
        assert "listeners=ready" in query(0, "status", "alpha")
        server.stop()
        assert server.process.returncode == 0 and not endpoint.exists()

        save_config(healthy, socket=None)
        server = start_server(stack)
        ready(server, {"alpha"})
        assert "verify the Server is running" in query(2, "status")

    print("Live diagnostics distinguished bind failure, offline Agent, failed target, and healthy HTTP")
    print("The same path returned 404 with the default Host and 204 with the business Host")
    print("A timed-out probe released its target connection with the target write half held open")
    print("Both tunnels forwarded during or after the probe, and disabled or stopped queries failed safely")
    print("Both tunnels recovered after SIGTERM and after SIGKILL with a recreated private runtime directory")
    print("An existing file, a live socket at startup, and a live replacement at shutdown were preserved")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, default=Path("target/debug"))
    options = parser.parse_args()
    # Unix socket path limits include the path to this scratch directory.
    with tempfile.TemporaryDirectory(prefix="mfd-", dir="/tmp") as scratch:
        directory = Path(scratch)
        make_certs(directory)
        check_diagnostics(options.bin_dir.resolve(), directory)

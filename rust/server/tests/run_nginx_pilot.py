"""Verify the pilot configuration using isolated loopback Rust and Nginx processes."""

import argparse
from contextlib import ExitStack
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import secrets
import socket
import subprocess
import tempfile
from threading import Thread
from time import monotonic, sleep

from run_local_smoke import Process, TIMEOUT, make_certs, openssl

EXAMPLE = Path(__file__).resolve().parents[2] / "docs" / "nginx-pilot.conf"


def issue_cert(directory, name, domain, issuer):
    openssl(
        directory, "req", "-new", "-newkey", "rsa:2048", "-nodes", "-subj", f"/CN={domain}",
        "-keyout", f"{name}.key", "-out", f"{name}.csr",
    )
    extensions = directory / f"{name}.ext"
    extensions.write_text(
        f"subjectAltName=DNS:{domain}\nextendedKeyUsage=serverAuth\n"
        "basicConstraints=critical,CA:FALSE\n"
    )
    openssl(
        directory, "x509", "-req", "-in", f"{name}.csr", "-CA", f"{issuer}.pem",
        "-CAkey", f"{issuer}.key", "-CAcreateserial", "-days", "2",
        "-extfile", extensions, "-out", f"{name}.pem",
    )


def unused_port():
    with socket.socket() as reservation:
        reservation.bind(("127.0.0.1", 0))
        return reservation.getsockname()[1]


class Echo(BaseHTTPRequestHandler):
    def do_POST(self):
        payload = self.rfile.read(int(self.headers["Content-Length"]))
        self.send_response(200)
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, *_):
        pass


def run(bin_dir, directory, nginx_bin):
    token = secrets.token_urlsafe(24)
    make_certs(directory)
    issue_cert(directory, "backend", "rust-agent.internal", "untrusted")
    issue_cert(directory, "app", "app.example.test", "ca")

    with ExitStack() as stack:
        def start_server():
            server = Process(
                stack, [bin_dir / "muyun-frp-server", agent_address, business_address,
                        "backend.pem", "backend.key"],
                directory, token,
            )
            return server, server.expect("Agent listener: "), server.expect("TCP listener: ")

        agent_address = business_address = "127.0.0.1:0"
        server, agent_address, business_address = start_server()
        edge_port = unused_port()
        # Darwin can keep a connect pending on a bound, non-listening port.
        target_port = unused_port()

        example = EXAMPLE.read_text()
        for old, new in {
            "listen 443 ssl": f"listen 127.0.0.1:{edge_port} ssl",
            "agent.example.test": "localhost",
            "127.0.0.1:18080": agent_address,
            "127.0.0.1:18081": business_address,
            "/etc/nginx/muyun-pilot/agent-fullchain.pem": str(directory / "server.pem"),
            "/etc/nginx/muyun-pilot/agent-key.pem": str(directory / "server.key"),
            "/etc/nginx/muyun-pilot/app-fullchain.pem": str(directory / "app.pem"),
            "/etc/nginx/muyun-pilot/app-key.pem": str(directory / "app.key"),
            "/etc/nginx/muyun-pilot/rust-server-ca.pem": str(directory / "untrusted.pem"),
        }.items():
            example = example.replace(old, new)

        def start_nginx(config):
            (directory / "pilot.conf").write_text(
                'error_log stderr notice;\npid nginx.pid;\nevents {}\nhttp {\n'
                "log_format pilot '$http_host $ssl_server_name $status "
                "$remote_addr $upstream_addr $upstream_status';\n"
                "access_log access.log pilot;\n"
                "client_body_temp_path client_body;\nproxy_temp_path proxy;\n"
                "fastcgi_temp_path fastcgi;\nuwsgi_temp_path uwsgi;\nscgi_temp_path scgi;\n"
                + config + "\n}\n"
            )
            command = [nginx_bin, "-p", str(directory), "-c", str(directory / "pilot.conf")]
            subprocess.run([*command, "-t"], check=True, capture_output=True, timeout=TIMEOUT)
            nginx = Process(stack, [*command, "-g", "daemon off;"], directory, token)
            deadline = monotonic() + TIMEOUT
            while True:
                try:
                    with socket.create_connection(("127.0.0.1", edge_port), TIMEOUT):
                        break
                except ConnectionRefusedError:
                    if nginx.process.poll() is not None or monotonic() >= deadline:
                        raise AssertionError(nginx.output)
                    sleep(0.05)
            # Test the vhost over verified TLS. With no Agent the business path is down.
            status, _ = request()
            assert status == b"502", (status, nginx.output)
            return nginx

        def request(payload=b"probe"):
            host = "app.example.test"
            status = subprocess.run(
                ["curl", "--silent", "--show-error", "--noproxy", "*",
                 "--max-time", str(TIMEOUT), "--cacert", "ca.pem",
                 "--resolve", f"{host}:{edge_port}:127.0.0.1",
                 "--output", "response", "--write-out", "%{http_code}",
                 "--data-binary", "@-", f"https://{host}:{edge_port}/"],
                cwd=directory, check=True, capture_output=True, input=payload, timeout=15,
            ).stdout
            return status, (directory / "response").read_bytes()

        def start_agent(*flags, ca="ca.pem", password=token):
            return Process(
                stack, [bin_dir / "muyun-frp-agent", *flags, "--wss", f"localhost:{edge_port}",
                        f"127.0.0.1:{target_port}", ca],
                directory, password,
            )

        # The shipped policy denies upgrades until an Agent source is configured.
        nginx = start_nginx(example)
        rejected = start_agent("--reconnect")
        rejected.expect("Agent: WebSocket handshake: HTTP error: 403")
        assert rejected.process.wait(timeout=TIMEOUT) != 0
        nginx.stop()

        # A claimed source in a client header cannot match an active source rule.
        nginx = start_nginx(example.replace("# allow 192.0.2.10;", "allow 192.0.2.10;"))
        status = subprocess.run(
            ["curl", "--silent", "--show-error", "--noproxy", "*",
             "--max-time", str(TIMEOUT), "--cacert", "ca.pem",
             "--resolve", f"localhost:{edge_port}:127.0.0.1",
             "--header", "Connection: Upgrade", "--header", "Upgrade: websocket",
             "--header", "Sec-WebSocket-Version: 13",
             "--header", "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==",
             "--header", "X-Forwarded-For: 192.0.2.10",
             "--output", "response", "--write-out", "%{http_code}",
             f"https://localhost:{edge_port}/"],
            cwd=directory, check=True, capture_output=True, timeout=15,
        ).stdout
        assert status == b"403", (status, nginx.output)
        nginx.stop()
        access = (directory / "access.log").read_text().splitlines()
        denied = [line for line in access if line.startswith(f"localhost:{edge_port} localhost 403 ")]
        assert denied == [f"localhost:{edge_port} localhost 403 127.0.0.1 - -"] * 2, access
        print("Verified default denial and forged source rejection, without upstream attempts")

        example = example.replace("# allow 192.0.2.10;", "allow 127.0.0.1;")
        for config, stage, upstream_error in (
            (example.replace("proxy_ssl_name rust-agent.internal", "proxy_ssl_name wrong.internal"),
             "Agent: WebSocket handshake: HTTP error: 502", "certificate does not match"),
            (example.replace("untrusted.pem;", "ca.pem;"),
             "Agent: WebSocket handshake: HTTP error: 502", "certificate verify error"),
            (example.replace("server.pem;", "app.pem;").replace("server.key;", "app.key;"),
             "Agent: verify Server TLS:", None),
        ):
            nginx = start_nginx(config)
            rejected = start_agent()
            rejected.expect(stage)
            assert rejected.process.wait(timeout=TIMEOUT) != 0
            nginx.stop()
            if upstream_error:
                assert any(upstream_error in line for line in nginx.output), nginx.output

        nginx = start_nginx(example)
        rejected = start_agent("--reconnect", ca="untrusted.pem")
        rejected.expect("Agent: verify Server TLS:")
        assert rejected.process.wait(timeout=TIMEOUT) != 0
        rejected = start_agent("--reconnect", password=token + "-wrong")
        rejected.expect("Agent: Agent authentication rejected")
        assert rejected.process.wait(timeout=TIMEOUT) != 0
        print("Verified both TLS hops reject wrong names and trust roots, and token rejection is final")

        primary = start_agent("--reconnect")
        primary.expect("Agent authenticated")
        server.expect("Agent authenticated")

        status, _ = request()
        assert status == b"502"
        primary.expect("stream 1: target dial:")
        server.expect("stream 1: Agent rejected target connection")

        target = stack.enter_context(ThreadingHTTPServer(("127.0.0.1", target_port), Echo))
        target_thread = Thread(target=target.serve_forever, daemon=True)
        target_thread.start()
        stack.callback(target.shutdown)
        payload = bytes(range(256)) * 128
        assert request(payload) == (b"200", payload)
        print("Verified target failure evidence and complete HTTPS request/response")

        server.stop()
        primary.expect("Agent reconnect in")
        primary.expect("Agent reconnect in", timeout=TIMEOUT)
        assert any("WebSocket handshake: HTTP error: 502" in line for line in primary.output)
        server, _, _ = start_server()
        primary.expect("Agent authenticated", timeout=10)
        server.expect("Agent authenticated")
        assert request(payload) == (b"200", payload)
        primary.stop()
        nginx.stop()
        access = (directory / "access.log").read_text().splitlines()
        assert f"localhost:{edge_port} localhost 101 127.0.0.1 {agent_address} 101" in access, access
        assert (
            f"app.example.test:{edge_port} app.example.test 200 127.0.0.1 {business_address} 200"
            in access
        ), access
        print("Verified WebSocket Host, TLS SNI, 101 upgrade, and reconnection through Nginx 502")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, default=Path("target/debug"))
    parser.add_argument("--nginx", default="nginx")
    options = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="muyunfrp-nginx-pilot-") as scratch:
        run(options.bin_dir.resolve(), Path(scratch), options.nginx)

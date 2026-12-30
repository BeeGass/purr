"""Self-contained unit tests for the zero-dependency ``purr_client`` Python SDK."""

from __future__ import annotations

from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import socket
import socketserver
import sys
import tempfile
import threading
import unittest
import urllib.parse

_SDK_DIR = str(Path(__file__).resolve().parent)
if _SDK_DIR not in sys.path:
    sys.path.insert(0, _SDK_DIR)

from purr_client import (
    ClusterPing,
    JobSubmitSpec,
    PurrClient,
    PurrClientError,
)

__all__ = ["TestPurrClient"]


@dataclass
class _MockState:
    """Recorded request state shared between test cases and mock HTTP servers."""

    last_headers: dict[str, str] = field(default_factory=dict)
    last_query: dict[str, list[str]] = field(default_factory=dict)
    last_body: dict[str, object] = field(default_factory=dict)
    cancelled: list[str] = field(default_factory=list)
    next_job_id: int = 101


def _make_handler(state: _MockState) -> type[BaseHTTPRequestHandler]:
    """Create a mock ``purr rest`` HTTP handler bound to ``state``."""

    class _MockHandler(BaseHTTPRequestHandler):
        """Minimal mock HTTP handler implementing Slurm REST v0.0.41 routes."""

        def address_string(self) -> str:
            """Return a safe peer label for both TCP and ``AF_UNIX`` sockets."""
            if isinstance(self.client_address, tuple) and self.client_address:
                return str(self.client_address[0])
            return "unix"

        def log_message(self, format: str, *args: object) -> None:
            """Suppress HTTP request logging during unit tests."""
            _ = (format, args)

        def _send_json(self, status: int, body: dict[str, object]) -> None:
            """Encode and write a JSON HTTP response with Content-Length."""
            encoded = json.dumps(body).encode("utf-8")
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(encoded)))
            self.end_headers()
            self.wfile.write(encoded)

        def _record_request(self) -> urllib.parse.SplitResult:
            """Capture incoming headers and query parameters for assertions."""
            parsed = urllib.parse.urlsplit(self.path)
            state.last_headers = {k.lower(): v for k, v in self.headers.items()}
            state.last_query = urllib.parse.parse_qs(parsed.query)
            return parsed

        def _handle_get(self) -> None:
            """Serve mock GET endpoints for ping, jobs, nodes, and partitions."""
            parsed = self._record_request()
            if parsed.path == "/slurm/v0.0.41/ping":
                self._send_json(
                    200,
                    {
                        "pings": [
                            {
                                "hostname": "head0",
                                "pinged": "UP",
                                "responding": True,
                                "latency": 42,
                                "mode": "primary",
                                "primary": True,
                            }
                        ]
                    },
                )
            elif parsed.path == "/slurm/v0.0.41/jobs":
                self._send_json(
                    200,
                    {
                        "jobs": [
                            {
                                "job_id": 100,
                                "name": "train",
                                "user_name": "alice",
                                "partition": "gpu",
                                "job_state": ["RUNNING"],
                                "state_reason": "None",
                                "nodes": "n0",
                                "cpus": {"set": True, "infinite": False, "number": 8},
                                "account": "ml",
                                "wckey": "llm-pretrain",
                            }
                        ]
                    },
                )
            elif parsed.path == "/slurm/v0.0.41/job/100":
                self._send_json(
                    200,
                    {
                        "jobs": [
                            {
                                "job_id": 100,
                                "name": "train",
                                "user_name": "alice",
                                "partition": "gpu",
                                "job_state": ["RUNNING"],
                                "state_reason": "None",
                                "nodes": "n0",
                                "cpus": 8,
                                "account": "ml",
                                "wckey": "llm-pretrain",
                            }
                        ]
                    },
                )
            elif parsed.path == "/slurm/v0.0.41/job/999":
                self._send_json(
                    404,
                    {
                        "errors": [
                            {
                                "error": "Invalid job id specified",
                                "description": "there is no job 999",
                                "source": "slurm_load_jobs",
                            }
                        ]
                    },
                )
            elif parsed.path == "/slurm/v0.0.41/nodes":
                self._send_json(
                    200,
                    {
                        "nodes": [
                            {
                                "name": "n0",
                                "hostname": "n0.cluster",
                                "address": "10.0.0.1",
                                "state": ["IDLE"],
                                "cpus": 16,
                                "alloc_cpus": 0,
                                "real_memory": 65536,
                                "alloc_memory": 0,
                                "partitions": ["gpu"],
                                "reason": "",
                            }
                        ]
                    },
                )
            elif parsed.path == "/slurm/v0.0.41/partitions":
                self._send_json(
                    200,
                    {
                        "partitions": [
                            {
                                "name": "gpu",
                                "partition": {"state": ["UP"]},
                                "nodes": {"configured": "n0", "total": 1},
                                "cpus": {"total": 16},
                            }
                        ]
                    },
                )
            else:
                self._send_json(
                    404,
                    {
                        "errors": [
                            {
                                "error": "Not Found",
                                "description": f"unknown route {parsed.path}",
                                "source": "http",
                            }
                        ]
                    },
                )

        def _handle_post(self) -> None:
            """Serve mock POST ``job/submit`` endpoint."""
            parsed = self._record_request()
            raw_len = self.headers.get("Content-Length", "0")
            try:
                length = int(raw_len)
            except ValueError:
                self._send_json(400, {"errors": [{"error": "Bad Request", "description": "bad length", "source": "http"}]})
                return
            payload = self.rfile.read(length)
            try:
                decoded = json.loads(payload.decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError):
                self._send_json(400, {"errors": [{"error": "Bad Request", "description": "bad json", "source": "http"}]})
                return
            if not isinstance(decoded, dict):
                self._send_json(400, {"errors": [{"error": "Bad Request", "description": "expected object", "source": "http"}]})
                return
            state.last_body = decoded
            if parsed.path == "/slurm/v0.0.41/job/submit":
                if state.last_headers.get("x-slurm-user-token") == "invalid-token":
                    self._send_json(
                        401,
                        {
                            "errors": [
                                {
                                    "error": "Protocol authentication error",
                                    "description": "Authentication failure",
                                    "source": "auth",
                                }
                            ]
                        },
                    )
                    return
                assigned = state.next_job_id
                state.next_job_id += 1
                self._send_json(
                    200,
                    {"job_id": assigned, "step_id": "batch", "job_submit_user_msg": ""},
                )
            else:
                self._send_json(404, {"errors": [{"error": "Not Found", "description": parsed.path, "source": "http"}]})

        def _handle_delete(self) -> None:
            """Serve mock DELETE ``job/{id}`` cancellation endpoint."""
            parsed = self._record_request()
            prefix = "/slurm/v0.0.41/job/"
            if parsed.path.startswith(prefix):
                job_id = parsed.path[len(prefix):]
                state.cancelled.append(job_id)
                self._send_json(200, {"status": []})
            else:
                self._send_json(404, {"errors": [{"error": "Not Found", "description": parsed.path, "source": "http"}]})

    setattr(_MockHandler, "do_GET", _MockHandler._handle_get)
    setattr(_MockHandler, "do_POST", _MockHandler._handle_post)
    setattr(_MockHandler, "do_DELETE", _MockHandler._handle_delete)
    return _MockHandler


HAS_UNIX_STREAM_SERVER = hasattr(socketserver, "UnixStreamServer") and hasattr(
    socket, "AF_UNIX"
)

if HAS_UNIX_STREAM_SERVER:

    class _UnixHTTPServer(socketserver.UnixStreamServer):
        """Unix-socket HTTP server honoring short-lived unit test shutdowns."""

        allow_reuse_address = True


class TestPurrClient(unittest.TestCase):
    """End-to-end tests for ``PurrClient`` against TCP and (on Unix) Unix socket servers."""

    def setUp(self) -> None:
        """Start ephemeral TCP and (when supported) Unix-socket mock ``purr rest`` servers."""
        self._state = _MockState()
        handler = _make_handler(self._state)
        self._tcp_server = ThreadingHTTPServer(("127.0.0.1", 0), handler)
        port = self._tcp_server.server_address[1]
        self._tcp_url = f"http://127.0.0.1:{port}"
        self._tcp_thread = threading.Thread(target=self._tcp_server.serve_forever, daemon=True)
        self._tcp_thread.start()

        self._tempdir = tempfile.TemporaryDirectory()
        self._unix_path = str(Path(self._tempdir.name) / "r.sock")
        self._unix_server: socketserver.BaseServer | None = None
        self._unix_thread: threading.Thread | None = None
        if HAS_UNIX_STREAM_SERVER:
            self._unix_server = _UnixHTTPServer(self._unix_path, handler)
            self._unix_thread = threading.Thread(
                target=self._unix_server.serve_forever, daemon=True
            )
            self._unix_thread.start()

    def tearDown(self) -> None:
        """Shut down ephemeral mock servers and remove temporary socket files."""
        self._tcp_server.shutdown()
        self._tcp_server.server_close()
        self._tcp_thread.join(timeout=5.0)
        if self._unix_server is not None and self._unix_thread is not None:
            self._unix_server.shutdown()
            self._unix_server.server_close()
            self._unix_thread.join(timeout=5.0)
        self._tempdir.cleanup()

    def test_ping_tcp_and_unix_socket(self) -> None:
        """Verify ping decodes responses over TCP HTTP and (on Unix) Unix domain sockets."""
        expected = [
            ClusterPing(
                hostname="head0",
                pinged="UP",
                responding=True,
                latency_us=42,
                mode="primary",
                primary=True,
            )
        ]
        with PurrClient(self._tcp_url, timeout=5.0) as tcp_client:
            self.assertEqual(tcp_client.ping(), expected)
        if HAS_UNIX_STREAM_SERVER:
            with PurrClient(unix_socket=self._unix_path, timeout=5.0) as unix_client:
                self.assertEqual(unix_client.ping(), expected)
            with PurrClient(f"unix://{self._unix_path}", timeout=5.0) as url_unix_client:
                self.assertEqual(url_unix_client.ping(), expected)
        elif not hasattr(socket, "AF_UNIX"):
            with PurrClient(unix_socket=self._unix_path, timeout=5.0) as unix_client:
                with self.assertRaises(PurrClientError):
                    unix_client.ping()

    def test_list_and_get_jobs_nodes_and_partitions(self) -> None:
        """Verify job, node, and partition listings parse plain and wrapped Slurm integers."""
        with PurrClient(self._tcp_url, timeout=5.0) as client:
            jobs = client.list_jobs()
            self.assertEqual(len(jobs), 1)
            self.assertEqual(jobs[0].job_id, 100)
            self.assertEqual(jobs[0].cpus, 8)
            self.assertEqual(jobs[0].states, ("RUNNING",))
            self.assertEqual(jobs[0].wckey, "llm-pretrain")

            single = client.get_job(100)
            self.assertEqual(single.cpus, 8)

            nodes = client.list_nodes()
            self.assertEqual(len(nodes), 1)
            self.assertEqual(nodes[0].name, "n0")
            self.assertEqual(nodes[0].real_memory_mb, 65536)
            self.assertEqual(nodes[0].partitions, ("gpu",))

            parts = client.list_partitions()
            self.assertEqual(len(parts), 1)
            self.assertEqual(parts[0].name, "gpu")
            self.assertEqual(parts[0].states, ("UP",))
            self.assertEqual(parts[0].total_cpus, 16)

    def test_submit_cancel_and_jwt_header_propagation(self) -> None:
        """Verify job submission, cancellation query params, JWT headers, and repr redaction."""
        secret = "eyJhbGciOiJIUzI1NiJ9.unit.sig"
        with PurrClient(
            self._tcp_url,
            jwt_token=secret,
            user_name="alice",
            timeout=5.0,
        ) as client:
            self.assertNotIn(secret, repr(client))
            spec = JobSubmitSpec(
                name="eval-job",
                script="#!/bin/sh\necho ok\n",
                current_working_directory="/tmp",
                partition="gpu",
                wckey="llm-eval",
                cpus_per_task=4,
                time_limit=15,
            )
            job_id = client.submit_job(spec)
            self.assertEqual(job_id, 101)
            self.assertEqual(self._state.last_headers.get("x-slurm-user-token"), secret)
            self.assertEqual(self._state.last_headers.get("x-slurm-user-name"), "alice")
            job_payload = self._state.last_body.get("job")
            self.assertIsInstance(job_payload, dict)
            if isinstance(job_payload, dict):
                self.assertEqual(job_payload.get("wckey"), "llm-eval")
                self.assertEqual(job_payload.get("current_working_directory"), "/tmp")

            client.cancel_job(job_id, signal="TERM")
            self.assertEqual(self._state.cancelled, ["101"])
            self.assertEqual(self._state.last_query.get("signal"), ["TERM"])

    def test_typed_http_errors_and_input_validation(self) -> None:
        """Verify HTTP errors populate PurrClientError and invalid constructor args raise ValueError."""
        with PurrClient(self._tcp_url, timeout=5.0) as client:
            with self.assertRaises(PurrClientError) as missing_ctx:
                client.get_job(999)
            self.assertEqual(missing_ctx.exception.status, 404)
            self.assertEqual(missing_ctx.exception.source, "slurm_load_jobs")
            self.assertIn("there is no job 999", missing_ctx.exception.errors[0])

        with PurrClient(self._tcp_url, jwt_token="invalid-token", timeout=5.0) as bad_auth:
            with self.assertRaises(PurrClientError) as auth_ctx:
                bad_auth.submit_job(
                    JobSubmitSpec(
                        name="denied",
                        script="#!/bin/sh\nexit 0\n",
                        current_working_directory="/tmp",
                    )
                )
            self.assertEqual(auth_ctx.exception.status, 401)
            self.assertEqual(auth_ctx.exception.source, "auth")

        with self.assertRaises(ValueError):
            PurrClient()
        with self.assertRaises(ValueError):
            PurrClient("ftp://127.0.0.1:6820")
        with self.assertRaises(ValueError):
            PurrClient(self._tcp_url, jwt_token="")


if __name__ == "__main__":
    unittest.main()

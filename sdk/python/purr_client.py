"""Zero-dependency typed Python 3 stdlib client SDK for ``purr rest``."""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass
import http.client
import json
import socket
import ssl
import urllib.parse

__version__ = "0.2.1"

__all__ = [
    "ClusterPing",
    "JobSubmitSpec",
    "JobSummary",
    "NodeSummary",
    "PartitionSummary",
    "PurrClient",
    "PurrClientError",
    "__version__",
]

DEFAULT_API_VERSION = "v0.0.41"
DEFAULT_TIMEOUT_SECS = 30.0
MAX_RESPONSE_BYTES = 16 * 1024 * 1024


class PurrClientError(RuntimeError):
    """Structured error raised when a ``purr rest`` request fails."""

    def __init__(
        self,
        message: str,
        *,
        status: int = 0,
        errors: tuple[str, ...] = (),
        source: str = "",
        body: str = "",
    ) -> None:
        """Create a typed client error carrying HTTP status and REST diagnostics."""
        super().__init__(message)
        self.status = status
        self.errors = errors
        self.source = source
        self.body = body


@dataclass(frozen=True)
class ClusterPing:
    """One controller liveness entry from ``GET /slurm/<ver>/ping``."""

    hostname: str
    pinged: str
    responding: bool
    latency_us: int
    mode: str
    primary: bool


@dataclass(frozen=True)
class JobSubmitSpec:
    """Typed batch job description submitted to ``POST /slurm/<ver>/job/submit``."""

    name: str
    script: str
    current_working_directory: str
    environment: tuple[str, ...] = ("PATH=/usr/bin:/bin",)
    partition: str | None = None
    account: str | None = None
    wckey: str | None = None
    tasks: int | None = None
    cpus_per_task: int | None = None
    minimum_nodes: int | None = None
    maximum_nodes: int | None = None
    memory_per_node: int | None = None
    time_limit: int | None = None
    standard_output: str | None = None
    standard_error: str | None = None
    comment: str | None = None
    argv: tuple[str, ...] = ()
    hold: bool | None = None
    requeue: bool | None = None

    def to_payload(self) -> dict[str, object]:
        """Serialize this spec into Slurm's ``job_submit_req`` JSON body."""
        if not self.current_working_directory.startswith("/"):
            raise ValueError("current_working_directory must be an absolute path")
        if not self.environment:
            raise ValueError("environment must contain at least one NAME=value entry")
        job: dict[str, object] = {
            "name": self.name,
            "current_working_directory": self.current_working_directory,
            "environment": list(self.environment),
        }
        optional_fields: tuple[tuple[str, object], ...] = (
            ("partition", self.partition),
            ("account", self.account),
            ("wckey", self.wckey),
            ("tasks", self.tasks),
            ("cpus_per_task", self.cpus_per_task),
            ("minimum_nodes", self.minimum_nodes),
            ("maximum_nodes", self.maximum_nodes),
            ("memory_per_node", self.memory_per_node),
            ("time_limit", self.time_limit),
            ("standard_output", self.standard_output),
            ("standard_error", self.standard_error),
            ("comment", self.comment),
            ("hold", self.hold),
            ("requeue", self.requeue),
        )
        for key, value in optional_fields:
            if value is not None:
                job[key] = value
        if self.argv:
            job["argv"] = list(self.argv)
        return {"script": self.script, "job": job}


@dataclass(frozen=True)
class JobSummary:
    """Typed summary of a job returned by ``GET /slurm/<ver>/jobs`` or ``/job/{id}``."""

    job_id: int
    name: str
    user_name: str
    partition: str
    states: tuple[str, ...]
    state_reason: str
    nodes: str
    cpus: int
    account: str
    wckey: str


@dataclass(frozen=True)
class NodeSummary:
    """Typed summary of a node returned by ``GET /slurm/<ver>/nodes``."""

    name: str
    hostname: str
    address: str
    states: tuple[str, ...]
    cpus: int
    alloc_cpus: int
    real_memory_mb: int
    alloc_memory_mb: int
    partitions: tuple[str, ...]
    reason: str


@dataclass(frozen=True)
class PartitionSummary:
    """Typed summary of a partition returned by ``GET /slurm/<ver>/partitions``."""

    name: str
    states: tuple[str, ...]
    configured_nodes: str
    total_nodes: int
    total_cpus: int


class _UnixHTTPConnection(http.client.HTTPConnection):
    """HTTP/1.1 connection transported over a local Unix domain socket."""

    def __init__(self, socket_path: str, timeout: float) -> None:
        """Configure a Unix domain socket HTTP connection."""
        super().__init__(host="localhost", timeout=timeout)
        self._socket_path = socket_path

    def connect(self) -> None:
        """Open and connect the underlying ``AF_UNIX`` stream socket."""
        af_unix = getattr(socket, "AF_UNIX", None)
        if af_unix is None:
            raise PurrClientError(
                "Unix domain sockets (AF_UNIX) are not supported on this platform"
            )
        sock = socket.socket(af_unix, socket.SOCK_STREAM)
        try:
            sock.settimeout(self.timeout)
            sock.connect(self._socket_path)
        except OSError:
            sock.close()
            raise
        self.sock = sock


def _as_str(value: object, default: str = "") -> str:
    """Convert a JSON scalar to ``str`` or return ``default``."""
    return value if isinstance(value, str) else default


def _as_bool(value: object, default: bool = False) -> bool:
    """Return ``value`` if it is a ``bool``, else ``default``."""
    return value if isinstance(value, bool) else default


def _as_int(value: object, default: int = 0) -> int:
    """Convert a JSON integer (excluding ``bool``) to ``int`` or return ``default``."""
    if isinstance(value, int) and not isinstance(value, bool):
        return value
    return default


def _as_slurm_int(value: object, default: int = 0) -> int:
    """Decode either a plain integer or Slurm's ``{set, number}`` integer wrapper."""
    if isinstance(value, Mapping):
        if _as_bool(value.get("set"), False):
            return _as_int(value.get("number"), default)
        return default
    return _as_int(value, default)


def _as_str_tuple(value: object) -> tuple[str, ...]:
    """Decode a string or list of strings into an immutable tuple of strings."""
    if isinstance(value, str):
        return (value,) if value else ()
    if isinstance(value, list):
        return tuple(item for item in value if isinstance(item, str))
    return ()


def _as_dict_list(root: Mapping[str, object], key: str) -> list[Mapping[str, object]]:
    """Extract a list of JSON objects from ``root[key]``."""
    raw = root.get(key)
    if not isinstance(raw, list):
        raise PurrClientError(f"Expected list for response field '{key}'")
    items: list[Mapping[str, object]] = []
    for entry in raw:
        if isinstance(entry, Mapping):
            items.append(entry)
    return items


def _parse_error_envelope(body: str) -> tuple[tuple[str, ...], str]:
    """Extract error descriptions and first error source from a Slurm REST response."""
    if not body.strip():
        return ((), "")
    try:
        parsed = json.loads(body)
    except json.JSONDecodeError:
        return ((body.strip(),), "")
    if not isinstance(parsed, Mapping):
        return ((body.strip(),), "")
    raw_errors = parsed.get("errors")
    if not isinstance(raw_errors, list):
        return ((), "")
    messages: list[str] = []
    first_source = ""
    for item in raw_errors:
        if not isinstance(item, Mapping):
            continue
        desc = _as_str(item.get("description"))
        err_text = _as_str(item.get("error"))
        src = _as_str(item.get("source"))
        if not first_source and src:
            first_source = src
        if desc and err_text and desc != err_text:
            messages.append(f"{err_text}: {desc}")
        elif desc or err_text:
            messages.append(desc or err_text)
    return (tuple(messages), first_source)


class PurrClient:
    """Zero-dependency HTTP/HTTPS/Unix-socket client for ``purr rest``."""

    def __init__(
        self,
        base_url: str | None = None,
        *,
        unix_socket: str | None = None,
        api_version: str = DEFAULT_API_VERSION,
        jwt_token: str | None = None,
        user_name: str | None = None,
        ca_file: str | None = None,
        timeout: float = DEFAULT_TIMEOUT_SECS,
    ) -> None:
        """Initialize a client targeting a TCP ``http``/``https`` URL or Unix socket."""
        if (base_url is None) == (unix_socket is None):
            raise ValueError("Specify exactly one of base_url or unix_socket")
        if not api_version or "/" in api_version or any(ch.isspace() for ch in api_version):
            raise ValueError(f"Invalid api_version: {api_version!r}")
        if jwt_token is not None and not jwt_token:
            raise ValueError("jwt_token must not be empty")
        if user_name is not None and not user_name:
            raise ValueError("user_name must not be empty")
        if timeout <= 0:
            raise ValueError("timeout must be positive")

        self._scheme: str
        self._host: str = ""
        self._port: int | None = None
        self._base_path: str = ""
        self._unix_socket: str | None = None
        self._ssl_context: ssl.SSLContext | None = None

        if unix_socket is not None:
            if not unix_socket:
                raise ValueError("unix_socket must not be empty")
            self._scheme = "unix"
            self._unix_socket = unix_socket
        else:
            parsed = urllib.parse.urlsplit(base_url or "")
            scheme = parsed.scheme.lower()
            if scheme == "unix":
                if not parsed.path:
                    raise ValueError("unix:// URL must include a socket path")
                self._scheme = "unix"
                self._unix_socket = parsed.path
            elif scheme in ("http", "https"):
                if not parsed.hostname:
                    raise ValueError(f"URL is missing a host: {base_url!r}")
                self._scheme = scheme
                self._host = parsed.hostname
                self._port = parsed.port
                self._base_path = parsed.path.rstrip("/")
                if scheme == "https":
                    self._ssl_context = ssl.create_default_context(cafile=ca_file)
            else:
                raise ValueError(f"Unsupported URL scheme: {parsed.scheme!r}")

        self._api_version = api_version
        self._jwt_token = jwt_token
        self._user_name = user_name
        self._timeout = timeout

    def __repr__(self) -> str:
        """Return a safe representation with any JWT token redacted."""
        if self._scheme == "unix":
            target = self._unix_socket or ""
        else:
            port_part = f":{self._port}" if self._port is not None else ""
            target = f"{self._scheme}://{self._host}{port_part}"
        has_token = "yes" if self._jwt_token is not None else "no"
        return f"PurrClient(target={target!r}, api_version={self._api_version!r}, jwt_token={has_token})"

    def __enter__(self) -> PurrClient:
        """Enter context manager scope returning this client."""
        return self

    def __exit__(
        self,
        exc_type: type[BaseException] | None,
        exc_value: BaseException | None,
        traceback: object | None,
    ) -> None:
        """Exit context manager scope without suppressing exceptions."""
        self.close()

    def close(self) -> None:
        """Release any held client resources (connections are closed per request)."""

    def _open_connection(self) -> http.client.HTTPConnection:
        """Create a fresh transport connection for one REST request."""
        if self._scheme == "unix":
            return _UnixHTTPConnection(self._unix_socket or "", timeout=self._timeout)
        if self._scheme == "https":
            return http.client.HTTPSConnection(
                self._host,
                port=self._port,
                timeout=self._timeout,
                context=self._ssl_context,
            )
        return http.client.HTTPConnection(
            self._host,
            port=self._port,
            timeout=self._timeout,
        )

    def _headers(self, has_body: bool) -> dict[str, str]:
        """Build request headers including optional JWT and user identity headers."""
        headers: dict[str, str] = {"Accept": "application/json"}
        if has_body:
            headers["Content-Type"] = "application/json"
        if self._jwt_token is not None:
            headers["X-SLURM-USER-TOKEN"] = self._jwt_token
        if self._user_name is not None:
            headers["X-SLURM-USER-NAME"] = self._user_name
        return headers

    def _request(
        self,
        method: str,
        path_suffix: str,
        *,
        query: Mapping[str, str] | None = None,
        payload: Mapping[str, object] | None = None,
    ) -> Mapping[str, object]:
        """Send one HTTP/1.1 JSON request and decode the response envelope."""
        target = f"{self._base_path}/slurm/{self._api_version}/{path_suffix.lstrip('/')}"
        if query:
            target = f"{target}?{urllib.parse.urlencode(query)}"
        body_bytes = json.dumps(payload).encode("utf-8") if payload is not None else None
        headers = self._headers(body_bytes is not None)
        conn = self._open_connection()
        try:
            conn.request(method, target, body=body_bytes, headers=headers)
            response = conn.getresponse()
            raw = response.read(MAX_RESPONSE_BYTES + 1)
            status = response.status
            reason = response.reason
        except (OSError, http.client.HTTPException, ssl.SSLError) as exc:
            raise PurrClientError(f"REST transport failure for {method} {target}: {exc}") from exc
        finally:
            conn.close()

        if len(raw) > MAX_RESPONSE_BYTES:
            raise PurrClientError(
                f"Response exceeded {MAX_RESPONSE_BYTES} bytes for {method} {target}",
                status=status,
            )
        text = raw.decode("utf-8", errors="replace")
        if status >= 400:
            errors, source = _parse_error_envelope(text)
            detail = "; ".join(errors) if errors else reason
            raise PurrClientError(
                f"HTTP {status} for {method} {target}: {detail}",
                status=status,
                errors=errors,
                source=source,
                body=text,
            )
        if not text.strip():
            return {}
        try:
            parsed = json.loads(text)
        except json.JSONDecodeError as exc:
            raise PurrClientError(
                f"Malformed JSON response for {method} {target}: {exc}",
                status=status,
                body=text,
            ) from exc
        if not isinstance(parsed, Mapping):
            raise PurrClientError(
                f"Expected JSON object response for {method} {target}",
                status=status,
                body=text,
            )
        return parsed

    def ping(self) -> list[ClusterPing]:
        """Query controller liveness via ``GET /slurm/<ver>/ping``."""
        doc = self._request("GET", "ping")
        return [
            ClusterPing(
                hostname=_as_str(entry.get("hostname")),
                pinged=_as_str(entry.get("pinged")),
                responding=_as_bool(entry.get("responding")),
                latency_us=_as_int(entry.get("latency")),
                mode=_as_str(entry.get("mode")),
                primary=_as_bool(entry.get("primary")),
            )
            for entry in _as_dict_list(doc, "pings")
        ]

    def _parse_job(self, entry: Mapping[str, object]) -> JobSummary:
        """Convert one Slurm REST job object into a :class:`JobSummary`."""
        return JobSummary(
            job_id=_as_int(entry.get("job_id")),
            name=_as_str(entry.get("name")),
            user_name=_as_str(entry.get("user_name")),
            partition=_as_str(entry.get("partition")),
            states=_as_str_tuple(entry.get("job_state")),
            state_reason=_as_str(entry.get("state_reason")),
            nodes=_as_str(entry.get("nodes")),
            cpus=_as_slurm_int(entry.get("cpus")),
            account=_as_str(entry.get("account")),
            wckey=_as_str(entry.get("wckey")),
        )

    def list_jobs(self) -> list[JobSummary]:
        """List jobs known to the controller via ``GET /slurm/<ver>/jobs``."""
        doc = self._request("GET", "jobs")
        return [self._parse_job(entry) for entry in _as_dict_list(doc, "jobs")]

    def get_job(self, job_id: int | str) -> JobSummary:
        """Fetch one job record via ``GET /slurm/<ver>/job/{job_id}``."""
        encoded = urllib.parse.quote(str(job_id), safe="")
        doc = self._request("GET", f"job/{encoded}")
        jobs = _as_dict_list(doc, "jobs")
        if not jobs:
            raise PurrClientError(f"Job {job_id} missing from response", status=404)
        return self._parse_job(jobs[0])

    def submit_job(self, spec: JobSubmitSpec) -> int:
        """Submit a batch job via ``POST /slurm/<ver>/job/submit`` and return its job id."""
        doc = self._request("POST", "job/submit", payload=spec.to_payload())
        job_id = doc.get("job_id")
        if not isinstance(job_id, int) or isinstance(job_id, bool) or job_id <= 0:
            raise PurrClientError("Submit response did not include a positive integer job_id")
        return job_id

    def cancel_job(self, job_id: int | str, *, signal: str | None = None) -> None:
        """Cancel or signal a job via ``DELETE /slurm/<ver>/job/{job_id}``."""
        encoded = urllib.parse.quote(str(job_id), safe="")
        query = {"signal": signal} if signal is not None else None
        self._request("DELETE", f"job/{encoded}", query=query)

    def list_nodes(self) -> list[NodeSummary]:
        """List cluster nodes via ``GET /slurm/<ver>/nodes``."""
        doc = self._request("GET", "nodes")
        return [
            NodeSummary(
                name=_as_str(entry.get("name")),
                hostname=_as_str(entry.get("hostname")),
                address=_as_str(entry.get("address")),
                states=_as_str_tuple(entry.get("state")),
                cpus=_as_int(entry.get("cpus")),
                alloc_cpus=_as_int(entry.get("alloc_cpus")),
                real_memory_mb=_as_int(entry.get("real_memory")),
                alloc_memory_mb=_as_int(entry.get("alloc_memory")),
                partitions=_as_str_tuple(entry.get("partitions")),
                reason=_as_str(entry.get("reason")),
            )
            for entry in _as_dict_list(doc, "nodes")
        ]

    def list_partitions(self) -> list[PartitionSummary]:
        """List cluster partitions via ``GET /slurm/<ver>/partitions``."""
        doc = self._request("GET", "partitions")
        summaries: list[PartitionSummary] = []
        for entry in _as_dict_list(doc, "partitions"):
            part_info = entry.get("partition")
            nodes_info = entry.get("nodes")
            cpus_info = entry.get("cpus")
            part_states = (
                _as_str_tuple(part_info.get("state")) if isinstance(part_info, Mapping) else ()
            )
            configured = (
                _as_str(nodes_info.get("configured")) if isinstance(nodes_info, Mapping) else ""
            )
            total_nodes = (
                _as_int(nodes_info.get("total")) if isinstance(nodes_info, Mapping) else 0
            )
            total_cpus = (
                _as_int(cpus_info.get("total")) if isinstance(cpus_info, Mapping) else 0
            )
            summaries.append(
                PartitionSummary(
                    name=_as_str(entry.get("name")),
                    states=part_states,
                    configured_nodes=configured,
                    total_nodes=total_nodes,
                    total_cpus=total_cpus,
                )
            )
        return summaries

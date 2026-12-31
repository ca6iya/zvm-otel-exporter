# Copyright 2026 z/VM OTel Exporter contributors
# SPDX-License-Identifier: Apache-2.0

"""What the collector answered to one OTLP metric export.

The SDK exporters return only success or failure. The queue also needs to
know whether a failure may be retried and how many points a partial success
rejected. The recorder sits under the SDK exporter, on the HTTP session or
the gRPC stub, and limits each request to the time the queue has left.
"""

from __future__ import annotations

import socket
import threading
import time
from collections.abc import Callable
from typing import Any

# OTLP says these may be retried. Any 5xx is included, as in zvm-agent.
_RETRYABLE_HTTP = frozenset({408, 429})
_RETRYABLE_GRPC = frozenset(
    {
        "CANCELLED",
        "DEADLINE_EXCEEDED",
        "RESOURCE_EXHAUSTED",
        "ABORTED",
        "OUT_OF_RANGE",
        "UNAVAILABLE",
        "DATA_LOSS",
    }
)


class ExportRefused(Exception):
    """The collector will not accept this batch, so it must not be resent.

    The message holds a status code only, never a response body.
    """


class OutcomeRecorder:
    """The last answer seen during one export call. One thread uses it."""

    def __init__(self) -> None:
        self.begin(10.0)

    def begin(self, budget_s: float) -> None:
        self._deadline = time.monotonic() + budget_s
        self.attempted = False
        self.refusal: str | None = None
        self.rejected = 0

    def request_timeout(self, wanted: float | None) -> float:
        """The time one request may take. Raises when none is left."""

        self.attempted = True
        self.refusal = None
        self.rejected = 0
        remaining = self._deadline - time.monotonic()
        if remaining <= 0:
            raise TimeoutError("OTLP export timed out")
        return remaining if wanted is None else min(wanted, remaining)

    def http(self, status: int, body: bytes) -> None:
        if 200 <= status < 300:
            self.rejected = _rejected_points(body)
        elif status not in _RETRYABLE_HTTP and not 500 <= status < 600:
            self.refusal = f"HTTP {status}"

    def grpc(self, code: str) -> None:
        if code not in _RETRYABLE_GRPC:
            self.refusal = f"gRPC {code}"


def exporter_session(
    signal: str,
    headers: Callable[[], dict[str, str]],
    recorder: OutcomeRecorder | None = None,
):
    """A requests session for an SDK OTLP/HTTP exporter.

    Requests go through the session the SDK would use without this one: the
    credential provider's, when an operator configured it, or a plain one. A
    provider that cannot be loaded raises, as it does in the SDK.

    ``signal`` is ``METRICS`` or ``LOGS``. ``headers`` is called for every
    request, so a retry also sees a token that changed in the meantime. The
    provider's own authentication is applied after these headers.

    A redirect is an error: following it could hand the headers to another
    host, and the SDK counts a 3xx answer as a delivered batch.
    """

    import requests
    from opentelemetry.exporter.otlp.proto.http._common import _load_session_from_envvar

    # The general provider variable is read first, inside the SDK function.
    provided = _load_session_from_envvar(
        f"OTEL_PYTHON_EXPORTER_OTLP_HTTP_{signal}_CREDENTIAL_PROVIDER"
    )
    selected = provided if provided is not None else requests.Session()

    def add_headers(request):  # noqa: ANN001
        request.headers.update(headers())
        if "Authorization" not in request.headers and selected.trust_env:
            # The session skips its own .netrc lookup when it has an auth hook.
            login = requests.utils.get_netrc_auth(request.url)
            if login:
                return requests.auth.HTTPBasicAuth(*login)(request)
        return request

    if provided is None:
        # As authentication, a configured header also wins over a .netrc entry.
        selected.auth = add_headers

    class ExporterSession(requests.Session):
        """Holds the SDK's settings. The selected session is never changed,
        because a provider may share it with other exporters."""

        def request(self, method, url, **kwargs):  # noqa: ANN001
            if recorder is not None:
                wanted = kwargs.get("timeout")
                wanted = wanted if isinstance(wanted, (int, float)) else None
                try:
                    kwargs["timeout"] = recorder.request_timeout(wanted)
                except TimeoutError as exc:
                    raise requests.Timeout(str(exc)) from None
            kwargs["headers"] = {**self.headers, **(kwargs.get("headers") or {})}
            if provided is not None:
                kwargs["headers"].update(headers())
            kwargs.setdefault("verify", self.verify)
            kwargs.setdefault("cert", self.cert)
            kwargs["allow_redirects"] = False
            kwargs["stream"] = True
            deadline = time.monotonic() + kwargs.setdefault("timeout", 10.0)

            def read(answer, *_args, **_kwargs) -> None:  # noqa: ANN001
                _read_body(answer, deadline)

            # As a hook, because requests reads a redirect's body on its own
            # before it returns. A request's hooks replace the session's.
            kwargs["hooks"] = {"response": [read, *selected.hooks.get("response", ())]}
            response = selected.request(method, url, **kwargs)
            _read_body(response, deadline)  # a provider's hook may return another one
            status = response.status_code
            if recorder is not None:
                recorder.http(status, response.content)
            if 300 <= status < 400:
                response.close()
                raise requests.TooManyRedirects(f"OTLP redirect refused (HTTP {status})")
            if status >= 400:
                # SDKs log the body or the reason, and a collector may echo a
                # header in either.
                response._content = b""
                response.reason = f"HTTP {status}"
            return response

        def close(self) -> None:
            selected.close()
            super().close()

    session = ExporterSession()
    session.headers.clear()  # the selected session has its own defaults
    return session


def _read_body(response: Any, deadline: float) -> None:
    """Read the whole body, but not past the deadline.

    The socket timeout limits each read only, so a collector that sends a few
    bytes at a time could hold the export for as long as it likes. At the
    deadline the connection is shut down, which also ends a read that waits.
    """

    import requests

    # Neither requests nor urllib3 gives access to the socket of a response.
    connection: Any = response.raw
    for name in ("_fp", "fp", "raw", "_sock"):
        connection = getattr(connection, name, None)
    late = threading.Event()

    def cut() -> None:
        late.set()
        try:
            # Not SSLSocket.shutdown, which would change the TLS state mid-read.
            socket.socket.shutdown(connection, socket.SHUT_RDWR)
        except OSError:
            pass  # already closed

    timer = None
    if isinstance(connection, socket.socket):
        timer = threading.Timer(max(0.0, deadline - time.monotonic()), cut)
        timer.daemon = True
        timer.start()
    try:
        _ = response.content  # requests keeps it for later readers
    except requests.RequestException:
        if not late.is_set():
            raise
    finally:
        if timer is not None:
            timer.cancel()
    if late.is_set():
        response.close()
        raise requests.Timeout("OTLP export timed out")


def wrap_grpc(
    exporter: Any,
    headers: Callable[[], dict[str, str]],
    recorder: OutcomeRecorder | None = None,
) -> None:
    """Watch the calls an SDK OTLP/gRPC exporter makes.

    ``headers`` is called for every call, so a retry inside the SDK also sees
    a token that changed in the meantime.

    The SDK builds a new stub when it reconnects, so the factory is wrapped
    as well as the stub that is already there.
    """

    factory = exporter._stub

    def recording(channel):  # noqa: ANN001
        return _ExporterStub(factory(channel), headers, recorder)

    exporter._stub = recording
    exporter._client = _ExporterStub(exporter._client, headers, recorder)


class _ExporterStub:
    def __init__(
        self,
        stub: Any,
        headers: Callable[[], dict[str, str]],
        recorder: OutcomeRecorder | None,
    ) -> None:
        self._stub = stub
        self._headers = headers
        self._recorder = recorder

    def Export(self, request, metadata=None, timeout=None):  # noqa: ANN001, N802
        import grpc

        current = {name.lower(): value for name, value in self._headers().items()}
        kept = [(name, value) for name, value in metadata or () if name.lower() not in current]
        metadata = (*kept, *current.items())
        for name, value in metadata:
            # Older gRPC versions refuse these with an error that repeats the value.
            if not name.endswith("-bin") and not (value.isascii() and value.isprintable()):
                raise ValueError(f"OTLP header {name} has a character that gRPC does not allow")
        recorder = self._recorder
        if recorder is not None:
            timeout = recorder.request_timeout(timeout)
        try:
            response = self._stub.Export(request=request, metadata=metadata, timeout=timeout)
        except grpc.RpcError as exc:
            if recorder is not None:
                recorder.grpc(exc.code().name)
            raise _status_only(exc) from None
        if recorder is not None:
            recorder.rejected = _partial_count(response)
        return response


def _status_only(error: Any) -> Exception:
    """The gRPC error without the collector's text, which SDKs log.

    A collector may echo a header in it. The SDK still needs the code and the
    retry delay.
    """

    import grpc

    delay = tuple(
        (name, value)
        for name, value in error.trailing_metadata() or ()
        if name == "google.rpc.retryinfo-bin"
    )

    class StatusOnly(grpc.RpcError):
        def code(self):  # noqa: ANN202
            return error_code

        def details(self) -> str:
            return ""

        def trailing_metadata(self):  # noqa: ANN202
            return delay

    error_code = error.code()
    return StatusOnly(f"gRPC {error_code.name}")


def _rejected_points(body: bytes) -> int:
    from google.protobuf.message import DecodeError
    from opentelemetry.proto.collector.metrics.v1.metrics_service_pb2 import (
        ExportMetricsServiceResponse,
    )

    try:
        return _partial_count(ExportMetricsServiceResponse.FromString(body))
    except DecodeError:
        return 0


def _partial_count(response: Any) -> int:
    return max(0, response.partial_success.rejected_data_points)

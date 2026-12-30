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


def recording_session(recorder: OutcomeRecorder):
    """A requests session for the SDK's OTLP/HTTP metric exporter.

    Requests go through the session the SDK would use without this one: the
    credential provider's, when an operator configured it, or a plain one. A
    provider that cannot be loaded raises, as it does in the SDK.

    A redirect is an error: a second request would not keep to the deadline,
    and the SDK counts a 3xx answer as a delivered batch.
    """

    import requests
    from opentelemetry.exporter.otlp.proto.http._common import _load_session_from_envvar

    # The general provider variable is read first, inside the SDK function.
    provided = _load_session_from_envvar(
        "OTEL_PYTHON_EXPORTER_OTLP_HTTP_METRICS_CREDENTIAL_PROVIDER"
    )
    selected = provided if provided is not None else requests.Session()

    class RecordingSession(requests.Session):
        """Holds the SDK's settings. The selected session is never changed,
        because a provider may share it with other exporters."""

        def request(self, method, url, **kwargs):  # noqa: ANN001
            wanted = kwargs.get("timeout")
            wanted = wanted if isinstance(wanted, (int, float)) else None
            try:
                kwargs["timeout"] = recorder.request_timeout(wanted)
            except TimeoutError as exc:
                raise requests.Timeout(str(exc)) from None
            kwargs["headers"] = {**self.headers, **(kwargs.get("headers") or {})}
            kwargs.setdefault("verify", self.verify)
            kwargs.setdefault("cert", self.cert)
            kwargs["allow_redirects"] = False
            kwargs["stream"] = True
            deadline = time.monotonic() + kwargs["timeout"]
            response = selected.request(method, url, **kwargs)
            _read_body(response, deadline)
            status = response.status_code
            recorder.http(status, response.content)
            if 300 <= status < 400:
                response.close()
                raise requests.TooManyRedirects(f"OTLP redirect refused (HTTP {status})")
            return response

        def close(self) -> None:
            selected.close()
            super().close()

    session = RecordingSession()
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


def record_grpc(exporter: Any, recorder: OutcomeRecorder) -> None:
    """Watch the calls an SDK OTLP/gRPC exporter makes.

    The SDK builds a new stub when it reconnects, so the factory is wrapped
    as well as the stub that is already there.
    """

    factory = exporter._stub

    def recording(channel):  # noqa: ANN001
        return _RecordingStub(factory(channel), recorder)

    exporter._stub = recording
    exporter._client = _RecordingStub(exporter._client, recorder)


class _RecordingStub:
    def __init__(self, stub: Any, recorder: OutcomeRecorder) -> None:
        self._stub = stub
        self._recorder = recorder

    def Export(self, request, metadata=None, timeout=None):  # noqa: ANN001, N802
        import grpc

        limit = self._recorder.request_timeout(timeout)
        try:
            response = self._stub.Export(request=request, metadata=metadata, timeout=limit)
        except grpc.RpcError as exc:
            self._recorder.grpc(exc.code().name)
            raise
        self._recorder.rejected = _partial_count(response)
        return response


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

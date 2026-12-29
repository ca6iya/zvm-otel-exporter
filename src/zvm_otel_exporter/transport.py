# Copyright 2026 z/VM OTel Exporter contributors
# SPDX-License-Identifier: Apache-2.0

"""What the collector answered to one OTLP metric export.

The SDK exporters return only success or failure. The queue also needs to
know whether a failure may be retried and how many points a partial success
rejected. The recorder sits under the SDK exporter, on the HTTP session or
the gRPC stub, and limits each request to the time the queue has left.
"""

from __future__ import annotations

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
        return request

    if provided is None:
        # As authentication, the headers also win over a .netrc entry.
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
            response = selected.request(method, url, **kwargs)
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
        if self._recorder is None:
            return self._stub.Export(request=request, metadata=metadata, timeout=timeout)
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

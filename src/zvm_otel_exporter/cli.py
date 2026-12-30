# Copyright 2026 z/VM OTel Exporter contributors
# SPDX-License-Identifier: Apache-2.0

"""Command line interface."""

from __future__ import annotations

import argparse
import json
import logging
import signal
import sys
from urllib.parse import urlsplit, urlunsplit

from zvm_otel_exporter import __version__
from zvm_otel_exporter.app import ExporterApp
from zvm_otel_exporter.catalog import schema_document
from zvm_otel_exporter.config import ConfigError, load_config, resolve_headers
from zvm_otel_exporter.logging_setup import setup_logging

log = logging.getLogger(__name__)


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        prog="zvm-otel-exporter",
        description=(
            "Export z/VM metrics from Feilong and, optionally, local vmcp commands "
            "to Prometheus and OpenTelemetry."
        ),
    )
    parser.add_argument("--config", help="YAML config file")
    parser.add_argument("--feilong-url", help="Feilong base URL, for example https://host:8080")
    parser.add_argument(
        "--feilong-admin-token",
        help="Long-lived Feilong admin token (X-Admin-Token). Prefer the environment variable.",
    )
    parser.add_argument(
        "--feilong-auth-token",
        help="Existing Feilong session token (X-Auth-Token). Skips token exchange when set alone.",
    )
    parser.add_argument("--auth", choices=("token", "none"), help="Feilong authentication mode")
    parser.add_argument(
        "--verify-tls",
        action=argparse.BooleanOptionalAction,
        default=None,
        help="Verify the Feilong TLS certificate (default: true)",
    )
    parser.add_argument("--ca-file", help="CA bundle used to verify Feilong")
    parser.add_argument("--timeout", type=float, help="Feilong HTTP timeout in seconds")
    parser.add_argument(
        "--disk-pool",
        action="append",
        dest="disk_pool",
        help="Disk pool to query, for example ECKD:eckdpool1. Repeat for more than one.",
    )
    parser.add_argument("--listen", help="Prometheus listen address (default 0.0.0.0)")
    parser.add_argument("--port", type=int, help="Prometheus listen port (default 9110)")
    parser.add_argument(
        "--metrics-format",
        choices=("prometheus", "openmetrics"),
        help="Exposition format for /metrics (default prometheus; Accept can select OpenMetrics)",
    )
    parser.add_argument("--scrape-interval", type=float, help="Seconds between Feilong scrapes")
    parser.add_argument(
        "--prometheus",
        action=argparse.BooleanOptionalAction,
        default=None,
        help="Serve the Prometheus /metrics endpoint (default: true)",
    )
    parser.add_argument(
        "--otlp",
        action=argparse.BooleanOptionalAction,
        default=None,
        help="Export metrics over OTLP (default: false)",
    )
    parser.add_argument("--otlp-endpoint", help="OTLP gRPC or HTTP endpoint")
    parser.add_argument("--otlp-protocol", choices=("grpc", "http"), help="OTLP protocol")
    parser.add_argument(
        "--otlp-header",
        action="append",
        dest="otlp_header",
        help=(
            "OTLP header as Name=value. Use Name=bearer-env:VARIABLE or "
            "Name=env:VARIABLE to read the value from the environment, or "
            "Name=bearer-file:PATH to read a token file on every export. "
            "Values are not logged."
        ),
    )
    parser.add_argument(
        "--otlp-ca-file",
        help="CA bundle used to verify the OTLP collector",
    )
    parser.add_argument(
        "--otlp-insecure",
        action=argparse.BooleanOptionalAction,
        default=None,
        help="Disable TLS for the OTLP gRPC exporter",
    )
    parser.add_argument("--otlp-timeout", type=float, help="OTLP export timeout in seconds")
    parser.add_argument("--log-level", help="DEBUG, INFO, WARNING, ERROR, or CRITICAL")
    parser.add_argument(
        "--max-series",
        type=int,
        dest="max_series",
        help="Maximum samples kept from one scrape. Guest, device, and volume series are dropped first.",
    )
    parser.add_argument(
        "--validate-config",
        action="store_true",
        help="Check config syntax, CA bundles, and bearer token files, then exit",
    )
    parser.add_argument(
        "--dump-schema",
        action="store_true",
        help="Write the JSON metric catalog to stdout and exit",
    )
    parser.add_argument(
        "--feilong",
        action=argparse.BooleanOptionalAction,
        default=None,
        dest="feilong_enabled",
        help="Collect from Feilong (default: true)",
    )
    parser.add_argument(
        "--per-guest-limit",
        type=int,
        dest="per_guest_limit",
        help="Maximum guests for per-guest Feilong calls such as power state (default 32)",
    )
    parser.add_argument(
        "--vmcp",
        action=argparse.BooleanOptionalAction,
        default=None,
        help="Collect paging, spool, and system CPU with local vmcp (default: false)",
    )
    parser.add_argument("--vmcp-command", help="vmcp executable (default: vmcp)")
    parser.add_argument(
        "--vmcp-interval",
        type=float,
        help="Minimum seconds between vmcp command passes (default 60, minimum 30)",
    )
    parser.add_argument(
        "--vmcp-timeout",
        type=float,
        help="Hard timeout in seconds for each vmcp command (default 5, maximum 10)",
    )
    parser.add_argument(
        "--vmcp-host-name",
        help="z/VM host label used when Feilong has not supplied one",
    )
    parser.add_argument(
        "--events",
        action=argparse.BooleanOptionalAction,
        default=None,
        help="Emit state-change events from consecutive scrapes (default: false)",
    )
    parser.add_argument(
        "--once",
        action="store_true",
        help="Scrape once, write Prometheus text to stdout, flush OTLP, and exit",
    )
    parser.add_argument("--version", action="version", version=f"%(prog)s {__version__}")
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    if args.dump_schema and args.validate_config:
        print("pass either --dump-schema or --validate-config", file=sys.stderr)
        return 2
    if args.dump_schema:
        json.dump(schema_document(), sys.stdout)
        sys.stdout.write("\n")
        return 0
    try:
        config = load_config(args)
    except ConfigError as exc:
        print(f"configuration error: {exc}", file=sys.stderr)
        return 2
    if args.validate_config:
        try:
            # Checks that the variables behind env: and bearer-env: are set.
            resolve_headers(config.otlp.headers if config.otlp.enabled else {})
        except ConfigError as exc:
            print(f"configuration error: {exc}", file=sys.stderr)
            return 2
        print("configuration ok", file=sys.stderr)
        return 0
    setup_logging(config.log_level, config.secrets())
    otlp_state = "off"
    if config.otlp.enabled:
        otlp_state = f"{config.otlp.protocol} {safe_url(config.otlp.endpoint)}"
    log.info(
        "zvm-otel-exporter %s starting; feilong=%s vmcp=%s prometheus=%s otlp=%s header_count=%s",
        __version__,
        "off" if not config.feilong.enabled else safe_url(config.feilong.url),
        "off" if not config.vmcp.enabled else f"every {config.vmcp.interval:.0f}s",
        config.prometheus_enabled,
        otlp_state,
        len(config.otlp.headers),
    )
    app = ExporterApp(config, args)
    if args.once:
        try:
            return app.run_once()
        except Exception as exc:
            log.error("scrape failed: %s", exc)
            app.shutdown()
            return 1

    def _stop(signum: int, _frame: object) -> None:
        log.info("received signal %s, shutting down", signum)
        app.stop.set()

    def _reload(signum: int, _frame: object) -> None:
        log.info("received signal %s, reloading OTLP config", signum)
        app.reload.set()

    signal.signal(signal.SIGTERM, _stop)
    signal.signal(signal.SIGINT, _stop)
    signal.signal(signal.SIGHUP, _reload)
    try:
        app.start()
        app.wait()
    except ConfigError as exc:
        log.error("configuration error: %s", exc)
        return 2
    finally:
        app.shutdown()
    return 0


def safe_url(url: str) -> str:
    """Drop userinfo so a misconfigured URL cannot land in a log line."""

    parts = urlsplit(url)
    if not parts.username and not parts.password:
        return url
    host = parts.hostname or ""
    if parts.port:
        host = f"{host}:{parts.port}"
    return urlunsplit((parts.scheme, host, parts.path, "", ""))

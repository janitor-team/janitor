"""OpenTelemetry tracing setup for the Python site.

Exports spans over OTLP (HTTP/protobuf) when ``config.otlp_endpoint`` is
set, matching the Rust services. Sample rate is 10%, same as the Rust
side.
"""

from contextlib import contextmanager
from typing import Optional

from aiohttp import web
from opentelemetry import trace
from opentelemetry.exporter.otlp.proto.http.trace_exporter import OTLPSpanExporter
from opentelemetry.instrumentation.aiohttp_client import AioHttpClientInstrumentor
from opentelemetry.instrumentation.aiohttp_server import AioHttpServerInstrumentor
from opentelemetry.sdk.resources import SERVICE_NAME, Resource
from opentelemetry.sdk.trace import TracerProvider
from opentelemetry.sdk.trace.export import BatchSpanProcessor
from opentelemetry.sdk.trace.sampling import ParentBased, TraceIdRatioBased

_SAMPLE_RATE = 0.1


def setup(service_name: str, otlp_endpoint: Optional[str]) -> None:
    """Install the global tracer provider and aiohttp instrumentation.

    When ``otlp_endpoint`` is None the provider still records spans but
    they are never exported; call sites keep working either way.
    """
    provider = TracerProvider(
        resource=Resource.create({SERVICE_NAME: service_name}),
        sampler=ParentBased(TraceIdRatioBased(_SAMPLE_RATE)),
    )
    if otlp_endpoint:
        provider.add_span_processor(
            BatchSpanProcessor(OTLPSpanExporter(endpoint=otlp_endpoint))
        )
    trace.set_tracer_provider(provider)
    AioHttpClientInstrumentor().instrument()
    AioHttpServerInstrumentor().instrument()


class RequestSpan:
    """Thin wrapper preserving the ``.new_child(name)`` call shape."""

    def __init__(self, tracer: trace.Tracer):
        self._tracer = tracer

    @contextmanager
    def new_child(self, name: str):
        with self._tracer.start_as_current_span(name) as span:
            yield span


def request_span(request: Optional[web.Request]) -> RequestSpan:  # noqa: ARG001
    """Return a span factory for the current request.

    ``AioHttpServerInstrumentor`` has already activated the request span
    as the current context, so child spans created via
    ``start_as_current_span`` are automatically nested under it. The
    ``request`` argument is only there to match the historical shape;
    pass ``None`` from call sites that have no request on hand.
    """
    return RequestSpan(trace.get_tracer(__name__))

//! OpenTelemetry trace export (cargo feature `otlp`).
//!
//! When `OTEL_EXPORTER_OTLP_ENDPOINT` is set (e.g. `http://collector:4318`),
//! the node's tracing spans (block production, proposal validation, block
//! apply/execute, snapshots) are exported over OTLP/HTTP to
//! `{endpoint}/v1/traces`, batched in the background. The service name is
//! `OTEL_SERVICE_NAME` (default `nebula-node`). Without the variable this
//! does nothing.

use opentelemetry::trace::TracerProvider as _;
use opentelemetry::KeyValue;
use opentelemetry_otlp::WithExportConfig;
use tracing::Subscriber;
use tracing_subscriber::registry::LookupSpan;

pub fn layer<S>() -> Result<Option<impl tracing_subscriber::Layer<S>>, Box<dyn std::error::Error>>
where
    S: Subscriber + for<'span> LookupSpan<'span>,
{
    let Ok(endpoint) = std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT") else {
        return Ok(None);
    };
    let service = std::env::var("OTEL_SERVICE_NAME").unwrap_or_else(|_| "nebula-node".into());
    let exporter = opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .with_endpoint(format!("{}/v1/traces", endpoint.trim_end_matches('/')))
        .build()?;
    let provider = opentelemetry_sdk::trace::TracerProvider::builder()
        .with_batch_exporter(exporter, opentelemetry_sdk::runtime::Tokio)
        .with_resource(opentelemetry_sdk::Resource::new(vec![KeyValue::new(
            "service.name",
            service,
        )]))
        .build();
    let tracer = provider.tracer("nebula-node");
    opentelemetry::global::set_tracer_provider(provider);
    Ok(Some(tracing_opentelemetry::layer().with_tracer(tracer)))
}

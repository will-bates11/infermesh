use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use prometheus::Encoder;

use crate::prom_metrics;
use crate::proxy::AppState;

pub async fn metrics(State(state): State<AppState>) -> impl IntoResponse {
    if let Some(mesh) = &state.mesh {
        let peers = mesh.connected_peers().await;
        prom_metrics::PEERS_CONNECTED.set(peers.len() as i64);
        // Publish routing scores here rather than at routing time. A score
        // includes the peer's in-flight penalty, so sampling it per request
        // froze one decision's transient value into the gauge; reading it on
        // scrape keeps it meaning "this peer's standing right now".
        infermesh_net::prom::publish_routing_scores(
            peers
                .iter()
                .map(|(name, _addr, _models, _metrics, score, _fp)| (name.as_str(), *score as i64)),
        );
    }

    let encoder = prometheus::TextEncoder::new();
    let metric_families = prometheus::gather();
    let mut buf = Vec::with_capacity(4096);
    if let Err(e) = encoder.encode(&metric_families, &mut buf) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to encode metrics: {e}"),
        )
            .into_response();
    }

    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        buf,
    )
        .into_response()
}

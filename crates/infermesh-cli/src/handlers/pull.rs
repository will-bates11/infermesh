use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use infermesh_net::mesh::ConnectedPeer;
use infermesh_net::relay::{PullRequestBody, RelayMethod, send_relay_request};
use serde::Deserialize;

use crate::handlers::common::{
    OaiErrorResponse, extract_request_id, map_relay_read_error, oai_error,
};
use crate::proxy::{AppState, OaiJson};

/// Request body for `POST /v1/models/pull`: provision a model on a mesh peer.
/// Exactly one of `peer` or `anywhere` selects the target.
#[derive(Deserialize)]
pub struct PullModelRequest {
    /// Model to provision (e.g. "qwen2.5-coder").
    pub model: String,
    /// Node name of the peer to pull on. Mutually exclusive with `anywhere`.
    #[serde(default)]
    pub peer: Option<String>,
    /// Pull on any one connected peer rather than a named one.
    #[serde(default)]
    pub anywhere: bool,
}

/// Ask a mesh peer to download/warm a model and stream its progress back.
///
/// The peer runs the pull on its own backend (Ollama `POST /api/pull`); the
/// progress NDJSON is relayed through unchanged so the caller sees the same
/// `{"status": ...}` / `{"total": ..., "completed": ...}` lines Ollama emits.
/// The peer gates the request through its trust policy, so a 403/429 here
/// means the peer refused or rate-limited the pull.
pub async fn pull_model(
    State(state): State<AppState>,
    headers: HeaderMap,
    OaiJson(req): OaiJson<PullModelRequest>,
) -> Result<Response, OaiErrorResponse> {
    if req.model.trim().is_empty() {
        return Err(oai_error(
            StatusCode::BAD_REQUEST,
            "model must not be empty",
            "invalid_request_error",
            Some("missing_required_parameter"),
        ));
    }

    let Some(mesh) = state.mesh.as_ref() else {
        return Err(oai_error(
            StatusCode::BAD_REQUEST,
            "mesh is not enabled on this node; nothing to pull on",
            "invalid_request_error",
            None,
        ));
    };

    let target: ConnectedPeer = match (&req.peer, req.anywhere) {
        (Some(name), _) => mesh.connected_peer_by_name(name).await.ok_or_else(|| {
            oai_error(
                StatusCode::NOT_FOUND,
                format!("no connected peer named '{name}'"),
                "not_found",
                None,
            )
        })?,
        (None, true) => mesh
            .all_connected_peers()
            .await
            .into_iter()
            .next()
            .ok_or_else(|| {
                oai_error(
                    StatusCode::NOT_FOUND,
                    "no connected peers to pull on",
                    "not_found",
                    None,
                )
            })?,
        (None, false) => {
            return Err(oai_error(
                StatusCode::BAD_REQUEST,
                "specify a target peer (peer=<node>) or anywhere=true",
                "invalid_request_error",
                None,
            ));
        }
    };
    let target_name = target.capabilities.node_name.clone();

    let body = serde_json::to_vec(&PullRequestBody {
        model: req.model.clone(),
    })
    .map_err(|e| {
        oai_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to serialize pull request: {e}"),
            "internal_error",
            None,
        )
    })?;

    let mut header = mesh.signed_relay_header(RelayMethod::Pull, true, &body);
    if let Some(id) = extract_request_id(&headers) {
        header = header.with_request_id(id);
    }

    let mut recv = send_relay_request(&target.connection, &header, &body)
        .await
        .map_err(|e| {
            oai_error(
                StatusCode::BAD_GATEWAY,
                format!("Mesh relay error: {e}"),
                "mesh_error",
                None,
            )
        })?;

    // Read the first chunk before committing to a streamed 200, so a trust
    // denial or rate-limit (a QUIC stream reset) surfaces as a clean 403/429
    // instead of an empty stream the caller cannot tell apart from success.
    let mut seed_buf = vec![0u8; 8192];
    let seed = match recv.read(&mut seed_buf).await {
        Ok(Some(n)) if n > 0 => seed_buf[..n].to_vec(),
        Ok(_) => {
            return Err(oai_error(
                StatusCode::BAD_GATEWAY,
                format!("Peer '{target_name}' closed the pull stream without responding"),
                "mesh_error",
                None,
            ));
        }
        Err(e) => return Err(map_relay_read_error(&target_name, &e)),
    };

    let stream = async_stream::stream! {
        yield Ok::<Bytes, std::io::Error>(Bytes::from(seed));
        let mut buf = vec![0u8; 8192];
        loop {
            match recv.read(&mut buf).await {
                Ok(Some(n)) if n > 0 => yield Ok(Bytes::copy_from_slice(&buf[..n])),
                Ok(Some(_)) => continue,
                Ok(None) => break,
                Err(e) => {
                    // The stream already started (200 committed), so a mid-pull
                    // error can only be reported by ending the body. The last
                    // NDJSON line the peer sent stands as the final status.
                    tracing::warn!(peer = %target_name, error = %e, "pull stream ended with error");
                    break;
                }
            }
        }
    };

    Ok((
        [(header::CONTENT_TYPE, "application/x-ndjson")],
        axum::body::Body::from_stream(stream),
    )
        .into_response())
}

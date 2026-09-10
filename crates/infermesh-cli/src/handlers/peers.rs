use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use infermesh_crypto::invite::InviteData;
use serde::{Deserialize, Serialize};

use crate::handlers::common::{OaiErrorResponse, oai_error};
use crate::proxy::{AppState, OaiJson};

/// Request body for `POST /v1/peers`: an invite code for the peer to dial.
#[derive(Deserialize)]
pub struct AddPeerRequest {
    /// Invite code (`mesh3-...` / `mesh3r-...`), as produced by
    /// `infermesh invite create` on the peer.
    pub invite: String,
}

/// Result of a runtime peer add.
#[derive(Serialize)]
pub struct AddPeerResponse {
    pub connected: bool,
    /// First 8 bytes of the peer's public key, base58 (matches
    /// `infermesh peers list`), so the operator can later `peers remove` it.
    pub fingerprint: String,
    /// Address the peer was dialed at (the invite's advertised address).
    pub addr: String,
}

/// Connect a running daemon to a new peer at runtime, no restart required.
///
/// This mirrors what `infermesh start --connect <invite>` does at startup:
/// decode the invite, dial and mTLS-verify the peer, and persist it to
/// `peers.json` (handled by `connect_to_peer`) so it is reconnected on the
/// next restart. The peer is admitted through the node's existing trust
/// model, exactly as an inbound or startup-time connection is.
pub async fn add_peer(
    State(state): State<AppState>,
    OaiJson(req): OaiJson<AddPeerRequest>,
) -> Result<Json<AddPeerResponse>, OaiErrorResponse> {
    let Some(mesh) = state.mesh.as_ref() else {
        return Err(oai_error(
            StatusCode::BAD_REQUEST,
            "mesh is not enabled on this node; nothing to connect",
            "invalid_request_error",
            None,
        ));
    };

    let invite = InviteData::decode(req.invite.trim()).map_err(|e| {
        oai_error(
            StatusCode::BAD_REQUEST,
            format!("invalid invite code: {e}"),
            "invalid_request_error",
            None,
        )
    })?;

    let fingerprint = bs58::encode(&invite.public_key[..8]).into_string();
    let addr = invite.addr.to_string();

    mesh.connect_to_peer(&invite).await.map_err(|e| {
        oai_error(
            StatusCode::BAD_GATEWAY,
            format!("could not connect to peer at {addr}: {e}"),
            "mesh_error",
            None,
        )
    })?;

    Ok(Json(AddPeerResponse {
        connected: true,
        fingerprint,
        addr,
    }))
}

/// Result of a runtime peer removal.
#[derive(Serialize)]
pub struct RemovePeerResponse {
    pub removed: bool,
    pub fingerprint: String,
}

/// Forget a peer at runtime: close its connection and drop it from
/// `peers.json` so it is not reconnected on restart. The counterpart to
/// `add_peer`, addressed by the fingerprint shown in `/v1/status`.
pub async fn remove_peer(
    State(state): State<AppState>,
    Path(fingerprint): Path<String>,
) -> Result<Json<RemovePeerResponse>, OaiErrorResponse> {
    let Some(mesh) = state.mesh.as_ref() else {
        return Err(oai_error(
            StatusCode::BAD_REQUEST,
            "mesh is not enabled on this node; no peers to remove",
            "invalid_request_error",
            None,
        ));
    };

    match mesh.remove_peer_by_fingerprint(&fingerprint).await {
        Some(_) => Ok(Json(RemovePeerResponse {
            removed: true,
            fingerprint,
        })),
        None => Err(oai_error(
            StatusCode::NOT_FOUND,
            format!("no active or saved peer with fingerprint '{fingerprint}'"),
            "not_found",
            None,
        )),
    }
}

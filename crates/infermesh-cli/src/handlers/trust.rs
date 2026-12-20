use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use infermesh_core::trust::TrustPolicy;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::handlers::common::{OaiErrorResponse, oai_error};
use crate::proxy::{AppState, OaiJson};

/// `GET /v1/trust`: the node's live per-peer authorization policy. This is the
/// same policy the relay enforces on inbound requests (the browser-console
/// equivalent of `infermesh trust show`).
pub async fn get_trust(State(state): State<AppState>) -> Result<Json<TrustView>, OaiErrorResponse> {
    let mesh = mesh_or_err(&state)?;
    Ok(Json(view(mesh).await))
}

/// The trust policy as served: the policy itself, unchanged at the top level,
/// plus `peers`, which says who each grant's key belongs to.
///
/// A grant stores a 64-hex public key. Everything else identifies a peer by
/// its short fingerprint and node name, so on its own a grant could not be
/// matched to a peer by eye.
#[derive(Serialize)]
pub struct TrustView {
    #[serde(flatten)]
    pub policy: TrustPolicy,
    pub peers: Vec<GrantPeer>,
}

/// Identity of one granted key, in the terms the rest of the API uses.
#[derive(Serialize)]
pub struct GrantPeer {
    /// The grant's `peer` value, to join on.
    pub peer: String,
    /// First 8 bytes of the key, base58: the handle `/v1/status` and
    /// `infermesh peers list` show.
    pub fingerprint: String,
    /// Name the peer advertises, when it is connected right now.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_name: Option<String>,
}

async fn view(mesh: &Arc<infermesh_net::mesh::Mesh>) -> TrustView {
    let policy = (*mesh.trust_policy()).clone();
    let connected = mesh.connected_peers().await;
    let peers = policy
        .grants
        .iter()
        // A grant whose key is not valid hex (a hand-edited file) has no
        // fingerprint to show; it is still listed in `grants` as written.
        .filter_map(|g| {
            let key = infermesh_core::trust::hex_decode_32(&g.peer)?;
            let fingerprint = bs58::encode(&key[..8]).into_string();
            let node_name = connected
                .iter()
                .find(|p| p.fingerprint == fingerprint)
                .map(|p| p.node_name.clone());
            Some(GrantPeer {
                peer: g.peer.clone(),
                fingerprint,
                node_name,
            })
        })
        .collect();
    TrustView { policy, peers }
}

/// One edit to the trust policy, tagged by `action`. Mirrors the
/// `infermesh trust` subcommands so the CLI and console stay in lockstep.
#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum TrustEdit {
    /// Allow or deny peers that have no explicit grant.
    SetDefault { allow: bool },
    /// Revoke a peer (deny-all), addressed by 64-hex public key.
    Revoke { peer: String },
    /// Delete a peer's entry, returning it to the default. Unlike `Revoke`
    /// this leaves nothing behind.
    Remove { peer: String },
    /// Grant a peer access to one or more model globs.
    Add {
        peer: String,
        models: Vec<String>,
        #[serde(default)]
        rate: Option<u32>,
        #[serde(default)]
        expires_hours: Option<u64>,
        #[serde(default)]
        note: Option<String>,
        /// Also let the peer ask this node to download the granted models.
        #[serde(default)]
        allow_pull: bool,
    },
}

/// `POST /v1/trust`: apply one edit and return the updated policy. The change
/// is persisted to `trust.toml` and takes effect on the next relay without a
/// restart.
pub async fn edit_trust(
    State(state): State<AppState>,
    OaiJson(edit): OaiJson<TrustEdit>,
) -> Result<Json<TrustView>, OaiErrorResponse> {
    let mesh = mesh_or_err(&state)?;
    let mut policy = (*mesh.trust_policy()).clone();

    match edit {
        TrustEdit::SetDefault { allow } => policy.default_allow = allow,
        TrustEdit::Revoke { peer } => policy.revoke_peer(&peer).map_err(bad_request)?,
        TrustEdit::Remove { peer } => {
            // Reported rather than accepted: a caller who mistyped a key
            // should not be told the peer was returned to the default.
            if !policy.remove_grant(&peer).map_err(bad_request)? {
                return Err(oai_error(
                    StatusCode::NOT_FOUND,
                    "no trust entry for that peer; it is already judged by the default",
                    "invalid_request_error",
                    None,
                ));
            }
        }
        TrustEdit::Add {
            peer,
            models,
            rate,
            expires_hours,
            note,
            allow_pull,
        } => {
            if models.is_empty() {
                return Err(bad_request(
                    "a grant needs at least one model glob".to_string(),
                ));
            }
            // Checked: an enormous value wrapped to a time in the past and
            // stored a grant that had already expired.
            let expires_at = match expires_hours {
                None => None,
                Some(h) => Some(
                    h.checked_mul(3600)
                        .and_then(|secs| now_secs().checked_add(secs))
                        .ok_or_else(|| bad_request("expires_hours is too large".to_string()))?,
                ),
            };
            policy
                .upsert_grant(&peer, models, rate, expires_at, note, allow_pull)
                .map_err(bad_request)?;
        }
    }

    mesh.set_and_save_trust_policy(policy).map_err(|e| {
        oai_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to persist trust policy: {e}"),
            "internal_error",
            None,
        )
    })?;

    // What each peer may use just changed, so what each peer is told has to
    // change with it. Sends only to peers whose advertisement differs.
    mesh.broadcast_capabilities_if_changed().await;

    Ok(Json(view(mesh).await))
}

fn mesh_or_err(state: &AppState) -> Result<&Arc<infermesh_net::mesh::Mesh>, OaiErrorResponse> {
    state.mesh.as_ref().ok_or_else(|| {
        oai_error(
            StatusCode::BAD_REQUEST,
            "mesh is not enabled on this node; no trust policy to manage",
            "invalid_request_error",
            None,
        )
    })
}

fn bad_request(msg: String) -> OaiErrorResponse {
    oai_error(StatusCode::BAD_REQUEST, msg, "invalid_request_error", None)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

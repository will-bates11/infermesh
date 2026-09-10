use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use infermesh_core::trust::TrustPolicy;
use serde::Deserialize;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::handlers::common::{OaiErrorResponse, oai_error};
use crate::proxy::{AppState, OaiJson};

/// `GET /v1/trust`: the node's live per-peer authorization policy. This is the
/// same policy the relay enforces on inbound requests (the browser-console
/// equivalent of `infermesh trust show`).
pub async fn get_trust(
    State(state): State<AppState>,
) -> Result<Json<TrustPolicy>, OaiErrorResponse> {
    let mesh = mesh_or_err(&state)?;
    Ok(Json((*mesh.trust_policy()).clone()))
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
    },
}

/// `POST /v1/trust`: apply one edit and return the updated policy. The change
/// is persisted to `trust.toml` and takes effect on the next relay without a
/// restart.
pub async fn edit_trust(
    State(state): State<AppState>,
    OaiJson(edit): OaiJson<TrustEdit>,
) -> Result<Json<TrustPolicy>, OaiErrorResponse> {
    let mesh = mesh_or_err(&state)?;
    let mut policy = (*mesh.trust_policy()).clone();

    match edit {
        TrustEdit::SetDefault { allow } => policy.default_allow = allow,
        TrustEdit::Revoke { peer } => policy.revoke_peer(&peer).map_err(bad_request)?,
        TrustEdit::Add {
            peer,
            models,
            rate,
            expires_hours,
            note,
        } => {
            if models.is_empty() {
                return Err(bad_request(
                    "a grant needs at least one model glob".to_string(),
                ));
            }
            let expires_at = expires_hours.map(|h| now_secs() + h * 3600);
            policy
                .upsert_grant(&peer, models, rate, expires_at, note)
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

    Ok(Json((*mesh.trust_policy()).clone()))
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

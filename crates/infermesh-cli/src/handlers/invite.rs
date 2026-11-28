use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use infermesh_crypto::invite::InviteData;
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::handlers::common::{OaiErrorResponse, oai_error};
use crate::proxy::{AppState, OaiJson};

/// Request body for `POST /v1/invite`. Both fields are optional; send `{}`
/// for a one-hour invite advertising this node's mesh endpoint.
#[derive(Deserialize, Default)]
pub struct CreateInviteRequest {
    /// Advertised address peers should dial. Defaults to this node's mesh
    /// endpoint (falling back to 127.0.0.1 when bound to a wildcard address).
    #[serde(default)]
    pub addr: Option<String>,
    /// Hours until the invite expires. Defaults to 1.
    #[serde(default)]
    pub expires_hours: Option<u64>,
}

#[derive(Serialize)]
pub struct CreateInviteResponse {
    pub invite: String,
    pub addr: String,
    pub expires_at: u64,
    /// True when `addr` is a loopback address, so the invite only works for
    /// a node on this same machine. The listener binds a wildcard, which does
    /// not say which of the machine's addresses a peer can reach, so the
    /// default cannot do better; the caller has to pass `addr`. Reported so a
    /// client can say so before the code is sent to another machine.
    pub local_only: bool,
}

/// Mint a fresh invite code for this node so an operator can hand it to a
/// peer, the browser-console equivalent of `infermesh invite create`. The code
/// carries this node's public key and the advertised mesh address; a peer
/// redeems it with `infermesh peers add` (or its own console).
pub async fn create_invite(
    State(state): State<AppState>,
    OaiJson(req): OaiJson<CreateInviteRequest>,
) -> Result<Json<CreateInviteResponse>, OaiErrorResponse> {
    let Some(mesh) = state.mesh.as_ref() else {
        return Err(oai_error(
            StatusCode::BAD_REQUEST,
            "mesh is not enabled on this node; nothing to invite to",
            "invalid_request_error",
            None,
        ));
    };

    let advertise: SocketAddr = match &req.addr {
        Some(a) => a.parse().map_err(|_| {
            oai_error(
                StatusCode::BAD_REQUEST,
                format!("invalid address '{a}'; use ip:port"),
                "invalid_request_error",
                None,
            )
        })?,
        None => {
            let local = mesh.local_addr();
            // A wildcard bind (0.0.0.0 / ::) is not dialable; advertise
            // loopback on the actual mesh port so the code works locally and
            // the operator can override for a routable address.
            if local.ip().is_unspecified() {
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), local.port())
            } else {
                local
            }
        }
    };

    let expires_hours = req.expires_hours.unwrap_or(1);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let expires_at =
        infermesh_crypto::invite::expiry_from_hours(now, expires_hours).map_err(|e| {
            oai_error(
                StatusCode::BAD_REQUEST,
                e.to_string(),
                "invalid_request_error",
                None,
            )
        })?;

    let invite = InviteData {
        addr: advertise,
        public_key: mesh.identity().public_key_bytes(),
        expires_at: Some(expires_at),
        via_rendezvous: false,
    };
    let code = invite.encode().map_err(|e| {
        oai_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("failed to encode invite: {e}"),
            "internal_error",
            None,
        )
    })?;

    Ok(Json(CreateInviteResponse {
        invite: code,
        addr: advertise.to_string(),
        expires_at,
        local_only: advertise.ip().is_loopback(),
    }))
}

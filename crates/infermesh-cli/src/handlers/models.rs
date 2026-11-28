use std::collections::BTreeMap;

use axum::extract::State;
use axum::http::StatusCode;
use axum::{Extension, Json};
use infermesh_core::capability::ModelCapability;
use infermesh_core::openai_types::{Model, ModelProvenance};
use infermesh_core::translate::ollama_models_to_openai;

use crate::auth::CallerId;
use crate::handlers::common::{OaiErrorResponse, oai_error};
use crate::proxy::AppState;

/// Fold one model's capability metadata into a provenance entry: fill the
/// first-seen size/quant/family and union the capability list.
fn merge_meta(entry: &mut ModelProvenance, cap: &ModelCapability) {
    if entry.parameter_size.is_none() {
        entry.parameter_size = cap.parameter_size.clone();
    }
    if entry.quantization.is_none() {
        entry.quantization = cap.quantization.clone();
    }
    if entry.family.is_none() {
        entry.family = cap.family.clone();
    }
    if entry.context_length.is_none() {
        entry.context_length = cap.context_length;
    }
    for c in &cap.capabilities {
        if !entry.capabilities.contains(c) {
            entry.capabilities.push(c.clone());
        }
    }
}

pub async fn list_models(
    State(state): State<AppState>,
    Extension(caller): Extension<CallerId>,
) -> Result<Json<serde_json::Value>, OaiErrorResponse> {
    let response = build_listing(&state, caller).await?;
    serde_json::to_value(response).map(Json).map_err(|e| {
        oai_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to serialize response: {e}"),
            "internal_error",
            None,
        )
    })
}

/// `GET /v1/models/{id}`: one entry from the listing.
///
/// Part of the OpenAI models API (`client.models.retrieve(id)`), which some
/// clients call to check a configured model name before first use. Served
/// from the same catalog as the list, so the two cannot disagree, and with
/// the same scope rules about naming peers.
pub async fn get_model(
    State(state): State<AppState>,
    Extension(caller): Extension<CallerId>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Result<Json<Model>, OaiErrorResponse> {
    let listing = build_listing(&state, caller).await?;
    listing
        .data
        .into_iter()
        .find(|m| m.id == id)
        .map(Json)
        .ok_or_else(|| {
            oai_error(
                StatusCode::NOT_FOUND,
                format!("Model '{id}' not available locally or on mesh"),
                crate::handlers::common::MODEL_NOT_FOUND,
                None,
            )
        })
}

/// The model catalog for `caller`: local models, then mesh models, each with
/// its provenance attached.
async fn build_listing(
    state: &AppState,
    caller: CallerId,
) -> Result<infermesh_core::openai_types::ModelsResponse, OaiErrorResponse> {
    let backend_result = state.backend.list_models().await;
    // An inference-scoped key learns that a model is on the mesh, not which
    // node serves it. Peer names are topology, and the reduced /v1/status
    // withholds them for the same reason; naming them here would hand them
    // back through the other door.
    let name_peers = state.auth.is_admin(caller);

    // Build a catalog keyed by model id: which nodes serve it and the merged
    // capability metadata. A model available both locally and on a peer lists
    // both providers.
    let mut catalog: BTreeMap<String, ModelProvenance> = BTreeMap::new();

    if let Ok(tags) = &backend_result {
        for m in &tags.models {
            let mut cap = ModelCapability::from_ollama_model(m);
            // /api/tags omits context length; fill it from the backend's cache
            // (populated at startup, so this is a cheap lookup here).
            cap.context_length = state.backend.context_length(&m.name).await;
            let entry = catalog.entry(m.name.clone()).or_default();
            entry.providers.push("local".to_string());
            merge_meta(entry, &cap);
        }
    }
    if let Some(mesh) = &state.mesh {
        for (node, cap) in mesh.mesh_models_detailed().await {
            let entry = catalog.entry(cap.name.clone()).or_default();
            let provider = if name_peers {
                format!("mesh:{node}")
            } else {
                "mesh".to_string()
            };
            if !entry.providers.contains(&provider) {
                entry.providers.push(provider);
            }
            merge_meta(entry, &cap);
        }

        // Models no peer serves directly but one can reach on our behalf.
        // Listed only when nothing closer offers the model: a peer's reachable
        // set includes what we told it about and what our other peers serve,
        // and those are already in the catalog as "local" or "mesh:<node>".
        // The provider reads "via:<node>", naming the next hop rather than
        // claiming that node holds the model. No metadata is attached because
        // the reachable advertisement carries only the name.
        let direct: std::collections::BTreeSet<String> = catalog.keys().cloned().collect();
        for (node, model) in mesh.mesh_models_reachable().await {
            if direct.contains(&model) {
                continue;
            }
            let provider = if name_peers {
                format!("via:{node}")
            } else {
                "mesh".to_string()
            };
            let entry = catalog.entry(model).or_default();
            if !entry.providers.contains(&provider) {
                entry.providers.push(provider);
            }
        }
    }

    // If the local backend is unreachable and nothing is available anywhere,
    // tell the client the service is degraded rather than returning an empty
    // list that looks healthy.
    if backend_result.is_err() && catalog.is_empty() {
        return Err(oai_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "local backend is unreachable and no mesh models are available",
            "service_unavailable",
            None,
        ));
    }

    // Start from the OpenAI listing of local models (preserves their `created`
    // timestamps and `owned_by: "ollama"`), then add mesh-only models.
    let mut response = match &backend_result {
        Ok(tags) => ollama_models_to_openai(tags),
        Err(_) => infermesh_core::openai_types::ModelsResponse {
            object: "list".to_string(),
            data: Vec::new(),
        },
    };
    for (id, prov) in &catalog {
        if !response.data.iter().any(|m| &m.id == id) {
            response.data.push(Model {
                id: id.clone(),
                object: "model".to_string(),
                created: 0,
                owned_by: prov
                    .providers
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "mesh".to_string()),
                infermesh: None,
            });
        }
    }
    // Attach the merged provenance to every entry.
    for model in &mut response.data {
        model.infermesh = catalog.get(&model.id).cloned();
    }

    Ok(response)
}

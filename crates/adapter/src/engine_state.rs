//! Small helpers that read engine state through the service handle.

use crate::http::HttpService;
use gswiki_engine::model::ModelRegistry;

/// Current lifecycle of the semantic index, resolved against the live provider.
pub fn vector_state(
    service: &HttpService,
    registry: &ModelRegistry,
) -> gswiki_engine::vector::VectorState {
    let provider = registry
        .embedder
        .as_ref()
        .map(|embedder| (embedder.model().to_owned(), embedder.dim()));
    // The read connection is cheap and the closed-over service is cloneable.
    let pool_service = service.clone();
    let mut state = pool_service
        .with_read_store(|store| gswiki_engine::vector::state(store, provider.clone()))
        .unwrap_or_else(|_| gswiki_engine::vector::VectorState {
            lifecycle: gswiki_engine::vector::VectorLifecycle::Disabled,
            provider_model: String::new(),
            provider_dim: 0,
            index_model: None,
            index_dim: None,
            vectors: 0,
            usable: false,
        });
    if provider.is_none() {
        state.lifecycle = gswiki_engine::vector::VectorLifecycle::Disabled;
        state.usable = false;
    }
    state
}

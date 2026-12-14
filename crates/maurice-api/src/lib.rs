//! The panel's API. Generated types and service traits live in [`proto`];
//! the handlers are in [`services`]. Mount with [`router`].

pub mod proto {
    connectrpc::include_generated!();
}

pub mod auth;
pub mod backups;
mod build_plan;
pub mod crypto;
mod deploy_deps;
mod deploy_plan;
pub mod edge;
pub mod exec;
mod image_gc;
pub mod model_map;
mod secret_gc;
pub mod services;
pub mod settle;
mod ui;
pub mod variables;

use std::sync::Arc;

/// Build the Connect router with every service registered.
pub fn router(state: Arc<services::State>) -> connectrpc::Router {
    connectrpc::Router::new()
        .add_service(Arc::new(services::WorkspacesSvc {
            state: state.clone(),
        }))
        .add_service(Arc::new(services::ServicesSvc {
            state: state.clone(),
        }))
        .add_service(Arc::new(services::SecretsSvc {
            state: state.clone(),
        }))
        .add_service(Arc::new(services::ProjectsSvc {
            state: state.clone(),
        }))
        .add_service(Arc::new(services::PlansSvc {
            state: state.clone(),
        }))
        .add_service(Arc::new(auth::AuthSvc {
            state: state.clone(),
        }))
        .add_service(Arc::new(edge::EdgeSvc {
            state: state.clone(),
        }))
        .add_service(Arc::new(variables::VariablesSvc {
            state: state.clone(),
        }))
        .add_service(Arc::new(backups::BackupsSvc { state }))
}

/// Full axum application: Connect RPCs, a plain health route and the embedded SPA.
///
/// Connect methods live under `/maurice.v1.<Service>/<Method>`; everything else
/// is answered by the SPA (its assets, or `index.html` for client-side routes).
pub fn app(state: Arc<services::State>) -> axum::Router {
    let connect = router(state).into_axum_service();
    axum::Router::new()
        .route("/healthz", axum::routing::get(|| async { "ok" }))
        .route(
            "/maurice.v1.{service}/{method}",
            axum::routing::any_service(connect),
        )
        .fallback(ui::serve)
        .layer(tower_http::trace::TraceLayer::new_for_http())
}

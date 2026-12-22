//! Who may use the app: the addresses on this hostname's Access policy.
//!
//! Cloudflare Access authenticates every request at the edge and passes the
//! address on in a header. The NetworkPolicy in the homelab repo admits only
//! cloudflared to the app's port, which is what makes that header worth
//! believing. Checking it here covers what Access cannot: the application
//! being removed from the hostname, when the header stops arriving, and
//! someone taken off the policy whose session has not yet expired.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::Response;
use homelab::access::{self, Allowlist};

/// Refuses any request without an Access identity on the allowlist. The
/// address is never logged: these lines go to Loki.
pub async fn authenticate(
    State(allow): State<Arc<Allowlist>>,
    req: Request,
    next: Next,
) -> Response {
    let Some(email) = access::email(req.headers(), allow.dev_user()) else {
        tracing::error!(
            header = access::EMAIL_HEADER,
            "no Access header and no --dev-user configured"
        );
        return homelab::http::error(StatusCode::FORBIDDEN, "not authenticated");
    };
    if !allow.admits(&email) {
        tracing::warn!("refusing a caller who is not on this hostname's allowlist");
        return homelab::http::error(StatusCode::FORBIDDEN, "not on this app's allowlist");
    }
    next.run(req).await
}

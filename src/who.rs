//! Who is asking, and whose lifters they may use.
//!
//! The page is public, and works without an account: a visitor's plans then
//! stay in their browser and never reach this server. Everything the server
//! holds belongs to an account (accounts.jchevertonwynne.uk), so every route
//! that reads or changes it is behind [`require`], and the rest of this file
//! says what someone may do to somebody else's.
//!
//! Nothing here reads the Cloudflare Access header. With no Access in front of
//! the hostname it is whatever the visitor sent.
//!
//! No route needs a check on where a request came from. Everything that
//! changes something is a PUT or a DELETE, which another site's page cannot
//! send without this server agreeing to it first, and it agrees to nothing.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use homelab::account::{Accounts, Caller, Manifest, Role};
use serde_json::json;

use crate::plans::Store;
use crate::push::Push;

pub const READ: &str = "plans:read";
pub const EDIT: &str = "plans:edit";

/// What this app tells accounts about itself: what a lifter can offer
/// someone. Unlike a coach who only looks at weigh-ins, one here sets the
/// plans up.
pub fn manifest() -> Manifest {
    let role = |label: &str, can: &[&str]| Role {
        label: label.into(),
        can: can.iter().map(|c| c.to_string()).collect(),
    };
    Manifest {
        label: "Warm-ups".into(),
        roles: [
            ("coach".to_string(), role("Coach (can edit)", &[READ, EDIT])),
            ("viewer".to_string(), role("Viewer (read only)", &[READ])),
        ]
        .into(),
        ..Default::default()
    }
}

#[derive(Clone)]
pub enum Who {
    Accounts {
        accounts: Accounts,
        /// The accounts site, for the page to link to.
        site: Arc<str>,
    },
    /// --no-accounts: everybody is signed out.
    Nobody,
    /// Whoever the x-test-user header names among these.
    #[cfg(test)]
    Test(Arc<Vec<Caller>>),
}

impl Who {
    pub async fn caller(&self, headers: &HeaderMap) -> anyhow::Result<Option<Caller>> {
        match self {
            Who::Accounts { accounts, .. } => accounts.caller(headers).await,
            Who::Nobody => Ok(None),
            #[cfg(test)]
            Who::Test(callers) => match headers.get("x-test-user") {
                Some(id) if id == "accounts-is-down" => anyhow::bail!("down"),
                id => Ok(callers
                    .iter()
                    .find(|c| id.is_some_and(|id| id == c.account.id.as_str()))
                    .cloned()),
            },
        }
    }

    /// For a visitor who is signed in to accounts but not here: signs them in
    /// here too, and brings them back to `next`. The page is for anyone, so
    /// when accounts cannot be asked they just get it.
    pub async fn sign_in_quietly(&self, headers: &HeaderMap, next: &str) -> Option<Response> {
        let Who::Accounts { accounts, .. } = self else {
            return None;
        };
        // First, since it is what asks nobody anything.
        let res = accounts.sign_in_quietly(headers, next)?;
        match accounts.caller(headers).await {
            Ok(None) => Some(res),
            _ => None,
        }
    }

    /// Whether `account` may still see `owner`'s plans, for the reminders,
    /// which go out with nobody asking.
    pub async fn may_read(&self, account: &str, owner: &str) -> anyhow::Result<bool> {
        // Without asking: a lifter's own reminders must not stop because
        // accounts is down on the day of the meet.
        if account == owner {
            return Ok(true);
        }
        match self {
            Who::Accounts { accounts, .. } => accounts.allows(account, READ, owner).await,
            Who::Nobody => Ok(false),
            #[cfg(test)]
            Who::Test(callers) => Ok(callers
                .iter()
                .any(|c| c.account.id == account && c.can(READ, owner))),
        }
    }
}

fn refuse(status: StatusCode, msg: &'static str) -> Response {
    (status, Json(json!({ "error": msg }))).into_response()
}

#[derive(Clone)]
pub struct Gate {
    pub who: Who,
    pub store: Store,
    pub push: Push,
}

/// Refuses a request from nobody, and gives the rest their [`Caller`].
pub async fn require(State(gate): State<Gate>, mut req: Request, next: Next) -> Response {
    let caller = match gate.who.caller(req.headers()).await {
        Ok(Some(caller)) => caller,
        Ok(None) => return refuse(StatusCode::UNAUTHORIZED, "signed out"),
        Err(err) => return unknown(err),
    };
    // What was saved before there were accounts is the owner's.
    if caller.owner && gate.store.claim(&caller.account.id) {
        gate.push.claim(&caller.account.id);
        tracing::info!("the owner has claimed the plans from before accounts");
    }
    req.extensions_mut().insert(caller);
    next.run(req).await
}

/// Not "signed out": a page told that would show an empty list.
fn unknown(err: anyhow::Error) -> Response {
    tracing::error!(error = format!("{err:#}"), "who is calling");
    refuse(
        StatusCode::SERVICE_UNAVAILABLE,
        "accounts can't be reached just now",
    )
}

/// What the page asks first: whether to keep plans here or on the phone.
pub async fn me(State(who): State<Who>, headers: HeaderMap) -> Response {
    let site = match &who {
        Who::Accounts { site, .. } => Some(site.to_string()),
        _ => None,
    };
    match who.caller(&headers).await {
        Ok(caller) => Json(json!({
            "account": caller.map(|c| json!({ "id": c.account.id, "name": c.account.name })),
            // Null when there is nothing to sign in to.
            "accounts": site,
        }))
        .into_response(),
        Err(err) => unknown(err),
    }
}

/// Whether `caller` may use `owner`'s lifters for `permission`, or the refusal.
/// Someone who may not even look is told what they would be for an account
/// that does not exist.
pub fn check(caller: &Caller, permission: &str, owner: &str) -> Result<(), Response> {
    if caller.can(permission, owner) {
        Ok(())
    } else if caller.can(READ, owner) {
        Err(refuse(
            StatusCode::FORBIDDEN,
            "you can look at these plans but not change them",
        ))
    } else {
        Err(refuse(StatusCode::NOT_FOUND, "no such lifter"))
    }
}

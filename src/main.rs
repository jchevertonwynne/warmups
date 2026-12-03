//! A powerlifting warm-up timer, served at pl.jchevertonwynne.uk.
//!
//! The app is three static files compiled into the binary; all the timing
//! logic runs in the browser (static/app.js) and the lifter's list is kept in
//! their own localStorage. The server holds nothing, so it is stateless and
//! the rest of this file is the shape the cluster expects.

use std::net::SocketAddr;

use axum::Router;
use axum::http::header;
use axum::response::IntoResponse;
use axum::routing::get;
use clap::Parser;

/// What this app calls itself to Tempo, Pyroscope and the homelab dashboard.
/// Read from Cargo.toml rather than written out, because scripts/create-app.sh
/// renames the package when it creates an app from this template: a literal
/// would be left saying "app", and that failure is silent — one mislabelled
/// service in Tempo, indistinguishable from every other app never renamed.
const SERVICE: &str = env!("CARGO_PKG_NAME");

#[derive(Parser)]
struct Args {
    /// Address to listen on.
    #[arg(long, default_value = "0.0.0.0:8080")]
    addr: SocketAddr,
    /// host:port of an OTLP/gRPC trace collector; tracing is off when empty.
    #[arg(long, default_value = "")]
    otel_endpoint: String,
    /// Address for the pprof endpoints. Never expose it outside the cluster.
    #[arg(long, default_value = "0.0.0.0:6060")]
    pprof_addr: SocketAddr,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    // First, so that everything after it — including why the app is giving
    // up, if it does — is a JSON line in Loki.
    let tracing = homelab::init(SERVICE, &args.otel_endpoint)?;
    homelab::profiling::spawn(args.pprof_addr);
    let served = homelab::serve::run(args.addr, app()).await;
    // Once the server has drained, so the last batch of spans is delivered.
    tracing.shutdown().await;
    served
}

/// Every route goes in before `instrument`, which only wraps the routes that
/// exist when it runs: one added after it is served, but never counted or
/// traced.
fn app() -> Router {
    homelab::http::instrument(
        Router::new()
            .route("/healthz", get(healthz))
            .route("/", get(index))
            .route("/app.js", get(script))
            .route("/style.css", get(stylesheet))
            .route("/metrics", get(homelab::metrics::handler)),
    )
}

/// What the readiness and liveness probes hit. Keep it cheap and free of
/// dependencies: it runs several times a minute forever, so anything expensive
/// here is expensive permanently, and a failing database should surface as a
/// 500 on a real request rather than as a restart loop.
async fn healthz() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        "ok\n",
    )
}

/// Scripts and styles only from this origin, so nothing inline runs even if
/// something user-typed ever reached the DOM as markup. The page never fetches
/// anything, hence connect-src 'none'.
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
                   img-src 'self'; connect-src 'none'; base-uri 'none'; \
                   form-action 'none'; frame-ancestors 'none'";

/// no-cache rather than no-store: the browser keeps a copy but revalidates,
/// so a deploy is picked up on the next load and nothing stale is pinned.
fn asset(content_type: &'static str, body: &'static str) -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "no-cache"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::CONTENT_SECURITY_POLICY, CSP),
        ],
        body,
    )
}

async fn index() -> impl IntoResponse {
    asset(
        "text/html; charset=utf-8",
        include_str!("../static/index.html"),
    )
}

async fn script() -> impl IntoResponse {
    asset(
        "text/javascript; charset=utf-8",
        include_str!("../static/app.js"),
    )
}

async fn stylesheet() -> impl IntoResponse {
    asset(
        "text/css; charset=utf-8",
        include_str!("../static/style.css"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::extract::Request;
    use axum::http::StatusCode;
    use http_body_util::BodyExt as _;
    use tower::ServiceExt as _;

    async fn get(path: &str) -> (StatusCode, String) {
        let req = Request::builder().uri(path).body(Body::empty()).unwrap();
        let res = app().oneshot(req).await.unwrap();
        let status = res.status();
        let body = res.into_body().collect().await.unwrap().to_bytes();
        (status, String::from_utf8(body.to_vec()).unwrap())
    }

    // The probes depend on this, so it is worth a test even though it is
    // three lines: a /healthz that starts failing takes the pod down.
    #[tokio::test]
    async fn healthz_is_ok() {
        assert_eq!(get("/healthz").await, (StatusCode::OK, "ok\n".into()));
    }

    #[tokio::test]
    async fn serves_the_page_and_its_assets() {
        let (status, body) = get("/").await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.contains(r#"<script src="/app.js""#));
        assert!(body.contains(r#"href="/style.css""#));
        assert_eq!(get("/app.js").await.0, StatusCode::OK);
        assert_eq!(get("/style.css").await.0, StatusCode::OK);
        assert_eq!(get("/nope").await.0, StatusCode::NOT_FOUND);
    }

    // The series the dashboard's traffic row reads, one per route.
    #[tokio::test]
    async fn metrics_label_requests_by_route() {
        get("/").await;
        let (_, metrics) = get("/metrics").await;
        let series =
            r#"http_request_duration_seconds_count{method="GET",route="GET /",status="200"}"#;
        assert!(metrics.contains(series), "missing {series} in\n{metrics}");
    }

    // The Deployment that scripts/new-app.sh writes passes these.
    #[test]
    fn takes_its_arguments_as_the_deployment_passes_them() {
        let args = Args::try_parse_from([
            SERVICE,
            "--addr",
            "0.0.0.0:8093",
            "--otel-endpoint",
            "alloy:4317",
        ])
        .unwrap();
        assert_eq!(args.addr, "0.0.0.0:8093".parse().unwrap());
        assert_eq!(args.otel_endpoint, "alloy:4317");
        assert_eq!(args.pprof_addr, "0.0.0.0:6060".parse().unwrap());
    }
}

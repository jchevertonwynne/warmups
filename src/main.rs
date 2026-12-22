//! A powerlifting warm-up timer, served at pl.jchevertonwynne.uk.
//!
//! The page is three static files compiled into the binary, and all the
//! timing logic runs in the browser (static/app.js). The server's one job
//! beyond serving them is the plans: each lifter's warm-ups for squat, bench
//! and deadlift, held in memory so any device can open them (src/plans.rs).
//! With --data-dir they are saved to disk too (src/disk.rs).

mod auth;
mod disk;
mod plans;
mod push;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use clap::Parser;
use homelab::access::Allowlist;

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
    /// Directory to keep plans.json and push.json in, so they survive a
    /// restart. Without it everything is held in memory only.
    #[arg(long)]
    data_dir: Option<std::path::PathBuf>,
    /// Comma-separated addresses this hostname's Cloudflare Access policy
    /// admits; anyone else is refused. Required unless --dev-user is set. Also
    /// read from the environment, so the Deployment can set it before an image
    /// that knows it is running: an unknown flag stops the pod, an unknown
    /// variable does not.
    #[arg(long, env = "ALLOWED_EMAILS", default_value = "")]
    allowed_emails: String,
    /// Email to assume when no Access header is present. Local development only.
    #[arg(long, default_value = "")]
    dev_user: String,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args = Args::parse();
    // First, so that everything after it — including why the app is giving
    // up, if it does — is a JSON line in Loki.
    let tracing = homelab::init(SERVICE, &args.otel_endpoint)?;
    let allow = Allowlist::new(&args.allowed_emails, &args.dev_user);
    // Fatal: an empty list admits everyone, so a pod whose ConfigMap never
    // arrived should crashloop visibly rather than serve.
    allow
        .check()
        .map_err(|e| anyhow::anyhow!("access config: {e}"))?;
    if !allow.dev_user().is_empty() {
        tracing::warn!("--dev-user is set; requests without an Access header are that user");
    }
    homelab::profiling::spawn(args.pprof_addr);
    let (store, push) = match &args.data_dir {
        Some(dir) => {
            let store = plans::Store::open(&dir.join("plans.json"))?;
            let push = push::Push::open(store.clone(), &dir.join("push.json"))?;
            (store, push)
        }
        None => {
            tracing::warn!("no --data-dir: plans and subscriptions are held in memory only");
            let store = plans::Store::default();
            (store.clone(), push::Push::new(store))
        }
    };
    push.clone().spawn();
    let served = homelab::serve::run(args.addr, app(store.clone(), push.clone(), allow)).await;
    // After the last request has been answered, so nothing it saved is lost
    // to the half-second the background save waits for.
    store.flush();
    push.flush();
    // Once the server has drained, so the last batch of spans is delivered.
    tracing.shutdown().await;
    served
}

/// Everything but the probe and the metrics is behind `auth::authenticate`,
/// unknown paths included, so a route added to `pages` or `api` cannot forget
/// it. Every route goes in before `instrument_layered`, which only wraps the
/// routes that exist when it runs: one added after it is served, but never
/// counted or traced.
fn app(store: plans::Store, push: push::Push, allow: Allowlist) -> Router {
    let notifications = Router::new()
        .route("/api/push/key", get(push::key))
        .route("/api/push", put(push::subscribe).delete(push::unsubscribe))
        .with_state(push.clone());
    let api = Router::new()
        .route("/api/lifters", get(plans::list))
        .route(
            "/api/lifters/{name}",
            get(plans::get_lifter)
                .put(plans::put_lifter)
                .delete(plans::delete_lifter),
        )
        .route("/api/lifters/{name}/{lift}", put(plans::put_plan))
        .with_state(store.clone())
        .merge(notifications)
        .layer(DefaultBodyLimit::max(plans::MAX_BODY_BYTES))
        .layer(axum::middleware::map_response(no_store))
        .layer(axum::middleware::map_response_with_state(
            (store.clone(), push),
            with_boot,
        ));
    let pages = Router::new()
        .route("/", get(index))
        .route("/app.js", get(script))
        .route("/style.css", get(stylesheet))
        .route("/sw.js", get(service_worker))
        .route("/manifest.webmanifest", get(manifest))
        .route("/icon.svg", get(icon));
    let private = pages
        .merge(api)
        .fallback(|| async { StatusCode::NOT_FOUND })
        .layer(axum::middleware::from_fn_with_state(
            Arc::new(allow),
            auth::authenticate,
        ));
    let open = Router::new()
        .route("/healthz", get(healthz))
        .route("/metrics", get(homelab::metrics::handler));
    homelab::http::instrument_layered(open, private, &[])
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

/// Plans change under the page's feet, so no cache between it and the server
/// may answer for them.
async fn no_store(mut res: Response) -> Response {
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

/// Which set of plans answered (see plans::Store::boot), and which push key
/// subscriptions must be made against. Pages compare both with what they last
/// saw: a new boot means the server lost its plans and the page should put its
/// copy back; a new push key means its subscription is dead and it should
/// subscribe again.
async fn with_boot(
    axum::extract::State((store, push)): axum::extract::State<(plans::Store, push::Push)>,
    mut res: Response,
) -> Response {
    if let Ok(v) = HeaderValue::from_str(store.boot()) {
        res.headers_mut().insert("x-warmups-boot", v);
    }
    if let Ok(v) = HeaderValue::from_str(push.key_id()) {
        res.headers_mut().insert("x-warmups-push", v);
    }
    res
}

/// Scripts and styles only from this origin, so nothing inline runs even if
/// something user-typed ever reached the DOM as markup. The page fetches only
/// its own API, hence connect-src 'self'.
const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
                   img-src 'self'; connect-src 'self'; worker-src 'self'; \
                   manifest-src 'self'; base-uri 'none'; \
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

/// The service worker that shows notifications while the page is closed or
/// the phone is locked. Served from the root so its scope is the whole site.
async fn service_worker() -> impl IntoResponse {
    asset(
        "text/javascript; charset=utf-8",
        include_str!("../static/sw.js"),
    )
}

/// What makes the page installable, which is what iOS requires before it will
/// show a web page's notifications at all.
async fn manifest() -> impl IntoResponse {
    asset(
        "application/manifest+json",
        include_str!("../static/manifest.webmanifest"),
    )
}

async fn icon() -> impl IntoResponse {
    asset("image/svg+xml", include_str!("../static/icon.svg"))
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
    use http_body_util::BodyExt as _;
    use tower::ServiceExt as _;

    fn test_app(store: plans::Store) -> Router {
        // The dev user stands in for the header, so the tests of everything
        // else need not send one; the refusals have a test of their own.
        app(
            store.clone(),
            push::Push::new(store),
            Allowlist::new("", "dev@x.com"),
        )
    }

    #[tokio::test]
    async fn only_the_allowlist_gets_in() {
        let store = plans::Store::default();
        let app = app(
            store.clone(),
            push::Push::new(store),
            Allowlist::new("me@x.com", ""),
        );
        let status = |method: &'static str, path: &'static str, user: Option<&'static str>| {
            let app = app.clone();
            async move {
                let mut req = Request::builder().method(method).uri(path);
                if let Some(user) = user {
                    req = req.header(homelab::access::EMAIL_HEADER, user);
                }
                let req = req.body(Body::empty()).unwrap();
                app.oneshot(req).await.unwrap().status()
            }
        };
        for (method, path) in [
            ("GET", "/"),
            ("GET", "/app.js"),
            ("GET", "/api/lifters"),
            ("PUT", "/api/lifters/Sam"),
            ("DELETE", "/api/lifters/Sam"),
            ("GET", "/api/push/key"),
            ("GET", "/nope"),
        ] {
            for user in [None, Some(""), Some("other@x.com")] {
                assert_eq!(
                    status(method, path, user).await,
                    StatusCode::FORBIDDEN,
                    "{method} {path} as {user:?}"
                );
            }
        }
        assert_eq!(status("GET", "/", Some("Me@X.com")).await, StatusCode::OK);
        assert_eq!(
            status("PUT", "/api/lifters/Sam", Some("me@x.com")).await,
            StatusCode::OK
        );
        assert_eq!(
            status("GET", "/nope", Some("me@x.com")).await,
            StatusCode::NOT_FOUND
        );
        // The probes and Alloy have no Access session to present.
        assert_eq!(status("GET", "/healthz", None).await, StatusCode::OK);
        assert_eq!(status("GET", "/metrics", None).await, StatusCode::OK);
    }

    async fn get(path: &str) -> (StatusCode, String) {
        let req = Request::builder().uri(path).body(Body::empty()).unwrap();
        let res = test_app(plans::Store::default())
            .oneshot(req)
            .await
            .unwrap();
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

    async fn call(
        app: &Router,
        method: &str,
        path: &str,
        body: Option<&str>,
    ) -> (StatusCode, serde_json::Value) {
        let mut req = Request::builder().method(method).uri(path);
        if body.is_some() {
            req = req.header(header::CONTENT_TYPE, "application/json");
        }
        let req = req
            .body(Body::from(body.unwrap_or_default().to_string()))
            .unwrap();
        let res = app.clone().oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, json)
    }

    const PLAN: &str = r#"{"eta":"10:30","gap":5,"unit":"kg","items":[
        {"kind":"other","text":"Bands","gap":10},
        {"kind":"weight","weight":60,"reps":5}]}"#;

    #[tokio::test]
    async fn a_saved_plan_comes_back_for_any_spelling_of_the_name() {
        let app = test_app(plans::Store::default());
        let (status, saved) = call(&app, "PUT", "/api/lifters/Sam/squat", Some(PLAN)).await;
        assert_eq!(status, StatusCode::OK);
        let rev = saved["rev"].as_u64().unwrap();

        let (status, lifter) = call(&app, "GET", "/api/lifters/%20sam%20", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(lifter["name"], "Sam");
        assert_eq!(lifter["plans"]["squat"]["rev"], rev);
        assert_eq!(lifter["plans"]["squat"]["plan"]["items"][1]["weight"], 60.0);
        assert!(lifter["plans"].get("bench").is_none());

        let (_, all) = call(&app, "GET", "/api/lifters", None).await;
        assert_eq!(
            all,
            serde_json::json!([{"name": "Sam", "lifts": ["squat"]}])
        );

        // Saving again moves the revision on, which is what a second device
        // polls for.
        let (_, again) = call(&app, "PUT", "/api/lifters/sam/squat", Some(PLAN)).await;
        assert!(again["rev"].as_u64().unwrap() > rev);
    }

    #[tokio::test]
    async fn lifters_are_created_and_deleted() {
        let app = test_app(plans::Store::default());
        assert_eq!(
            call(&app, "GET", "/api/lifters/Alex", None).await.0,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            call(&app, "PUT", "/api/lifters/Alex", None).await.0,
            StatusCode::OK
        );
        assert_eq!(
            call(&app, "GET", "/api/lifters/alex", None).await.0,
            StatusCode::OK
        );
        assert_eq!(
            call(&app, "DELETE", "/api/lifters/ALEX", None).await.0,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            call(&app, "GET", "/api/lifters", None).await.1,
            serde_json::json!([])
        );
    }

    // Everything a client can make it hold is capped.
    #[tokio::test]
    async fn refuses_what_it_should_not_hold() {
        let app = test_app(plans::Store::default());
        let put = |path: &'static str, body: String| {
            let app = app.clone();
            async move { call(&app, "PUT", path, Some(&body)).await.0 }
        };
        let plan = |f: &dyn Fn(&mut serde_json::Value)| {
            let mut v: serde_json::Value = serde_json::from_str(PLAN).unwrap();
            f(&mut v);
            v.to_string()
        };
        assert_eq!(
            put("/api/lifters/Sam/overhead", PLAN.into()).await,
            StatusCode::NOT_FOUND
        );
        for bad in [
            plan(&|v| v["eta"] = "25:00".into()),
            plan(&|v| v["eta"] = "9:30".into()),
            plan(&|v| v["gap"] = 0.into()),
            plan(&|v| v["items"][0]["text"] = "x".repeat(81).into()),
            plan(&|v| v["items"] = serde_json::Value::Array(vec![v["items"][1].clone(); 41])),
        ] {
            assert_eq!(
                put("/api/lifters/Sam/squat", bad.clone()).await,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{bad}"
            );
        }
        for bad in [
            plan(&|v| v["attempts"] = serde_json::json!([{"weight": 150}, {}, {}, {}])),
            plan(&|v| v["attempts"] = serde_json::json!([{"weight": 150, "low": 140}])),
            plan(&|v| v["attempts"] = serde_json::json!([{"low": 160, "high": 150}])),
            plan(&|v| {
                v["attempts"] = serde_json::json!([{"weight": 170, "low": 150, "high": 160}])
            }),
        ] {
            assert_eq!(
                put("/api/lifters/Sam/squat", bad.clone()).await,
                StatusCode::UNPROCESSABLE_ENTITY,
                "{bad}"
            );
        }
        let ok = plan(&|v| {
            v["attempts"] = serde_json::json!([
                {"weight": 150},
                {"weight": 157.5, "low": 155, "high": 160},
                {}
            ])
        });
        assert_eq!(put("/api/lifters/Sam/squat", ok).await, StatusCode::OK);
        // Out of the way of the cap on lifters, tested below.
        call(&app, "DELETE", "/api/lifters/Sam", None).await;

        // Not a field the plan has: rejected rather than stored.
        let extra = plan(&|v| v["notes"] = "x".into());
        assert!(put("/api/lifters/Sam/squat", extra).await.is_client_error());
        let huge = format!(r#"{{"pad":"{}"}}"#, "x".repeat(plans::MAX_BODY_BYTES));
        assert_eq!(
            put("/api/lifters/Sam/squat", huge).await,
            StatusCode::PAYLOAD_TOO_LARGE
        );
        let long_name = format!("/api/lifters/{}", "a".repeat(plans::MAX_NAME_CHARS + 1));
        assert_eq!(
            call(&app, "PUT", &long_name, None).await.0,
            StatusCode::BAD_REQUEST
        );

        for i in 0..plans::MAX_LIFTERS {
            let path = format!("/api/lifters/l{i}");
            assert_eq!(call(&app, "PUT", &path, None).await.0, StatusCode::OK);
        }
        assert_eq!(
            call(&app, "PUT", "/api/lifters/one-too-many", None).await.0,
            StatusCode::INSUFFICIENT_STORAGE
        );
        // An existing lifter can still save.
        assert_eq!(
            put("/api/lifters/l0/bench", PLAN.into()).await,
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn api_answers_are_never_cached() {
        let req = Request::builder()
            .uri("/api/lifters")
            .body(Body::empty())
            .unwrap();
        let store = plans::Store::default();
        let res = test_app(store.clone()).oneshot(req).await.unwrap();
        assert_eq!(res.headers()[header::CACHE_CONTROL], "no-store");
        // What lets a page tell a deleted lifter from a restart.
        assert_eq!(res.headers()["x-warmups-boot"], store.boot());
        assert_ne!(plans::Store::default().boot(), store.boot());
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

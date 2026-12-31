//! Phone notifications: "time for your next warm-up", sent as web push.
//!
//! A page cannot do this itself. A phone pauses a page's timers once the
//! screen locks, which is exactly when a lifter wants the reminder, so the
//! server keeps the clock: each subscribed device names one lifter and one
//! lift, and a loop here sends a push when each of that plan's warm-ups is due.
//! The plan is read fresh on every tick, so a coach shifting the ETA on another
//! device moves the notifications with it.
//!
//! With --data-dir, the subscriptions and the VAPID key that every one of them
//! was made with are kept in push.json, so a phone stays subscribed through a
//! restart or a deploy. Without a data directory the key is new on each start
//! and every subscription dies with the process; pages notice the key has
//! changed (the X-Warmups-Push header) and subscribe again. push.json is kept
//! out of the backups: it holds a private key and the browsers' push
//! credentials, and losing it costs only a re-subscribe.
//!
//! The protocol pieces are written out here rather than taken from a web push
//! crate, which would pull in OpenSSL - the one thing the static musl image is
//! arranged to avoid:
//!
//!   - RFC 8292 (VAPID): an ES256 JWT naming the push service, signed with the
//!     key the page subscribed with.
//!   - RFC 8291 + RFC 8188: the payload, encrypted to the browser's key with
//!     ECDH, HKDF and AES-128-GCM in a single aes128gcm record.
//!
//! The server will POST to whatever endpoint a page hands it, so endpoints are
//! restricted to the known push services. Without that this is a relay into
//! the cluster's network for anyone signed in.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes128Gcm, Nonce};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as B64;
use hkdf::Hkdf;
use homelab::account::Caller;
use p256::ecdsa::signature::Signer as _;
use p256::ecdsa::{Signature, SigningKey};
use p256::elliptic_curve::Generate as _;
use p256::elliptic_curve::sec1::ToSec1Point as _;
use p256::{PublicKey, SecretKey};
use serde::{Deserialize, Serialize};
use sha2_push::Sha256;

use crate::disk::{self, Saver};
use crate::plans::{self, Key, Kind, Lift, Plan, Store};
use crate::who::{READ, Who};

pub const MAX_SUBSCRIPTIONS: usize = 500;
const MAX_ENDPOINT_CHARS: usize = 1024;
/// How often the scheduler looks for due warm-ups.
pub const TICK: Duration = Duration::from_secs(5);
/// A notification more than this late (the process was paused, say) is
/// dropped rather than sent: "start 60 kg now" ten minutes late is wrong.
const STALE_MS: i64 = 2 * 60 * 1000;
/// Push services hold an undelivered message this long, then drop it, for
/// the same reason.
const TTL_SECS: u32 = 120;
const MINUTE_MS: i64 = 60 * 1000;
const DAY_MS: i64 = 24 * 60 * MINUTE_MS;

/// The browsers' push services. Chrome and Android use FCM, Firefox uses
/// Mozilla's, Safari and iOS home-screen apps use Apple's, Edge uses WNS.
fn allowed_host(host: &str) -> bool {
    host == "fcm.googleapis.com"
        || host == "updates.push.services.mozilla.com"
        || host.ends_with(".push.apple.com")
        || host.ends_with(".notify.windows.com")
}

/// https://<allowed host>/..., with no port or credentials: the origin the
/// VAPID token is addressed to, or None.
fn endpoint_origin(endpoint: &str) -> Option<String> {
    if endpoint.len() > MAX_ENDPOINT_CHARS {
        return None;
    }
    let rest = endpoint.strip_prefix("https://")?;
    let host = &rest[..rest.find('/')?];
    let ok = !host.is_empty()
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-');
    (ok && allowed_host(host)).then(|| format!("https://{host}"))
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

// ------------------------------------------------------------- the crypto

pub struct Vapid {
    key: SigningKey,
    /// The uncompressed public point, base64url: what the page subscribes
    /// with and what every Authorization header names.
    public: String,
}

impl Vapid {
    pub fn generate() -> Self {
        Self::from_key(SigningKey::generate())
    }

    fn from_key(key: SigningKey) -> Self {
        let point = key.verifying_key().to_sec1_point(false);
        Vapid {
            public: B64.encode(point.as_bytes()),
            key,
        }
    }

    fn private_b64(&self) -> String {
        B64.encode(self.key.to_bytes())
    }

    fn from_private_b64(b64: &str) -> Option<Self> {
        let bytes = B64.decode(b64).ok()?;
        SigningKey::from_slice(&bytes).ok().map(Self::from_key)
    }

    pub fn public(&self) -> &str {
        &self.public
    }

    fn authorization(&self, origin: &str, now_secs: i64) -> String {
        let header = B64.encode(br#"{"typ":"JWT","alg":"ES256"}"#);
        let claims = serde_json::json!({
            "aud": origin,
            "exp": now_secs + 12 * 3600,
            // Who to contact about this sender. A URL rather than an address,
            // so nobody's mailbox is published to every push service.
            "sub": "https://pl.jchevertonwynne.uk/",
        });
        let claims = B64.encode(claims.to_string());
        let signed = format!("{header}.{claims}");
        let sig: Signature = self.key.sign(signed.as_bytes());
        format!(
            "vapid t={signed}.{}, k={}",
            B64.encode(sig.to_bytes()),
            self.public
        )
    }
}

/// The browser's half of a subscription, as `PushSubscription.toJSON()` gives it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Keys {
    pub p256dh: String,
    pub auth: String,
}

struct Receiver {
    public: PublicKey,
    public_bytes: Vec<u8>,
    auth: [u8; 16],
}

impl Receiver {
    fn parse(keys: &Keys) -> Option<Receiver> {
        let public_bytes = B64.decode(keys.p256dh.trim_end_matches('=')).ok()?;
        let public = PublicKey::from_sec1_bytes(&public_bytes).ok()?;
        let auth: [u8; 16] = B64
            .decode(keys.auth.trim_end_matches('='))
            .ok()?
            .try_into()
            .ok()?;
        Some(Receiver {
            public,
            public_bytes,
            auth,
        })
    }
}

/// RFC 8291: one aes128gcm record holding `plaintext`, encrypted to `to`.
fn encrypt(to: &Receiver, plaintext: &[u8]) -> Vec<u8> {
    let mut salt = [0u8; 16];
    getrandom::fill(&mut salt).expect("the system's random source always works");
    encrypt_with(to, plaintext, &SecretKey::generate(), salt)
}

fn encrypt_with(to: &Receiver, plaintext: &[u8], ours: &SecretKey, salt: [u8; 16]) -> Vec<u8> {
    let our_public = ours.public_key().to_sec1_point(false);
    let shared = p256::ecdh::diffie_hellman(ours.to_nonzero_scalar(), to.public.as_affine());

    // The input key material mixes in the subscription's auth secret, so a
    // push service that sees every key exchange still cannot read payloads.
    let mut info = b"WebPush: info\0".to_vec();
    info.extend_from_slice(&to.public_bytes);
    info.extend_from_slice(our_public.as_bytes());
    let mut ikm = [0u8; 32];
    Hkdf::<Sha256>::new(Some(&to.auth), shared.raw_secret_bytes())
        .expand(&info, &mut ikm)
        .expect("32 bytes is a valid HKDF-SHA256 length");

    let prk = Hkdf::<Sha256>::new(Some(&salt), &ikm);
    let mut cek = [0u8; 16];
    let mut nonce = [0u8; 12];
    prk.expand(b"Content-Encoding: aes128gcm\0", &mut cek)
        .expect("valid length");
    prk.expand(b"Content-Encoding: nonce\0", &mut nonce)
        .expect("valid length");

    // 0x02 marks the last (here, only) record; no padding after it.
    let mut record = plaintext.to_vec();
    record.push(2);
    let sealed = Aes128Gcm::new_from_slice(&cek)
        .expect("16-byte key")
        .encrypt(&Nonce::from(nonce), record.as_slice())
        .expect("AES-GCM encryption of an in-memory buffer cannot fail");

    // The aes128gcm header: salt, record size, and our public key as keyid.
    let mut body = Vec::with_capacity(86 + sealed.len());
    body.extend_from_slice(&salt);
    body.extend_from_slice(&4096u32.to_be_bytes());
    body.push(our_public.as_bytes().len() as u8);
    body.extend_from_slice(our_public.as_bytes());
    body.extend_from_slice(&sealed);
    body
}

// ------------------------------------------------------------- the schedule

/// One notification: when, and what it says.
#[derive(Debug, PartialEq)]
pub struct Due {
    pub at_ms: i64,
    pub title: String,
    pub body: String,
}

fn amount(n: f64) -> String {
    if n.fract() == 0.0 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

fn label(item: &plans::Item, unit: plans::Unit) -> String {
    let unit = match unit {
        plans::Unit::Kg => "kg",
        plans::Unit::Lb => "lb",
    };
    match item.kind {
        Kind::Other if item.text.trim().is_empty() => "Warm-up".into(),
        Kind::Other => item.text.trim().into(),
        Kind::Weight => match (item.weight, item.reps) {
            (Some(w), Some(r)) => format!("{} {unit} × {r}", amount(w)),
            (Some(w), None) => format!("{} {unit}", amount(w)),
            (None, Some(r)) => format!("? × {r}"),
            (None, None) => "Weight".into(),
        },
    }
}

fn clock(utc_ms: i64, tz_offset_min: i32) -> String {
    let local = utc_ms + i64::from(tz_offset_min) * MINUTE_MS;
    let mins = local.rem_euclid(DAY_MS) / MINUTE_MS;
    format!("{:02}:{:02}", mins / 60, mins % 60)
}

/// Every notification a plan implies, worked back from the platform exactly
/// as static/app.js does it, so the phone and its notifications agree.
///
/// The ETA is a wall-clock time on the lifter's phone, so the phone's UTC
/// offset comes with the subscription: the pod runs in UTC.
pub fn schedule(name: &str, lift: Lift, plan: &Plan, now_ms: i64, tz_offset_min: i32) -> Vec<Due> {
    let Some((h, m)) = plan.eta.split_once(':') else {
        return vec![];
    };
    let (Ok(h), Ok(m)) = (h.parse::<i64>(), m.parse::<i64>()) else {
        return vec![];
    };
    let offset = i64::from(tz_offset_min) * MINUTE_MS;
    let local_now = now_ms + offset;
    let mut platform = local_now - local_now.rem_euclid(DAY_MS) + (h * 60 + m) * MINUTE_MS;
    // Today, unless that was more than twelve hours ago.
    if local_now - platform > 12 * 60 * MINUTE_MS {
        platform += DAY_MS;
    }
    let platform = platform - offset;

    let mut starts = vec![0i64; plan.items.len()];
    let mut next = platform;
    for (i, item) in plan.items.iter().enumerate().rev() {
        let gap = item.gap.unwrap_or(plan.gap);
        next -= (gap * MINUTE_MS as f64).round() as i64;
        starts[i] = next;
    }

    let attempt = format!("First {} attempt", lift.name());
    let labels: Vec<String> = plan.items.iter().map(|i| label(i, plan.unit)).collect();
    let mut out = Vec::with_capacity(labels.len() + 1);
    for (i, at) in starts.iter().enumerate() {
        let (next_label, next_at) = match labels.get(i + 1) {
            Some(l) => (l.as_str(), starts[i + 1]),
            None => (attempt.as_str(), platform),
        };
        out.push(Due {
            at_ms: *at,
            title: format!("{name}: {}", labels[i]),
            body: format!(
                "Now. Next: {next_label} at {}",
                clock(next_at, tz_offset_min)
            ),
        });
    }
    let opener = plan
        .attempts
        .first()
        .and_then(|a| a.weight.map(|w| (w, a)))
        .map(|(w, a)| {
            let unit = match plan.unit {
                plans::Unit::Kg => "kg",
                plans::Unit::Lb => "lb",
            };
            match (a.low, a.high) {
                (Some(lo), Some(hi)) => format!(
                    " — opener {} {unit} ({}–{})",
                    amount(w),
                    amount(lo),
                    amount(hi)
                ),
                _ => format!(" — opener {} {unit}", amount(w)),
            }
        })
        .unwrap_or_default();
    if let Some(c) = plan.caffeine {
        // Timed from a warm-up if pinned to one that exists, else the platform.
        let pin = plan.caffeine_item.filter(|&i| i < labels.len());
        let (anchor, what) = match pin {
            Some(0) => (starts[0], "you start warming up".to_string()),
            Some(i) => (starts[i], labels[i].clone()),
            None => (platform, format!("your first {} attempt", lift.name())),
        };
        let body = if c == 0.0 {
            match pin {
                Some(0) => format!("Take it now, as you start warming up ({})", labels[0]),
                Some(_) => format!("Take it now, with {what}"),
                None => "Take it now, as you go to the platform".to_string(),
            }
        } else {
            format!(
                "Take it now: {} min before {what} at {}",
                amount(c),
                clock(anchor, tz_offset_min)
            )
        };
        out.push(Due {
            at_ms: anchor - (c * MINUTE_MS as f64).round() as i64,
            title: format!("{name}: caffeine"),
            body,
        });
    }
    out.push(Due {
        at_ms: platform,
        title: format!("{name}: {attempt}"),
        body: format!(
            "On the platform now ({}){opener}",
            clock(platform, tz_offset_min)
        ),
    });
    out
}

// ------------------------------------------------------------ subscriptions

struct Subscription {
    /// As the browser gave them, for push.json; `receiver` is parsed from them.
    keys: Keys,
    receiver: Receiver,
    origin: String,
    /// Whose phone it is. None for one from before there were accounts, until
    /// the owner claims it along with the plans.
    account: Option<String>,
    lifter: Key,
    lift: Lift,
    tz_offset_min: i32,
    /// Everything at or before this has been considered already.
    checked_ms: i64,
}

#[derive(Clone)]
pub struct Push {
    vapid: Arc<Vapid>,
    plans: Store,
    subs: Arc<Mutex<BTreeMap<String, Subscription>>>,
    http: reqwest::Client,
    saver: Arc<OnceLock<Saver>>,
}

/// push.json.
#[derive(Serialize, Deserialize)]
struct File {
    version: u32,
    /// The VAPID private key, base64url. Every subscription below was made
    /// against its public half, so the two only make sense together.
    vapid_key: String,
    subscriptions: Vec<SubFile>,
}

#[derive(Serialize, Deserialize)]
struct SubFile {
    endpoint: String,
    keys: Keys,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account: Option<String>,
    /// The account the lifter belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner: Option<String>,
    lifter: String,
    lift: Lift,
    tz_offset_min: i32,
}

/// A notification ready to send.
pub struct Outgoing {
    /// Whose phone it is for, and whose plan it is about.
    account: Option<String>,
    owner: Option<String>,
    pub endpoint: String,
    origin: String,
    body: Vec<u8>,
}

/// Verifies against Mozilla's roots, compiled into the binary. reqwest would
/// otherwise read the system's store, and a scratch image has none.
fn tls() -> rustls::ClientConfig {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    // Deprecated for lacking post-quantum key exchange, which rustls offers
    // only through aws-lc-rs; Cargo.toml says why this is built on ring.
    #[expect(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .expect("ring supports TLS 1.2 and 1.3")
        .with_root_certificates(roots)
        .with_no_client_auth()
}

impl Push {
    pub fn new(plans: Store) -> Self {
        Self::with_key(plans, Vapid::generate())
    }

    fn with_key(plans: Store, vapid: Vapid) -> Self {
        Push {
            vapid: Arc::new(vapid),
            plans,
            subs: Arc::default(),
            http: reqwest::Client::builder()
                .tls_backend_preconfigured(tls())
                .timeout(Duration::from_secs(15))
                .build()
                .expect("an HTTPS client with compiled-in roots always builds"),
            saver: Arc::default(),
        }
    }

    /// Loads push.json from `path` (or starts with a new key and no
    /// subscriptions) and keeps it up to date from then on.
    pub fn open(plans: Store, path: &std::path::Path) -> anyhow::Result<Self> {
        let push = match disk::read::<File>(path)? {
            Some(file) => {
                let vapid = Vapid::from_private_b64(&file.vapid_key)
                    .ok_or_else(|| anyhow::anyhow!("{}: bad vapid_key", path.display()))?;
                let push = Self::with_key(plans, vapid);
                let now = now_ms();
                let mut subs = push.subs();
                for s in file.subscriptions {
                    let (Some(origin), Some(receiver)) =
                        (endpoint_origin(&s.endpoint), Receiver::parse(&s.keys))
                    else {
                        continue;
                    };
                    // Anything that fell due while the server was down is
                    // past sending; start from now.
                    subs.insert(
                        s.endpoint,
                        Subscription {
                            keys: s.keys,
                            receiver,
                            origin,
                            account: s.account,
                            lifter: Key {
                                owner: s.owner,
                                name: s.lifter,
                            },
                            lift: s.lift,
                            tz_offset_min: s.tz_offset_min,
                            checked_ms: now,
                        },
                    );
                }
                tracing::info!(subscriptions = subs.len(), "loaded push subscriptions");
                drop(subs);
                push
            }
            None => Self::new(plans),
        };
        let snap = push.clone();
        let saver = Saver::start(path.to_path_buf(), "push subscriptions", move || {
            snap.snapshot()
        })?;
        let _ = push.saver.set(saver);
        Ok(push)
    }

    fn snapshot(&self) -> Vec<u8> {
        let file = File {
            version: 1,
            vapid_key: self.vapid.private_b64(),
            subscriptions: self
                .subs()
                .iter()
                .map(|(endpoint, s)| SubFile {
                    endpoint: endpoint.clone(),
                    keys: s.keys.clone(),
                    account: s.account.clone(),
                    owner: s.lifter.owner.clone(),
                    lifter: s.lifter.name.clone(),
                    lift: s.lift,
                    tz_offset_min: s.tz_offset_min,
                })
                .collect(),
        };
        serde_json::to_vec_pretty(&file).expect("subscriptions always serialize")
    }

    fn changed(&self) {
        if let Some(s) = self.saver.get() {
            s.changed();
        }
    }

    pub fn flush(&self) {
        if let Some(s) = self.saver.get()
            && let Err(e) = s.save_now()
        {
            tracing::error!(error = %e, "could not save push subscriptions on shutdown");
        }
    }

    /// Short and stable: what the page compares to know whether its
    /// subscription was made against this server's current key.
    pub fn key_id(&self) -> &str {
        &self.vapid.public()[..16]
    }

    fn subs(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Subscription>> {
        self.subs.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Gives `account` the phones from before there were accounts, as
    /// `Store::claim` gives it the plans they follow.
    pub fn claim(&self, account: &str) {
        for sub in self.subs().values_mut() {
            if sub.account.is_none() {
                sub.account = Some(account.to_string());
                sub.lifter.owner = Some(account.to_string());
            }
        }
        self.changed();
    }

    /// Drops the phones of these accounts, which have been deleted, and those
    /// following their lifters.
    pub fn forget(&self, accounts: &[String]) {
        let gone = |id: &Option<String>| id.as_ref().is_some_and(|id| accounts.contains(id));
        let mut subs = self.subs();
        let before = subs.len();
        subs.retain(|_, sub| !gone(&sub.account) && !gone(&sub.lifter.owner));
        let any = subs.len() < before;
        drop(subs);
        if any {
            self.changed();
        }
    }

    fn payload(sub: &Subscription, endpoint: &str, title: &str, body: &str) -> Outgoing {
        let msg = serde_json::json!({
            "title": title,
            "body": body,
            // One tag per lifter: each reminder replaces the last rather than
            // stacking up a pile of stale ones.
            "tag": format!("warmups-{}-{}", sub.lifter.owner.as_deref().unwrap_or_default(), sub.lifter.name),
            "url": format!(
                "/?account={}&lifter={}&lift={}",
                encode(sub.lifter.owner.as_deref().unwrap_or_default()),
                encode(&sub.lifter.name),
                sub.lift.name()
            ),
        });
        Outgoing {
            endpoint: endpoint.to_string(),
            origin: sub.origin.clone(),
            account: sub.account.clone(),
            owner: sub.lifter.owner.clone(),
            body: encrypt(&sub.receiver, msg.to_string().as_bytes()),
        }
    }

    /// Everything that has come due since the last call, and moves every
    /// subscription's clock on to `now`.
    pub fn due(&self, now: i64) -> Vec<Outgoing> {
        let mut out = vec![];
        for (endpoint, sub) in self.subs().iter_mut() {
            let since = sub.checked_ms;
            sub.checked_ms = now;
            let Some((name, plan)) = self.plans.plan(&sub.lifter, sub.lift) else {
                continue;
            };
            for d in schedule(&name, sub.lift, &plan, now, sub.tz_offset_min) {
                if d.at_ms > since && d.at_ms <= now && now - d.at_ms <= STALE_MS {
                    out.push(Self::payload(sub, endpoint, &d.title, &d.body));
                }
            }
        }
        out
    }

    pub async fn send(&self, msg: Outgoing) {
        let auth = self.vapid.authorization(&msg.origin, now_ms() / 1000);
        let res = self
            .http
            .post(&msg.endpoint)
            .header("Authorization", auth)
            .header("Content-Encoding", "aes128gcm")
            .header("Content-Type", "application/octet-stream")
            .header("TTL", TTL_SECS.to_string())
            .header("Urgency", "high")
            .body(msg.body)
            .send()
            .await;
        match res {
            Ok(r) if r.status().is_success() => {
                tracing::info!(status = %r.status(), "push sent");
            }
            // The browser unsubscribed, or the subscription expired.
            Ok(r) if r.status() == StatusCode::NOT_FOUND || r.status() == StatusCode::GONE => {
                tracing::info!(status = %r.status(), "push subscription gone; dropping it");
                self.subs().remove(&msg.endpoint);
                self.changed();
            }
            Ok(r) => tracing::warn!(status = %r.status(), "push refused"),
            Err(e) => tracing::warn!(error = %e, "push failed"),
        }
    }

    /// Whether the phone's owner may still see the plan. A coach who has been
    /// removed stops getting reminders, and is dropped rather than asked about
    /// again. If accounts cannot say, this one is not sent.
    async fn allowed(&self, who: &Who, msg: &Outgoing) -> bool {
        let (Some(account), Some(owner)) = (&msg.account, &msg.owner) else {
            // From before there were accounts, and not yet claimed.
            return true;
        };
        match who.may_read(account, owner).await {
            Ok(true) => true,
            Ok(false) => {
                tracing::info!("dropping a push subscription to plans no longer shared");
                self.subs().remove(&msg.endpoint);
                self.changed();
                false
            }
            Err(err) => {
                tracing::error!(error = format!("{err:#}"), "may this phone be notified");
                false
            }
        }
    }

    /// The scheduler: runs for the life of the process.
    pub fn spawn(self, who: Who) {
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(TICK);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                for msg in self.due(now_ms()) {
                    if self.allowed(&who, &msg).await {
                        self.send(msg).await;
                    }
                }
            }
        });
    }
}

fn encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

// --------------------------------------------------------------- handlers

fn bad(status: StatusCode, msg: &'static str) -> Response {
    (status, Json(serde_json::json!({ "error": msg }))).into_response()
}

pub async fn key(State(push): State<Push>) -> Response {
    Json(serde_json::json!({ "key": push.vapid.public() })).into_response()
}

#[derive(Deserialize)]
pub struct BrowserSubscription {
    pub endpoint: String,
    pub keys: Keys,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Subscribe {
    pub subscription: BrowserSubscription,
    /// The account the lifter belongs to.
    pub owner: String,
    pub lifter: String,
    pub lift: String,
    /// Minutes east of UTC: -Date.getTimezoneOffset().
    pub tz_offset: i32,
    /// Send a test notification now. Only when the lifter ticks the box: the
    /// page also re-subscribes every time the lift or lifter changes, and a
    /// test notification on each of those is noise.
    #[serde(default)]
    pub hello: bool,
}

/// Points this device's notifications at one lifter and lift, replacing
/// whatever it was following before, and with `hello` sends one straight
/// away so the lifter knows they work.
pub async fn subscribe(
    State(push): State<Push>,
    Extension(caller): Extension<Caller>,
    Json(req): Json<Subscribe>,
) -> Response {
    let Some(origin) = endpoint_origin(&req.subscription.endpoint) else {
        return bad(StatusCode::UNPROCESSABLE_ENTITY, "not a known push service");
    };
    let Some(receiver) = Receiver::parse(&req.subscription.keys) else {
        return bad(StatusCode::UNPROCESSABLE_ENTITY, "bad subscription keys");
    };
    let (lifter, display) = match plans::find(&caller, READ, req.owner, &req.lifter) {
        Ok(found) => found,
        Err(refusal) => return refusal,
    };
    let Some(lift) = Lift::parse(&req.lift) else {
        return bad(
            StatusCode::NOT_FOUND,
            "lift must be squat, bench or deadlift",
        );
    };
    if !(-14 * 60..=14 * 60).contains(&req.tz_offset) {
        return bad(StatusCode::UNPROCESSABLE_ENTITY, "bad timezone offset");
    }
    let endpoint = req.subscription.endpoint;
    // An endpoint is its phone's secret, so whoever has it may re-point it:
    // that is a phone somebody else has since signed in on.
    let hello = {
        let mut subs = push.subs();
        // Re-pointing an existing subscription keeps its clock, so nothing
        // due in the moment of the switch is skipped or sent twice.
        if !subs.contains_key(&endpoint) && subs.len() >= MAX_SUBSCRIPTIONS {
            return bad(StatusCode::INSUFFICIENT_STORAGE, "too many subscriptions");
        }
        let sub = Subscription {
            keys: req.subscription.keys,
            receiver,
            origin,
            account: Some(caller.account.id),
            lifter,
            lift,
            tz_offset_min: req.tz_offset,
            checked_ms: subs.get(&endpoint).map_or_else(now_ms, |s| s.checked_ms),
        };
        let hello = req.hello.then(|| {
            Push::payload(
                &sub,
                &endpoint,
                &format!("Notifications on for {display}"),
                &format!("You'll get one when each {} warm-up is due.", lift.name()),
            )
        });
        subs.insert(endpoint, sub);
        hello
    };
    push.changed();
    if let Some(hello) = hello {
        let p = push.clone();
        tokio::spawn(async move { p.send(hello).await });
    }
    StatusCode::NO_CONTENT.into_response()
}

#[derive(Deserialize)]
pub struct Unsubscribe {
    pub endpoint: String,
}

pub async fn unsubscribe(State(push): State<Push>, Json(req): Json<Unsubscribe>) -> Response {
    if push.subs().remove(&req.endpoint).is_some() {
        push.changed();
    }
    StatusCode::NO_CONTENT.into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plans::{Item, Unit};

    fn plan(eta: &str) -> Plan {
        Plan {
            eta: eta.into(),
            gap: 10.0,
            unit: Unit::Kg,
            items: vec![
                Item {
                    kind: Kind::Other,
                    weight: None,
                    reps: None,
                    text: "Bands".into(),
                    gap: Some(15.0),
                },
                Item {
                    kind: Kind::Weight,
                    weight: Some(60.0),
                    reps: Some(5),
                    text: String::new(),
                    gap: None,
                },
                Item {
                    kind: Kind::Weight,
                    weight: Some(92.5),
                    reps: Some(1),
                    text: String::new(),
                    gap: None,
                },
            ],
            attempts: vec![plans::Attempt {
                weight: Some(150.0),
                low: Some(147.5),
                high: Some(152.5),
            }],
            caffeine: None,
            caffeine_item: None,
        }
    }

    // 2026-12-04T09:00:00Z
    const NINE_UTC: i64 = 1_796_374_800_000;

    #[test]
    fn schedule_works_back_from_the_platform_in_local_time() {
        // A phone an hour ahead of UTC, platform at 11:00 its time = 10:00Z.
        let s = schedule("Sam", Lift::Squat, &plan("11:00"), NINE_UTC, 60);
        let at: Vec<String> = s.iter().map(|d| clock(d.at_ms, 60)).collect();
        assert_eq!(at, ["10:25", "10:40", "10:50", "11:00"]);
        assert_eq!(s[0].title, "Sam: Bands");
        assert_eq!(s[0].body, "Now. Next: 60 kg × 5 at 10:40");
        assert_eq!(s[2].title, "Sam: 92.5 kg × 1");
        assert_eq!(s[2].body, "Now. Next: First squat attempt at 11:00");
        assert_eq!(s[3].title, "Sam: First squat attempt");
        assert_eq!(s[3].at_ms, NINE_UTC + 3600 * 1000);
        assert_eq!(
            s[3].body,
            "On the platform now (11:00) — opener 150 kg (147.5–152.5)"
        );
    }

    #[test]
    fn caffeine_is_its_own_reminder_before_the_platform() {
        let mut p = plan("11:00");
        p.caffeine = Some(45.0);
        let s = schedule("Sam", Lift::Deadlift, &p, NINE_UTC, 60);
        let c = s.iter().find(|d| d.title == "Sam: caffeine").unwrap();
        assert_eq!(clock(c.at_ms, 60), "10:15");
        assert_eq!(
            c.body,
            "Take it now: 45 min before your first deadlift attempt at 11:00"
        );
        // The platform is still last, and the warm-ups are unchanged.
        assert_eq!(s.len(), 5);
        assert_eq!(s.last().unwrap().title, "Sam: First deadlift attempt");
    }

    #[test]
    fn caffeine_can_be_pinned_to_a_warm_up() {
        // Warm-ups at 10:25 (Bands), 10:40 (60 kg × 5), 10:50; platform 11:00.
        let caffeine = |c: f64, item: Option<usize>| {
            let mut p = plan("11:00");
            p.caffeine = Some(c);
            p.caffeine_item = item;
            let s = schedule("Sam", Lift::Squat, &p, NINE_UTC, 60);
            let d = s.into_iter().find(|d| d.title == "Sam: caffeine").unwrap();
            (clock(d.at_ms, 60), d.body)
        };
        assert_eq!(
            caffeine(20.0, Some(0)),
            (
                "10:05".into(),
                "Take it now: 20 min before you start warming up at 10:25".into()
            )
        );
        assert_eq!(
            caffeine(5.0, Some(1)),
            (
                "10:35".into(),
                "Take it now: 5 min before 60 kg × 5 at 10:40".into()
            )
        );
        assert_eq!(
            caffeine(0.0, Some(1)),
            ("10:40".into(), "Take it now, with 60 kg × 5".into())
        );
        assert_eq!(
            caffeine(0.0, Some(0)),
            (
                "10:25".into(),
                "Take it now, as you start warming up (Bands)".into()
            )
        );
    }

    #[test]
    fn an_eta_long_past_means_tomorrow() {
        // 09:00Z, platform at 08:00Z: an hour ago, so today.
        let s = schedule("Sam", Lift::Bench, &plan("08:00"), NINE_UTC, 0);
        assert_eq!(s.last().unwrap().at_ms, NINE_UTC - 3600 * 1000);
        // Platform at 20:00 is 11 hours ahead; at 21:00Z "08:00" is 13 hours
        // ago, so it means the next morning.
        let late = NINE_UTC + 12 * 3600 * 1000;
        let s = schedule("Sam", Lift::Bench, &plan("08:00"), late, 0);
        assert_eq!(s.last().unwrap().at_ms, NINE_UTC - 3600 * 1000 + DAY_MS);
    }

    #[test]
    fn only_push_services_are_reachable() {
        for ok in [
            "https://fcm.googleapis.com/fcm/send/abc",
            "https://web.push.apple.com/QGx",
            "https://updates.push.services.mozilla.com/wpush/v2/x",
            "https://wns2-db5p.notify.windows.com/w/?token=x",
        ] {
            assert!(endpoint_origin(ok).is_some(), "{ok}");
        }
        for bad in [
            "http://fcm.googleapis.com/fcm/send/abc",
            "https://fcm.googleapis.com:8443/x",
            "https://user@fcm.googleapis.com/x",
            "https://evil.example/fcm.googleapis.com/x",
            "https://fcm.googleapis.com.evil.example/x",
            "https://weight-tracker.apps.svc.cluster.local/x",
            "https://10.0.0.1/x",
            "https://fcm.googleapis.com",
        ] {
            assert!(endpoint_origin(bad).is_none(), "{bad}");
        }
    }

    /// Decrypts as a browser would, so the encryption is tested against the
    /// RFC's own steps rather than against itself.
    #[test]
    fn a_browser_can_decrypt_the_payload() {
        let browser = SecretKey::generate();
        let browser_pub = browser.public_key().to_sec1_point(false);
        let auth = [7u8; 16];
        let keys = Keys {
            p256dh: B64.encode(browser_pub.as_bytes()),
            auth: B64.encode(auth),
        };
        let to = Receiver::parse(&keys).unwrap();
        let body = encrypt(&to, b"{\"title\":\"hi\"}");

        let salt = &body[..16];
        assert_eq!(&body[16..20], &4096u32.to_be_bytes());
        let idlen = body[20] as usize;
        let server_pub = PublicKey::from_sec1_bytes(&body[21..21 + idlen]).unwrap();
        let sealed = &body[21 + idlen..];

        let shared =
            p256::ecdh::diffie_hellman(browser.to_nonzero_scalar(), server_pub.as_affine());
        let mut info = b"WebPush: info\0".to_vec();
        info.extend_from_slice(browser_pub.as_bytes());
        info.extend_from_slice(&body[21..21 + idlen]);
        let mut ikm = [0u8; 32];
        Hkdf::<Sha256>::new(Some(&auth), shared.raw_secret_bytes())
            .expand(&info, &mut ikm)
            .unwrap();
        let prk = Hkdf::<Sha256>::new(Some(salt), &ikm);
        let (mut cek, mut nonce) = ([0u8; 16], [0u8; 12]);
        prk.expand(b"Content-Encoding: aes128gcm\0", &mut cek)
            .unwrap();
        prk.expand(b"Content-Encoding: nonce\0", &mut nonce)
            .unwrap();
        let plain = Aes128Gcm::new_from_slice(&cek)
            .unwrap()
            .decrypt(&Nonce::from(nonce), sealed)
            .unwrap();
        assert_eq!(plain, b"{\"title\":\"hi\"}\x02");
    }

    /// The worked example in RFC 8291, section 5. The test above decrypts with
    /// the same crates that encrypted, so it would not notice them both
    /// changing; this one would.
    #[test]
    fn encryption_matches_the_rfcs_example() {
        let to = Receiver::parse(&Keys {
            p256dh: "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcx\
                     aOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4"
                .into(),
            auth: "BTBZMqHH6r4Tts7J_aSIgg".into(),
        })
        .unwrap();
        let ours = B64
            .decode("yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw")
            .unwrap();
        let ours = SecretKey::from_slice(&ours).unwrap();
        let salt = B64.decode("DGv6ra1nlYgDCS1FRnbzlw").unwrap();
        let body = encrypt_with(
            &to,
            b"When I grow up, I want to be a watermelon",
            &ours,
            salt.try_into().unwrap(),
        );
        assert_eq!(
            B64.encode(body),
            "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27ml\
             mlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPT\
             pK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN"
        );
    }

    #[test]
    fn vapid_token_verifies_with_the_public_key() {
        use p256::ecdsa::VerifyingKey;
        use p256::ecdsa::signature::Verifier as _;
        let v = Vapid::generate();
        let auth = v.authorization("https://fcm.googleapis.com", 1_000);
        let (t, k) = auth
            .strip_prefix("vapid t=")
            .unwrap()
            .split_once(", k=")
            .unwrap();
        assert_eq!(k, v.public());
        let (signed, sig) = t.rsplit_once('.').unwrap();
        let claims: serde_json::Value =
            serde_json::from_slice(&B64.decode(signed.split('.').nth(1).unwrap()).unwrap())
                .unwrap();
        assert_eq!(claims["aud"], "https://fcm.googleapis.com");
        assert_eq!(claims["exp"], 1_000 + 12 * 3600);
        let key = VerifyingKey::from_sec1_bytes(&B64.decode(k).unwrap()).unwrap();
        let sig = Signature::from_slice(&B64.decode(sig).unwrap()).unwrap();
        key.verify(signed.as_bytes(), &sig).unwrap();
    }

    /// `account`'s phone, following Sam's own squat.
    fn subscribe_sam(push: &Push, account: &str, endpoint: &str, checked_ms: i64) {
        let browser = SecretKey::generate();
        let keys = Keys {
            p256dh: B64.encode(browser.public_key().to_sec1_point(false).as_bytes()),
            auth: B64.encode([1u8; 16]),
        };
        push.subs().insert(
            endpoint.into(),
            Subscription {
                receiver: Receiver::parse(&keys).unwrap(),
                keys,
                origin: "https://fcm.googleapis.com".into(),
                account: Some(account.into()),
                lifter: Key {
                    owner: Some("sam".into()),
                    name: "sam".into(),
                },
                lift: Lift::Squat,
                tz_offset_min: 0,
                checked_ms,
            },
        );
    }

    #[tokio::test]
    async fn each_warm_up_is_sent_once_when_due() {
        let store = Store::default();
        let push = Push::new(store.clone());
        // Platform 10:00Z: Bands 09:25, 60 kg 09:40, 92.5 kg 09:50.
        let app = crate::app(store, push.clone(), crate::tests::people());
        let body = serde_json::to_string(&serde_json::json!({
            "eta": "10:00", "gap": 10, "unit": "kg", "items": [
                {"kind": "other", "text": "Bands", "gap": 15},
                {"kind": "weight", "weight": 60, "reps": 5},
                {"kind": "weight", "weight": 92.5, "reps": 1}]}))
        .unwrap();
        use tower::ServiceExt as _;
        let req = axum::http::Request::builder()
            .method("PUT")
            .uri("/api/lifters/sam/Sam/squat")
            .header("x-test-user", "sam")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body))
            .unwrap();
        assert!(app.oneshot(req).await.unwrap().status().is_success());

        subscribe_sam(&push, "sam", "https://fcm.googleapis.com/a", NINE_UTC);
        let at = |hh: i64, mm: i64| NINE_UTC + ((hh - 9) * 60 + mm) * MINUTE_MS;
        assert!(push.due(at(9, 24)).is_empty());
        assert_eq!(push.due(at(9, 25)).len(), 1); // Bands
        assert!(push.due(at(9, 26)).is_empty()); // not again
        // A gap in ticks still sends each one it skipped past, once.
        assert_eq!(push.due(at(9, 41)).len(), 1); // 60 kg
        assert_eq!(push.due(at(9, 50)).len(), 1); // 92.5 kg
        assert_eq!(push.due(at(10, 0)).len(), 1); // platform
        assert!(push.due(at(10, 5)).is_empty());

        // Far too late is dropped, not sent.
        subscribe_sam(&push, "sam", "https://fcm.googleapis.com/b", NINE_UTC);
        assert_eq!(push.due(at(9, 41)).len(), 1); // only 60 kg; Bands is stale
    }

    fn as_user(id: &str) -> Extension<Caller> {
        let Who::Test(people) = crate::tests::people() else {
            unreachable!()
        };
        Extension(people.iter().find(|c| c.account.id == id).unwrap().clone())
    }

    #[tokio::test]
    async fn a_removed_coach_stops_getting_reminders() {
        let push = Push::new(Store::default());
        let who = crate::tests::people();
        for (account, allowed) in [("sam", true), ("coach", true), ("stranger", false)] {
            let endpoint = format!("https://fcm.googleapis.com/{account}");
            subscribe_sam(&push, account, &endpoint, 0);
            let msg = Push::payload(&push.subs()[&endpoint], &endpoint, "t", "b");
            assert_eq!(push.allowed(&who, &msg).await, allowed, "{account}");
            assert_eq!(push.subs().contains_key(&endpoint), allowed, "{account}");
        }
        // Their own never depend on accounts being there to ask.
        let msg = |account: &str| {
            let endpoint = format!("https://fcm.googleapis.com/{account}");
            Push::payload(&push.subs()[&endpoint], &endpoint, "t", "b")
        };
        let (own, coach) = (msg("sam"), msg("coach"));
        assert!(push.allowed(&Who::Nobody, &own).await);
        assert!(!push.allowed(&Who::Nobody, &coach).await);
    }

    #[tokio::test]
    async fn deleted_accounts_take_their_phones_with_them() {
        let push = Push::new(Store::default());
        for account in ["sam", "coach"] {
            // Both follow Sam's squat.
            subscribe_sam(&push, account, &format!("https://x/{account}"), 0);
        }
        push.forget(&["somebody else".into()]);
        assert_eq!(push.subs().len(), 2);
        push.forget(&["coach".into()]);
        assert_eq!(push.subs().keys().collect::<Vec<_>>(), ["https://x/sam"]);
        subscribe_sam(&push, "coach", "https://x/coach", 0);
        push.forget(&["sam".into()]);
        assert!(push.subs().is_empty(), "nobody follows a deleted lifter");
    }

    #[tokio::test]
    async fn only_who_may_look_can_subscribe() {
        let push = Push::new(Store::default());
        let browser = SecretKey::generate();
        for (user, status) in [
            ("viewer", StatusCode::NO_CONTENT),
            ("stranger", StatusCode::NOT_FOUND),
        ] {
            let req = Subscribe {
                subscription: BrowserSubscription {
                    endpoint: "https://fcm.googleapis.com/fcm/send/y".into(),
                    keys: Keys {
                        p256dh: B64.encode(browser.public_key().to_sec1_point(false).as_bytes()),
                        auth: B64.encode([2u8; 16]),
                    },
                },
                owner: "sam".into(),
                lifter: "Sam".into(),
                lift: "squat".into(),
                tz_offset: 0,
                hello: false,
            };
            let r = subscribe(State(push.clone()), as_user(user), Json(req)).await;
            assert_eq!(r.status(), status, "{user}");
        }
    }

    #[tokio::test]
    async fn switching_lift_repoints_without_resetting_the_clock() {
        let store = Store::default();
        let push = Push::new(store);
        let browser = SecretKey::generate();
        let req = |lift: &str| Subscribe {
            subscription: BrowserSubscription {
                endpoint: "https://fcm.googleapis.com/fcm/send/x".into(),
                keys: Keys {
                    p256dh: B64.encode(browser.public_key().to_sec1_point(false).as_bytes()),
                    auth: B64.encode([2u8; 16]),
                },
            },
            owner: "sam".into(),
            lifter: "Dan".into(),
            lift: lift.into(),
            tz_offset: 0,
            // false, so no test notification is attempted from a unit test.
            hello: false,
        };
        let r = subscribe(State(push.clone()), as_user("sam"), Json(req("squat"))).await;
        assert_eq!(r.status(), StatusCode::NO_CONTENT);
        let first = push.subs()["https://fcm.googleapis.com/fcm/send/x"].checked_ms;
        push.subs()
            .get_mut("https://fcm.googleapis.com/fcm/send/x")
            .unwrap()
            .checked_ms = 42;
        let r = subscribe(State(push.clone()), as_user("sam"), Json(req("bench"))).await;
        assert_eq!(r.status(), StatusCode::NO_CONTENT);
        let subs = push.subs();
        assert_eq!(subs.len(), 1);
        let sub = &subs["https://fcm.googleapis.com/fcm/send/x"];
        assert_eq!(sub.lift, Lift::Bench);
        assert_eq!(sub.checked_ms, 42, "kept, not reset to {first}");
    }

    #[tokio::test]
    async fn subscriptions_and_their_key_survive_a_restart() {
        let dir = crate::disk::temp_dir("push");
        let path = dir.join("push.json");
        let first = Push::open(Store::default(), &path).unwrap();
        subscribe_sam(&first, "sam", "https://fcm.googleapis.com/a", 0);
        first.flush();
        let key = first.vapid.public().to_string();

        let again = Push::open(Store::default(), &path).unwrap();
        assert_eq!(
            again.vapid.public(),
            key,
            "same key: subscriptions still valid"
        );
        assert_eq!(again.key_id(), first.key_id());
        let subs = again.subs();
        let sub = &subs["https://fcm.googleapis.com/a"];
        assert_eq!((sub.lifter.name.as_str(), sub.lift), ("sam", Lift::Squat));
        assert_eq!(sub.account.as_deref(), Some("sam"));
        assert_eq!(sub.lifter.owner.as_deref(), Some("sam"));
        // What fell due while it was down is not sent late.
        assert!(sub.checked_ms > 0);
    }

    #[test]
    fn urls_in_notifications_are_encoded() {
        assert_eq!(encode("Sam Smith/ö"), "Sam%20Smith%2F%C3%B6");
    }
}

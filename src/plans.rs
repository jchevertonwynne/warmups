//! Lifters and their warm-up plans, one per lift, held in memory only.
//!
//! Memory, not disk, on purpose: a plan is a few dozen bytes that the lifter
//! re-types for each meet, and keeping it off disk keeps the app stateless in
//! the cluster's terms - no volume, nothing for the backup job. The cost is
//! that a restart or a deploy forgets everything; the page keeps its own copy
//! of the plans it has seen and puts them back (see static/app.js), which
//! covers the case that matters: the lifter's own phone at the meet.
//!
//! The site is public and there is no login - anyone with the link can pick a
//! name - so everything a caller can make the server hold is capped: the
//! number of lifters, the size of a name, of a plan and of every field in it.
//! The worst a stranger can do is fill the table, which a restart empties.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};

/// Enough for a club; small enough that the whole table is a few hundred KB.
pub const MAX_LIFTERS: usize = 200;
pub const MAX_NAME_CHARS: usize = 40;
pub const MAX_ITEMS: usize = 40;
pub const MAX_TEXT_CHARS: usize = 80;
/// Request bodies above this are refused before they are parsed. A full plan
/// at every other limit is well under it.
pub const MAX_BODY_BYTES: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Lift {
    Squat,
    Bench,
    Deadlift,
}

impl Lift {
    pub fn name(self) -> &'static str {
        match self {
            Lift::Squat => "squat",
            Lift::Bench => "bench",
            Lift::Deadlift => "deadlift",
        }
    }

    pub fn parse(s: &str) -> Option<Lift> {
        match s {
            "squat" => Some(Lift::Squat),
            "bench" => Some(Lift::Bench),
            "deadlift" => Some(Lift::Deadlift),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    /// Platform time for the first attempt, "HH:MM".
    pub eta: String,
    /// Default minutes between warm-ups.
    pub gap: f64,
    pub unit: Unit,
    pub items: Vec<Item>,
    /// Opener, second and third, as planned. Optional: a plan saved before
    /// attempts existed has none, and any of the three may be left blank.
    #[serde(default)]
    pub attempts: Vec<Attempt>,
}

pub const MAX_ATTEMPTS: usize = 3;

/// One planned attempt: an exact weight, or a range with the weight the
/// lifter means to take unless the day says otherwise.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Attempt {
    /// The weight, or for a range its default.
    #[serde(default)]
    pub weight: Option<f64>,
    #[serde(default)]
    pub low: Option<f64>,
    #[serde(default)]
    pub high: Option<f64>,
}

impl Attempt {
    fn validate(&self) -> Result<(), &'static str> {
        let ok = |w: f64| w.is_finite() && (0.0..=2000.0).contains(&w);
        for w in [self.weight, self.low, self.high].into_iter().flatten() {
            if !ok(w) {
                return Err("attempt weight out of range");
            }
        }
        if self.low.is_some() != self.high.is_some() {
            return Err("an attempt range needs both ends");
        }
        if let (Some(lo), Some(hi)) = (self.low, self.high) {
            if lo > hi {
                return Err("attempt range is upside down");
            }
            if self.weight.is_some_and(|w| w < lo || w > hi) {
                return Err("attempt default must be inside its range");
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Unit {
    Kg,
    Lb,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Item {
    pub kind: Kind,
    #[serde(default)]
    pub weight: Option<f64>,
    #[serde(default)]
    pub reps: Option<u32>,
    #[serde(default)]
    pub text: String,
    /// Overrides the plan's default gap for the time after this item.
    #[serde(default)]
    pub gap: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Weight,
    Other,
}

impl Plan {
    fn validate(&self) -> Result<(), &'static str> {
        let (h, m) = self.eta.split_once(':').ok_or("eta must be HH:MM")?;
        let ok = |s: &str, max: u32| s.len() == 2 && s.parse::<u32>().is_ok_and(|n| n <= max);
        if !(ok(h, 23) && ok(m, 59)) {
            return Err("eta must be HH:MM");
        }
        let minutes = |g: f64| g.is_finite() && g > 0.0 && g <= 180.0;
        if !minutes(self.gap) {
            return Err("gap must be between 0 and 180 minutes");
        }
        if self.attempts.len() > MAX_ATTEMPTS {
            return Err("at most three attempts");
        }
        for a in &self.attempts {
            a.validate()?;
        }
        if self.items.len() > MAX_ITEMS {
            return Err("too many items");
        }
        for item in &self.items {
            if item.text.chars().count() > MAX_TEXT_CHARS {
                return Err("item text too long");
            }
            if item.gap.is_some_and(|g| !minutes(g)) {
                return Err("item gap must be between 0 and 180 minutes");
            }
            if item
                .weight
                .is_some_and(|w| !(w.is_finite() && (0.0..=2000.0).contains(&w)))
            {
                return Err("weight out of range");
            }
            if item.reps.is_some_and(|r| r > 100) {
                return Err("reps out of range");
            }
        }
        Ok(())
    }
}

/// A plan and a revision that goes up every time it is saved, so a second
/// device can tell that it changed without comparing the whole thing.
#[derive(Clone, Debug, Serialize)]
pub struct Saved {
    pub rev: u64,
    pub plan: Plan,
}

#[derive(Default)]
struct Lifter {
    /// As typed; the table is keyed on the folded form, so "Sam" and "sam "
    /// are one lifter.
    name: String,
    plans: BTreeMap<Lift, Saved>,
}

#[derive(Clone)]
pub struct Store {
    inner: Arc<Mutex<Inner>>,
    /// Different every time the process starts. A page that finds a lifter
    /// missing compares it with the one it last saw them under: the same means
    /// someone deleted them, different means a restart forgot them and the
    /// page should put its copy back. Without it the two look identical, and a
    /// phone left open on a deleted lifter quietly brings them back.
    boot: String,
}

impl Default for Store {
    fn default() -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        Store {
            inner: Arc::default(),
            boot: format!("{nanos:x}"),
        }
    }
}

#[derive(Default)]
struct Inner {
    lifters: BTreeMap<String, Lifter>,
    /// One counter for the whole store, so a revision is never reused even
    /// across a lifter being deleted and recreated.
    rev: u64,
}

/// (folded key, display name), or None for a name the store refuses.
pub fn clean_name(raw: &str) -> Option<(String, String)> {
    let name = raw.trim();
    let len = name.chars().count();
    if len == 0 || len > MAX_NAME_CHARS || name.chars().any(char::is_control) {
        return None;
    }
    Some((name.to_lowercase(), name.to_string()))
}

impl Store {
    pub fn boot(&self) -> &str {
        &self.boot
    }

    /// A lifter's display name and their plan for one lift, if both exist.
    /// What the notification scheduler reads, so a plan edited on any device
    /// moves the notifications with it.
    pub fn plan(&self, key: &str, lift: Lift) -> Option<(String, Plan)> {
        let inner = self.lock();
        let lifter = inner.lifters.get(key)?;
        let saved = lifter.plans.get(&lift)?;
        Some((lifter.name.clone(), saved.plan.clone()))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        // A panic while holding the lock leaves the map as it was between two
        // statements of a small, infallible update; carrying on is better than
        // every later request failing.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }
}

// --------------------------------------------------------------- handlers

fn bad(status: StatusCode, msg: &'static str) -> Response {
    (status, Json(serde_json::json!({ "error": msg }))).into_response()
}

#[derive(Serialize)]
struct LifterSummary {
    name: String,
    lifts: Vec<Lift>,
}

/// Every lifter, by name, with which lifts they have a plan for.
pub async fn list(State(store): State<Store>) -> Response {
    let inner = store.lock();
    let all: Vec<LifterSummary> = inner
        .lifters
        .values()
        .map(|l| LifterSummary {
            name: l.name.clone(),
            lifts: l.plans.keys().copied().collect(),
        })
        .collect();
    Json(all).into_response()
}

#[derive(Serialize)]
struct LifterView {
    name: String,
    plans: BTreeMap<Lift, Saved>,
}

pub async fn get_lifter(State(store): State<Store>, Path(name): Path<String>) -> Response {
    let Some((key, _)) = clean_name(&name) else {
        return bad(StatusCode::BAD_REQUEST, "bad name");
    };
    let inner = store.lock();
    match inner.lifters.get(&key) {
        Some(l) => Json(LifterView {
            name: l.name.clone(),
            plans: l.plans.clone(),
        })
        .into_response(),
        None => bad(StatusCode::NOT_FOUND, "no such lifter"),
    }
}

/// Creates the lifter if they are not there yet; idempotent otherwise.
pub async fn put_lifter(State(store): State<Store>, Path(name): Path<String>) -> Response {
    let Some((key, display)) = clean_name(&name) else {
        return bad(StatusCode::BAD_REQUEST, "bad name");
    };
    let mut inner = store.lock();
    if !inner.lifters.contains_key(&key) {
        if inner.lifters.len() >= MAX_LIFTERS {
            return bad(StatusCode::INSUFFICIENT_STORAGE, "too many lifters");
        }
        inner.lifters.insert(
            key.clone(),
            Lifter {
                name: display,
                ..Default::default()
            },
        );
    }
    let name = inner.lifters[&key].name.clone();
    Json(serde_json::json!({ "name": name })).into_response()
}

pub async fn delete_lifter(State(store): State<Store>, Path(name): Path<String>) -> Response {
    let Some((key, _)) = clean_name(&name) else {
        return bad(StatusCode::BAD_REQUEST, "bad name");
    };
    store.lock().lifters.remove(&key);
    StatusCode::NO_CONTENT.into_response()
}

/// Saves one lift's plan, creating the lifter if needed - which is also how a
/// page puts back what a restart forgot.
pub async fn put_plan(
    State(store): State<Store>,
    Path((name, lift)): Path<(String, String)>,
    Json(plan): Json<Plan>,
) -> Response {
    let Some((key, display)) = clean_name(&name) else {
        return bad(StatusCode::BAD_REQUEST, "bad name");
    };
    let Some(lift) = Lift::parse(&lift) else {
        return bad(
            StatusCode::NOT_FOUND,
            "lift must be squat, bench or deadlift",
        );
    };
    if let Err(msg) = plan.validate() {
        return bad(StatusCode::UNPROCESSABLE_ENTITY, msg);
    }
    let mut inner = store.lock();
    if !inner.lifters.contains_key(&key) && inner.lifters.len() >= MAX_LIFTERS {
        return bad(StatusCode::INSUFFICIENT_STORAGE, "too many lifters");
    }
    inner.rev += 1;
    let rev = inner.rev;
    let lifter = inner.lifters.entry(key).or_insert_with(|| Lifter {
        name: display,
        ..Default::default()
    });
    lifter.plans.insert(lift, Saved { rev, plan });
    Json(serde_json::json!({ "rev": rev })).into_response()
}

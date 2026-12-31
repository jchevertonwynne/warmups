//! Lifters and their warm-up plans, one per lift.
//!
//! Held in memory and, with --data-dir, saved to plans.json there after every
//! change (src/disk.rs), so a restart or a deploy keeps them. Without a data
//! directory - tests, a local `make run` - they live in memory only.
//!
//! The page also keeps its own copy of every plan it has seen and puts back
//! any the server is missing, which is what covers the data directory itself
//! being lost; see `boot` below for how it tells that apart from a delete.
//!
//! Every lifter belongs to an account, and src/who.rs decides who may use
//! whose. Two accounts can each have a "Sam". Everything a caller can make the
//! server hold is capped: the number of lifters on an account, the size of a
//! name, of a plan and of every field in it.

use std::collections::BTreeMap;
use std::path::Path as FsPath;
use std::sync::{Arc, Mutex, OnceLock};

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use homelab::account::Caller;
use serde::{Deserialize, Serialize};

use crate::disk::{self, Saver};
use crate::who::{self, EDIT, READ};

/// On one account. Enough for a club; small enough that all of theirs are a
/// few hundred KB.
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
    /// Minutes before `caffeine_item` (or the first attempt) to take
    /// caffeine, if at all. 0 means with it.
    #[serde(default)]
    pub caffeine: Option<f64>,
    /// The warm-up, by index, that caffeine is timed from: 0 is the start of
    /// warming up. None is the first attempt.
    #[serde(default)]
    pub caffeine_item: Option<usize>,
}

/// Caffeine peaks 30-60 minutes after it is taken; four hours covers anyone
/// who takes it on arrival.
pub const MAX_CAFFEINE_MINUTES: f64 = 240.0;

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
        if self
            .caffeine
            .is_some_and(|c| !(c.is_finite() && (0.0..=MAX_CAFFEINE_MINUTES).contains(&c)))
        {
            return Err("caffeine must be between 0 and 240 minutes before");
        }
        if self.caffeine_item.is_some_and(|i| i >= self.items.len()) {
            return Err("caffeine is pinned to a warm-up that isn't there");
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
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Saved {
    pub rev: u64,
    pub plan: Plan,
}

/// Where a lifter is in the table.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Key {
    /// The account's id. None for a lifter from before there were accounts,
    /// until the owner of the accounts service first signs in and claims them
    /// all; nobody can see one before that. Sorts first, which `claim` uses.
    pub owner: Option<String>,
    /// The folded form of the name, so "Sam" and "sam " are one lifter.
    pub name: String,
}

#[derive(Default)]
struct Lifter {
    /// As typed.
    name: String,
    plans: BTreeMap<Lift, Saved>,
}

#[derive(Clone)]
pub struct Store {
    inner: Arc<Mutex<Inner>>,
    /// Names this set of plans: new when the store starts empty, and kept in
    /// plans.json so it survives restarts with the data. A page that finds a
    /// lifter missing compares it with the one it last saw them under: the
    /// same means someone deleted them, different means the server lost its
    /// data and the page should put its copy back. Without it the two look
    /// identical, and a phone left open on a deleted lifter brings them back.
    ///
    /// (The header that carries it is still called X-Warmups-Boot, from when
    /// a boot was the only way data was lost.)
    boot: String,
    saver: Arc<OnceLock<Saver>>,
}

fn new_boot() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    format!("{nanos:x}")
}

impl Default for Store {
    fn default() -> Self {
        Store {
            inner: Arc::default(),
            boot: new_boot(),
            saver: Arc::default(),
        }
    }
}

/// Version 1 had no owners.
const VERSION: u32 = 2;

/// plans.json. Lifters by display name; the folded key is derived on load.
#[derive(Serialize, Deserialize)]
struct File {
    version: u32,
    boot: String,
    rev: u64,
    lifters: Vec<LifterFile>,
}

#[derive(Serialize, Deserialize)]
struct LifterFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner: Option<String>,
    name: String,
    plans: BTreeMap<Lift, Saved>,
}

#[derive(Default)]
struct Inner {
    lifters: BTreeMap<Key, Lifter>,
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
    /// Loads plans.json from `path` (or starts empty if there is none) and
    /// keeps it up to date from then on.
    pub fn open(path: &FsPath) -> anyhow::Result<Store> {
        let mut store = Store::default();
        if let Some(file) = disk::read::<File>(path)? {
            // Read by an older version, a newer file loses what that version
            // does not know about on its first save.
            anyhow::ensure!(
                file.version <= VERSION,
                "{} is version {}, and this build only knows {VERSION}",
                path.display(),
                file.version
            );
            let mut inner = store.lock();
            inner.rev = file.rev;
            for l in file.lifters {
                let Some((folded, name)) = clean_name(&l.name) else {
                    tracing::warn!("skipping a lifter whose name is no longer valid");
                    continue;
                };
                inner.lifters.insert(
                    Key {
                        owner: l.owner,
                        name: folded,
                    },
                    Lifter {
                        name,
                        plans: l.plans,
                    },
                );
            }
            drop(inner);
            store.boot = file.boot;
            tracing::info!(
                lifters = store.lock().lifters.len(),
                file = %path.display(),
                "loaded plans"
            );
        }
        let snap = store.clone();
        let saver = Saver::start(path.to_path_buf(), "plans", move || snap.snapshot())?;
        let _ = store.saver.set(saver);
        Ok(store)
    }

    fn snapshot(&self) -> Vec<u8> {
        let inner = self.lock();
        let file = File {
            version: VERSION,
            boot: self.boot.clone(),
            rev: inner.rev,
            lifters: inner
                .lifters
                .iter()
                .map(|(key, l)| LifterFile {
                    owner: key.owner.clone(),
                    name: l.name.clone(),
                    plans: l.plans.clone(),
                })
                .collect(),
        };
        serde_json::to_vec_pretty(&file).expect("plans always serialize")
    }

    /// After every change: saved to disk shortly, when there is a disk.
    fn changed(&self) {
        if let Some(s) = self.saver.get() {
            s.changed();
        }
    }

    /// On shutdown, after the last request: nothing waits for the debounce.
    pub fn flush(&self) {
        if let Some(s) = self.saver.get()
            && let Err(e) = s.save_now()
        {
            tracing::error!(error = %e, "could not save plans on shutdown");
        }
    }

    pub fn boot(&self) -> &str {
        &self.boot
    }

    /// A lifter's display name and their plan for one lift, if both exist.
    /// What the notification scheduler reads, so a plan edited on any device
    /// moves the notifications with it.
    pub fn plan(&self, key: &Key, lift: Lift) -> Option<(String, Plan)> {
        let inner = self.lock();
        let lifter = inner.lifters.get(key)?;
        let saved = lifter.plans.get(&lift)?;
        Some((lifter.name.clone(), saved.plan.clone()))
    }

    /// Gives `owner` every lifter from before there were accounts. Whether
    /// there were any.
    pub fn claim(&self, owner: &str) -> bool {
        let mut inner = self.lock();
        let mut any = false;
        while let Some(first) = inner.lifters.first_entry()
            && first.key().owner.is_none()
        {
            let (mut key, lifter) = first.remove_entry();
            key.owner = Some(owner.to_string());
            inner.lifters.insert(key, lifter);
            any = true;
        }
        drop(inner);
        if any {
            self.changed();
        }
        any
    }

    /// Deletes every lifter of these accounts, which have been deleted.
    /// Whether there were any.
    pub fn forget(&self, accounts: &[String]) -> bool {
        let mut inner = self.lock();
        let before = inner.lifters.len();
        inner
            .lifters
            .retain(|key, _| !key.owner.as_ref().is_some_and(|o| accounts.contains(o)));
        let any = inner.lifters.len() < before;
        drop(inner);
        if any {
            self.changed();
        }
        any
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

/// The lifter a path names, if `caller` may use them for `permission`, and
/// their name as typed.
pub fn find(
    caller: &Caller,
    permission: &str,
    owner: String,
    name: &str,
) -> Result<(Key, String), Response> {
    who::check(caller, permission, &owner)?;
    let Some((folded, display)) = clean_name(name) else {
        return Err(bad(StatusCode::BAD_REQUEST, "bad name"));
    };
    let key = Key {
        owner: Some(owner),
        name: folded,
    };
    Ok((key, display))
}

#[derive(Serialize)]
struct LifterSummary {
    /// The account's id and name.
    owner: String,
    owner_name: String,
    edit: bool,
    name: String,
    lifts: Vec<Lift>,
}

/// Every lifter the caller may see, their own first, with which lifts each
/// has a plan for.
pub async fn list(State(store): State<Store>, Extension(caller): Extension<Caller>) -> Response {
    let people = std::iter::once(&caller.account)
        .chain(caller.access.iter().map(|a| &a.account))
        .filter(|p| caller.can(READ, &p.id));
    let inner = store.lock();
    let mut all = vec![];
    for person in people {
        let first = Key {
            owner: Some(person.id.clone()),
            name: String::new(),
        };
        let theirs = inner
            .lifters
            .range(&first..)
            .take_while(|(key, _)| key.owner == first.owner);
        all.extend(theirs.map(|(_, l)| LifterSummary {
            owner: person.id.clone(),
            owner_name: person.name.clone(),
            edit: caller.can(EDIT, &person.id),
            name: l.name.clone(),
            lifts: l.plans.keys().copied().collect(),
        }));
    }
    Json(all).into_response()
}

#[derive(Serialize)]
struct LifterView {
    name: String,
    edit: bool,
    plans: BTreeMap<Lift, Saved>,
}

pub async fn get_lifter(
    State(store): State<Store>,
    Extension(caller): Extension<Caller>,
    Path((owner, name)): Path<(String, String)>,
) -> Result<Response, Response> {
    let edit = caller.can(EDIT, &owner);
    let (key, _) = find(&caller, READ, owner, &name)?;
    let inner = store.lock();
    let Some(l) = inner.lifters.get(&key) else {
        return Err(bad(StatusCode::NOT_FOUND, "no such lifter"));
    };
    Ok(Json(LifterView {
        name: l.name.clone(),
        edit,
        plans: l.plans.clone(),
    })
    .into_response())
}

impl Inner {
    /// The lifter at `key`, added if they are not there yet and the account
    /// has room.
    fn lifter(&mut self, key: Key, display: String) -> Result<&mut Lifter, Response> {
        if !self.lifters.contains_key(&key) {
            let theirs = self.lifters.keys().filter(|k| k.owner == key.owner);
            if theirs.count() >= MAX_LIFTERS {
                return Err(bad(StatusCode::INSUFFICIENT_STORAGE, "too many lifters"));
            }
        }
        Ok(self.lifters.entry(key).or_insert_with(|| Lifter {
            name: display,
            ..Default::default()
        }))
    }
}

/// Creates the lifter if they are not there yet; idempotent otherwise.
pub async fn put_lifter(
    State(store): State<Store>,
    Extension(caller): Extension<Caller>,
    Path((owner, name)): Path<(String, String)>,
) -> Result<Response, Response> {
    let (key, display) = find(&caller, EDIT, owner, &name)?;
    let name = store.lock().lifter(key, display)?.name.clone();
    store.changed();
    Ok(Json(serde_json::json!({ "name": name })).into_response())
}

/// Only the account's own: a coach may change a plan, not take the lifter
/// away.
pub async fn delete_lifter(
    State(store): State<Store>,
    Extension(caller): Extension<Caller>,
    Path((owner, name)): Path<(String, String)>,
) -> Result<Response, Response> {
    let own = caller.account.id == owner;
    let (key, _) = find(&caller, EDIT, owner, &name)?;
    if !own {
        return Err(bad(
            StatusCode::FORBIDDEN,
            "only the account they belong to can delete a lifter",
        ));
    }
    if store.lock().lifters.remove(&key).is_some() {
        store.changed();
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Saves one lift's plan, creating the lifter if needed - which is also how a
/// page puts back what the server lost.
pub async fn put_plan(
    State(store): State<Store>,
    Extension(caller): Extension<Caller>,
    Path((owner, name, lift)): Path<(String, String, String)>,
    Json(plan): Json<Plan>,
) -> Result<Response, Response> {
    let (key, display) = find(&caller, EDIT, owner, &name)?;
    let Some(lift) = Lift::parse(&lift) else {
        return Err(bad(
            StatusCode::NOT_FOUND,
            "lift must be squat, bench or deadlift",
        ));
    };
    if let Err(msg) = plan.validate() {
        return Err(bad(StatusCode::UNPROCESSABLE_ENTITY, msg));
    }
    let mut inner = store.lock();
    let rev = inner.rev + 1;
    let lifter = inner.lifter(key, display)?;
    lifter.plans.insert(lift, Saved { rev, plan });
    inner.rev = rev;
    drop(inner);
    store.changed();
    Ok(Json(serde_json::json!({ "rev": rev })).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(name: &str) -> Key {
        Key {
            owner: Some("me".into()),
            name: name.into(),
        }
    }

    fn plan() -> Plan {
        serde_json::from_str(
            r#"{"eta":"10:00","gap":10,"unit":"kg","items":[{"kind":"weight","weight":60,"reps":5}],
                "attempts":[{"weight":157.5,"low":155,"high":160}]}"#,
        )
        .unwrap()
    }

    #[test]
    fn caffeine_is_optional_and_bounded() {
        let mut p = plan();
        assert_eq!(p.caffeine, None, "plans saved before it existed still load");
        assert!(p.validate().is_ok());
        p.caffeine = Some(45.0);
        assert!(p.validate().is_ok());
        p.caffeine = Some(0.0);
        assert!(p.validate().is_ok(), "0 is with the warm-up");
        for bad in [-5.0, 241.0, f64::NAN] {
            p.caffeine = Some(bad);
            assert!(p.validate().is_err(), "{bad}");
        }
        p.caffeine = Some(10.0);
        p.caffeine_item = Some(0);
        assert!(p.validate().is_ok());
        p.caffeine_item = Some(1);
        assert!(p.validate().is_err(), "the plan has one warm-up");
    }

    #[tokio::test]
    async fn plans_and_their_boot_survive_a_restart() {
        let dir = crate::disk::temp_dir("plans");
        let path = dir.join("plans.json");
        let first = Store::open(&path).unwrap();
        let boot = first.boot().to_string();
        {
            let mut inner = first.lock();
            inner.rev = 7;
            let mut l = Lifter {
                name: "Sam Smith".into(),
                ..Default::default()
            };
            l.plans.insert(
                Lift::Bench,
                Saved {
                    rev: 7,
                    plan: plan(),
                },
            );
            inner.lifters.insert(key("sam smith"), l);
        }
        first.flush();

        let again = Store::open(&path).unwrap();
        assert_eq!(again.boot(), boot, "same data, same boot: no page restores");
        let (name, p) = again.plan(&key("sam smith"), Lift::Bench).unwrap();
        assert_eq!(name, "Sam Smith");
        assert_eq!(p, plan());
        assert_eq!(again.lock().rev, 7, "revisions carry on, never reused");

        // Losing the file is losing the data: a new boot, so pages restore.
        std::fs::remove_file(&path).unwrap();
        let fresh = Store::open(&path).unwrap();
        assert_ne!(fresh.boot(), boot);
        assert!(fresh.plan(&key("sam smith"), Lift::Bench).is_none());
    }

    #[tokio::test]
    async fn a_change_is_saved_without_a_flush() {
        let dir = crate::disk::temp_dir("plans-bg");
        let path = dir.join("plans.json");
        let store = Store::open(&path).unwrap();
        store.lock().lifters.insert(
            key("jo"),
            Lifter {
                name: "Jo".into(),
                ..Default::default()
            },
        );
        store.changed();
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        let on_disk: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(on_disk["lifters"][0]["name"], "Jo");
    }

    #[test]
    fn a_corrupt_file_stops_the_start_rather_than_being_overwritten() {
        let dir = crate::disk::temp_dir("plans-bad");
        let path = dir.join("plans.json");
        std::fs::write(&path, b"{\"version\":1,\"lifters\":").unwrap();
        assert!(Store::open(&path).is_err());
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"{\"version\":1,\"lifters\":",
            "left alone"
        );
    }

    // The file the server wrote before there were accounts.
    #[tokio::test]
    async fn plans_from_before_accounts_wait_for_the_owner() {
        let dir = crate::disk::temp_dir("plans-v1");
        let path = dir.join("plans.json");
        let old = serde_json::json!({
            "version": 1, "boot": "b", "rev": 3,
            "lifters": [
                {"name": "Alex", "plans": {}},
                {"name": "Sam", "plans": {"bench": {"rev": 3, "plan": plan()}}},
            ],
        });
        std::fs::write(&path, old.to_string()).unwrap();
        let store = Store::open(&path).unwrap();
        assert!(store.plan(&key("sam"), Lift::Bench).is_none());
        // Still nobody's after a restart that nobody signed in before.
        store.flush();
        let store = Store::open(&path).unwrap();
        assert!(store.claim("me"));
        assert_eq!(store.plan(&key("sam"), Lift::Bench).unwrap().1, plan());
        assert!(!store.claim("somebody else"), "claimed once");
        store.flush();
        let store = Store::open(&path).unwrap();
        assert_eq!(store.lock().lifters.len(), 2);
        assert!(store.plan(&key("sam"), Lift::Bench).is_some());
    }

    #[tokio::test]
    async fn a_deleted_account_takes_its_lifters_with_it() {
        let dir = crate::disk::temp_dir("plans-forget");
        let path = dir.join("plans.json");
        let store = Store::open(&path).unwrap();
        for owner in [None, Some("me"), Some("other")] {
            let owner = owner.map(String::from);
            let name = "sam".to_string();
            let lifter = Lifter {
                name: "Sam".into(),
                ..Default::default()
            };
            store.lock().lifters.insert(Key { owner, name }, lifter);
        }
        assert!(store.forget(&["me".into(), "never here".into()]));
        assert!(!store.forget(&["me".into()]), "nothing left to do");
        store.flush();
        let again = Store::open(&path).unwrap();
        let owners: Vec<_> = again
            .lock()
            .lifters
            .keys()
            .map(|k| k.owner.clone())
            .collect();
        assert_eq!(owners, [None, Some("other".into())]);
    }

    #[test]
    fn a_newer_file_is_refused() {
        let dir = crate::disk::temp_dir("plans-v3");
        let path = dir.join("plans.json");
        std::fs::write(&path, r#"{"version":3,"boot":"b","rev":0,"lifters":[]}"#).unwrap();
        assert!(Store::open(&path).is_err());
    }
}

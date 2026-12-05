// Powerlifting warm-up timer.
//
// The schedule is worked out here, in the browser: the last warm-up starts one
// gap before the platform, the one before it one gap earlier, and so on. Each
// item may override the default gap, which is the time from starting that item
// to starting whatever comes after it.
//
// Plans belong to a lifter and a lift (squat, bench, deadlift) and are saved to
// the server, in memory, so any device can open them - a coach sets them up,
// the lifter watches the countdown. The server forgets everything on a restart
// or a deploy, so this page also keeps a copy of every plan it has seen in
// localStorage, and puts back any the server has lost.
"use strict";

const MINUTE = 60 * 1000;
const LIFTS = ["squat", "bench", "deadlift"];
const LIFT_NAMES = { squat: "Squat", bench: "Bench", deadlift: "Deadlift" };
const POLL_MS = 10 * 1000;
const SAVE_DELAY_MS = 400;

const CACHE_KEY = "warmups.plans.v2"; // { "<lifter key>": { name, plans: { lift: plan } } }
const CURRENT_KEY = "warmups.current.v2"; // { name, lift }
const LEGACY_KEY = "warmups.v1"; // the single list from before lifters existed

// ------------------------------------------------------------- new plans

// Minutes between warm-ups when neither the plan nor the item says otherwise.
const DEFAULT_GAP = 10;

// A new plan has a platform time and a gap but no warm-ups: anything filled in
// for the lifter would only be something to edit or delete first.
function blankPlan(unit = "kg") {
  return { eta: roundedEta(), gap: String(DEFAULT_GAP), unit, items: [], attempts: blankAttempts(), caffeine: "", caffeinePin: "" };
}

// --------------------------------------------------------------- attempts
//
// Opener, second and third. Each is an exact weight, or a range (low-high)
// with the weight the lifter means to take by default; in a range, `weight`
// is that default.

const ATTEMPT_NAMES = ["Opener", "Second", "Third"];

function blankAttempts() {
  return ATTEMPT_NAMES.map(() => ({ mode: "exact", weight: "", low: "", high: "" }));
}

const kgs = (n) => `${+n.toFixed(2)}`;

// "150 kg", "157.5 kg (155–160)", or "" when nothing is entered.
function attemptLabel(a, unit) {
  const w = num(a.weight);
  const lo = num(a.low);
  const hi = num(a.high);
  const range = a.mode === "range" && lo !== null && hi !== null;
  if (w === null) return range ? `${kgs(lo)}–${kgs(hi)} ${unit}` : "";
  return range ? `${kgs(w)} ${unit} (${kgs(lo)}–${kgs(hi)})` : `${kgs(w)} ${unit}`;
}

// What is safe to send: the server refuses a half range, an upside-down one
// or a default outside it, so those are sent as far as they are valid and the
// inputs keep the rest until it is fixed.
function attemptToWire(a) {
  const ok = (v) => {
    const n = num(v);
    return n !== null && n <= 2000 ? n : null;
  };
  const weight = ok(a.weight);
  const lo = ok(a.low);
  const hi = ok(a.high);
  if (a.mode === "range" && lo !== null && hi !== null && lo <= hi) {
    return { weight: weight !== null && weight >= lo && weight <= hi ? weight : null, low: lo, high: hi };
  }
  return { weight, low: null, high: null };
}

// An hour from now, on a five-minute boundary, as a starting point.
function roundedEta() {
  const d = new Date(Date.now() + 60 * MINUTE);
  d.setMinutes(Math.ceil(d.getMinutes() / 5) * 5, 0, 0);
  return hhmm(d);
}

let nextId = 1;
function withId(item) {
  return { kind: "weight", weight: "", reps: "", text: "", gap: "", ...item, id: nextId++ };
}

// ------------------------------------------------- the page's plan <-> wire
//
// The page keeps what is in the inputs, as typed; the server keeps numbers.

const str = (v) => (v === null || v === undefined ? "" : String(v));

function fromWire(p) {
  const items = (p.items || []).map((i) =>
    withId({
      kind: i.kind === "other" ? "other" : "weight",
      weight: str(i.weight),
      reps: str(i.reps),
      text: i.text || "",
      gap: str(i.gap),
    }),
  );
  const pinned = Number.isInteger(p.caffeine_item) ? items[p.caffeine_item] : null;
  return {
    eta: p.eta,
    gap: str(p.gap),
    unit: p.unit === "lb" ? "lb" : "kg",
    items,
    caffeinePin: pinned ? pinned.id : "",
    attempts: blankAttempts().map((blank, i) => {
      const a = (p.attempts || [])[i];
      if (!a) return blank;
      const range = a.low !== null && a.low !== undefined && a.high !== null && a.high !== undefined;
      return { mode: range ? "range" : "exact", weight: str(a.weight), low: str(a.low), high: str(a.high) };
    }),
    caffeine: str(p.caffeine),
  };
}

// null when the plan cannot be saved as it stands (no platform time yet).
function toWire(p) {
  if (!/^\d{2}:\d{2}$/.test(p.eta || "")) return null;
  const minutes = (v) => {
    const n = num(v);
    return n !== null && n <= 180 ? n : null;
  };
  return {
    eta: p.eta,
    gap: minutes(p.gap) ?? DEFAULT_GAP,
    unit: p.unit,
    items: p.items.slice(0, 40).map((i) => {
      const weight = num(i.weight);
      const reps = num(i.reps);
      return {
        kind: i.kind,
        weight: weight !== null && weight <= 2000 ? weight : null,
        reps: reps !== null && reps <= 100 ? Math.round(reps) : null,
        text: (i.text || "").slice(0, 80),
        gap: minutes(i.gap),
      };
    }),
    attempts: (p.attempts || blankAttempts()).map(attemptToWire),
    caffeine: caffeineMinutes(p),
    caffeine_item: pinIndex(p) !== null && pinIndex(p) < 40 ? pinIndex(p) : null,
  };
}

// ---------------------------------------------------------- local copies

const lifterKey = (name) => name.trim().toLowerCase();

function readJSON(key, fallback) {
  try {
    const v = JSON.parse(localStorage.getItem(key));
    return v ?? fallback;
  } catch (_) {
    return fallback;
  }
}
function writeJSON(key, value) {
  try {
    localStorage.setItem(key, JSON.stringify(value));
  } catch (_) {
    // Private browsing can refuse writes; the server copy still works.
  }
}

function cached(name) {
  return readJSON(CACHE_KEY, {})[lifterKey(name)];
}
function cachePlan(name, lift, wire) {
  const all = readJSON(CACHE_KEY, {});
  const entry = (all[lifterKey(name)] ??= { name, plans: {} });
  entry.name = name;
  entry.plans[lift] = wire;
  writeJSON(CACHE_KEY, all);
}
// Records that the server run `boot` had this lifter. If that same run later
// says they are missing, they were deleted rather than forgotten.
function markSeen(name) {
  if (!serverBoot) return;
  const all = readJSON(CACHE_KEY, {});
  const entry = (all[lifterKey(name)] ??= { name, plans: {} });
  entry.boot = serverBoot;
  writeJSON(CACHE_KEY, all);
}
function deletedHere(name) {
  const boot = cached(name)?.boot;
  return !!boot && boot === serverBoot;
}
function uncache(name) {
  const all = readJSON(CACHE_KEY, {});
  delete all[lifterKey(name)];
  writeJSON(CACHE_KEY, all);
}

// The page before lifters kept one list. It becomes the first lifter's squat
// plan, once, rather than being lost.
function takeLegacy() {
  const old = readJSON(LEGACY_KEY, null);
  if (!old || !Array.isArray(old.items)) return null;
  try {
    localStorage.removeItem(LEGACY_KEY);
  } catch (_) {
    // Nothing to do; worst case it is offered again.
  }
  return {
    eta: old.eta,
    gap: str(old.gap),
    unit: old.unit === "lb" ? "lb" : "kg",
    items: old.items.map((i) => withId({ ...i, weight: str(i.kg), reps: str(i.reps), gap: str(i.gap) })),
    attempts: blankAttempts(),
    caffeine: "",
    caffeinePin: "",
  };
}

// ------------------------------------------------------------------ server

const enc = encodeURIComponent;
let serverBoot = null; // which set of plans the server holds; new if it lost them
let serverPush = null; // which push key subscriptions must be made against

async function api(method, path, body) {
  const res = await fetch(path, {
    method,
    headers: body ? { "Content-Type": "application/json" } : {},
    body: body ? JSON.stringify(body) : undefined,
  });
  serverBoot = res.headers.get("X-Warmups-Boot") || serverBoot;
  serverPush = res.headers.get("X-Warmups-Push") || serverPush;
  if (res.status === 404 && method === "GET") return null;
  if (!res.ok) {
    let msg = `HTTP ${res.status}`;
    try {
      msg = (await res.json()).error || msg;
    } catch (_) {
      // Not JSON; the status will do.
    }
    throw new Error(msg);
  }
  return res.status === 204 ? null : res.json();
}

// ---------------------------------------------------------------- the maths

function num(v) {
  const n = typeof v === "number" ? v : parseFloat(v);
  return Number.isFinite(n) && n > 0 ? n : null;
}

// The platform time as a Date. The ETA is a wall-clock time, so it means today
// unless that is more than twelve hours ago, which happens when a session runs
// past midnight or the page is opened the evening before.
function platformTime(eta, now) {
  const m = /^(\d{1,2}):(\d{2})/.exec(eta || "");
  if (!m) return null;
  const d = new Date(now);
  d.setHours(Number(m[1]), Number(m[2]), 0, 0);
  if (now - d > 12 * 60 * MINUTE) d.setDate(d.getDate() + 1);
  return d;
}

// Returns { platform, rows: [{ item, start, end }] }, rows in lifting order.
function schedule(p, now) {
  const platform = platformTime(p.eta, now);
  if (!platform) return null;
  const fallback = num(p.gap) ?? DEFAULT_GAP;
  const rows = [];
  let next = platform.getTime();
  for (let i = p.items.length - 1; i >= 0; i--) {
    const item = p.items[i];
    const gap = num(item.gap) ?? fallback;
    const start = next - gap * MINUTE;
    rows.unshift({ item, start: new Date(start), end: new Date(next) });
    next = start;
  }
  return { platform, rows };
}

// -------------------------------------------------------------- formatting

const pad = (n) => String(n).padStart(2, "0");
function hhmm(d) {
  return `${pad(d.getHours())}:${pad(d.getMinutes())}`;
}
function hhmmss(d) {
  return `${hhmm(d)}:${pad(d.getSeconds())}`;
}
function countdown(ms) {
  const total = Math.max(0, Math.ceil(ms / 1000));
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  const sec = total % 60;
  return h > 0 ? `${h}:${pad(m)}:${pad(sec)}` : `${m}:${pad(sec)}`;
}
// Whole minutes left, never rounded up: "in 4 min" while the countdown reads
// 4:59, as a clock would.
function minutes(ms) {
  const m = Math.floor(Math.max(0, Math.ceil(ms / 1000)) / 60);
  if (m < 60) return `${m} min`;
  return `${Math.floor(m / 60)} h ${pad(m % 60)} min`;
}
function label(item) {
  if (item.kind === "other") return (item.text || "").trim() || "Warm-up";
  const w = num(item.weight);
  const reps = num(item.reps);
  if (w === null && reps === null) return "Weight";
  const ws = w === null ? "?" : `${+w.toFixed(2)} ${plan.unit}`;
  return reps === null ? ws : `${ws} × ${reps}`;
}

// ------------------------------------------------------------------ state

const $ = (id) => document.getElementById(id);

let lifters = []; // [{ name, lifts }] as the server last listed them
let current = null; // { name, lift } or null
let plan = null; // the open plan, as the inputs hold it
let rev = 0; // the server's revision of the open plan; 0 when it has none
let saveTimer = null;
let saving = null; // the in-flight save, so a switch can wait for it
let dirty = false; // edited since the last successful save

function setSync(text, error = false) {
  const el = $("sync");
  el.textContent = text;
  el.classList.toggle("error", error);
}

// ---------------------------------------------------------------- saving

function edited() {
  dirty = true;
  const wire = toWire(plan);
  if (wire && current) cachePlan(current.name, current.lift, wire);
  clearTimeout(saveTimer);
  saveTimer = setTimeout(save, SAVE_DELAY_MS);
  setSync("Saving…");
  renderCaffeinePin();
  renderSchedule();
  renderPlates();
}

async function save() {
  clearTimeout(saveTimer);
  saveTimer = null;
  if (!current || !dirty) return;
  const wire = toWire(plan);
  if (!wire) {
    setSync("Set the platform time to save.", true);
    return;
  }
  const { name, lift } = current;
  dirty = false;
  saving = api("PUT", `/api/lifters/${enc(name)}/${lift}`, wire)
    .then((r) => {
      markSeen(name);
      if (current && current.name === name && current.lift === lift) rev = r.rev;
      setSync(`Saved · ${name} · ${LIFT_NAMES[lift]}`);
    })
    .catch((e) => {
      dirty = true;
      setSync(`Not saved (${e.message}) — kept on this phone, will retry.`, true);
    })
    .finally(() => {
      saving = null;
    });
  await saving;
}

// Before switching lifter or lift: nothing typed is dropped.
async function flush() {
  if (saveTimer) await save();
  else if (saving) await saving;
}

// ---------------------------------------------------------------- loading

async function refreshLifters() {
  try {
    lifters = (await api("GET", "/api/lifters")) || [];
  } catch (_) {
    return; // Keep the last list; the sync line says what is wrong.
  }
  renderLifters();
}

// Puts back every plan this phone holds for a lifter that the server does not
// - after a restart, all of them.
async function restore(name, serverPlans) {
  const mine = cached(name);
  if (!mine) return serverPlans;
  const plans = { ...serverPlans };
  for (const lift of LIFTS) {
    if (plans[lift] || !mine.plans[lift]) continue;
    try {
      const r = await api("PUT", `/api/lifters/${enc(name)}/${lift}`, mine.plans[lift]);
      plans[lift] = { rev: r.rev, plan: mine.plans[lift] };
      markSeen(name);
    } catch (_) {
      // Offline; the local copy is still shown below.
    }
  }
  return plans;
}

async function open(name, lift) {
  await flush();
  current = { name, lift };
  writeJSON(CURRENT_KEY, current);
  const url = new URL(location.href);
  url.searchParams.set("lifter", name);
  url.searchParams.set("lift", lift);
  history.replaceState(null, "", url);

  setSync("Loading…");
  let plans = {};
  let online = true;
  try {
    const lifter = await api("GET", `/api/lifters/${enc(name)}`);
    if (!lifter && deletedHere(name)) {
      closeLifter(`${cached(name)?.name || name} was deleted.`);
      return;
    }
    if (lifter) markSeen(lifter.name);
    plans = await restore(name, lifter ? lifter.plans : {});
    if (lifter) current.name = lifter.name;
  } catch (_) {
    online = false;
  }
  // The user may have switched again while that was in flight.
  if (!current || current.lift !== lift || lifterKey(current.name) !== lifterKey(name)) return;

  const saved = plans[lift];
  const mine = cached(name)?.plans?.[lift];
  dirty = false;
  if (saved) {
    plan = fromWire(saved.plan);
    rev = saved.rev;
  } else if (mine) {
    plan = fromWire(mine);
    rev = 0;
  } else {
    // A new plan starts empty, in whichever unit this lifter uses.
    const unit = Object.values(plans)[0]?.plan?.unit || plan?.unit || "kg";
    plan = blankPlan(unit);
    rev = 0;
  }
  setSync(
    online
      ? saved
        ? `Saved · ${current.name} · ${LIFT_NAMES[lift]}`
        : `${current.name} · ${LIFT_NAMES[lift]} — new plan; add warm-ups to save.`
      : "Offline — showing this phone's copy.",
    !online,
  );
  renderPlan();
  refreshLifters();
  if (online) notifyFollow();
}

// Another device may be editing the same plan. Its changes are taken only
// when this page has nothing unsaved and nobody is typing into it.
async function poll() {
  if (!current || saving || saveTimer) return;
  const notify = readJSON(NOTIFY_KEY, {});
  // The server's push key changed (it lost push.json, or has no disk):
  // this phone's subscription is dead, so make a new one.
  if (notify.on && serverPush && notify.key !== serverPush) notifyFollow();
  if (dirty) {
    await save(); // An earlier save failed; try it again.
    return;
  }
  if (document.querySelector("#plan :focus")) return;
  try {
    const lifter = await api("GET", `/api/lifters/${enc(current.name)}`);
    if (!lifter) {
      if (deletedHere(current.name)) {
        closeLifter(`${current.name} was deleted on another device.`);
      } else {
        // The server restarted and forgot them: put this phone's copy back.
        await restore(current.name, {});
        refreshLifters();
      }
      return;
    }
    markSeen(lifter.name);
    const saved = lifter.plans[current.lift];
    if (saved && saved.rev > rev && !dirty && !saveTimer && !saving) {
      plan = fromWire(saved.plan);
      rev = saved.rev;
      cachePlan(current.name, current.lift, saved.plan);
      renderPlan();
      setSync(`Updated from another device · ${hhmm(new Date())}`);
    }
  } catch (_) {
    // Offline for a moment; the next poll will try again.
  }
}

// ------------------------------------------------------------------ render

function renderLifters() {
  const sel = $("lifter");
  const names = lifters.map((l) => l.name);
  if (current && !names.some((n) => lifterKey(n) === lifterKey(current.name))) {
    names.push(current.name); // Being restored, or offline: still show it.
  }
  names.sort((a, b) => a.localeCompare(b));
  const opts = [new Option("Choose a lifter…", "")];
  for (const n of names) opts.push(new Option(n, n));
  sel.replaceChildren(...opts);
  sel.value = current ? names.find((n) => lifterKey(n) === lifterKey(current.name)) || "" : "";

  $("delete-lifter").hidden = !current;
  renderNotify();
  $("lifts").hidden = !current;
  $("empty").hidden = !!current;
  $("plan").hidden = !current || !plan;
  document.querySelectorAll("[data-lift]").forEach((b) =>
    b.setAttribute("aria-pressed", String(!!current && b.dataset.lift === current.lift)),
  );
}

function renderPlan() {
  $("eta").value = plan.eta;
  $("gap").value = plan.gap;
  $("caffeine").value = plan.caffeine ?? "";
  renderCaffeinePin();
  $("unit").value = plan.unit;
  renderLifters();
  renderItems();
  renderAttempts();
  renderSchedule();
  renderPlates();
}

function renderAttempts() {
  const list = $("attempts");
  const tpl = $("attempt-template");
  list.replaceChildren();
  plan.attempts.forEach((a, i) => {
    const li = tpl.content.firstElementChild.cloneNode(true);
    li.dataset.index = i;
    li.dataset.mode = a.mode;
    li.querySelector(".attempt-name").textContent = ATTEMPT_NAMES[i];
    li.querySelector(".attempt-mode").value = a.mode;
    for (const f of ["weight", "low", "high"]) {
      li.querySelectorAll(`.a-${f}`).forEach((input) => (input.value = a[f]));
    }
    li.querySelectorAll(".unit-label").forEach((u) => (u.textContent = plan.unit));
    list.append(li);
  });
  checkAttempts();
}

// Flags a range that cannot be saved as entered, rather than failing quietly.
function checkAttempts() {
  document.querySelectorAll("#attempts .attempt").forEach((li) => {
    const a = plan.attempts[Number(li.dataset.index)];
    const lo = num(a.low);
    const hi = num(a.high);
    const w = num(a.weight);
    let msg = "";
    if (a.mode === "range") {
      if ((lo === null) !== (hi === null)) msg = "Enter both ends of the range.";
      else if (lo !== null && lo > hi) msg = "The low end is above the high end.";
      else if (w !== null && lo !== null && (w < lo || w > hi)) msg = "The default should be inside the range.";
    }
    li.querySelector(".attempt-error").textContent = msg;
  });
}

function wireAttempts() {
  const list = $("attempts");
  list.addEventListener("input", (e) => {
    const li = e.target.closest(".attempt");
    if (!li) return;
    const a = plan.attempts[Number(li.dataset.index)];
    for (const f of ["weight", "low", "high"]) {
      if (e.target.classList.contains(`a-${f}`)) {
        a[f] = e.target.value;
        // The exact and range rows share the weight; keep the hidden one level.
        li.querySelectorAll(`.a-${f}`).forEach((i) => i !== e.target && (i.value = e.target.value));
      }
    }
    checkAttempts();
    edited();
  });
  list.addEventListener("change", (e) => {
    if (!e.target.classList.contains("attempt-mode")) return;
    const li = e.target.closest(".attempt");
    const a = plan.attempts[Number(li.dataset.index)];
    a.mode = e.target.value;
    li.dataset.mode = a.mode;
    checkAttempts();
    edited();
  });
}

function renderItems() {
  const list = $("items");
  const tpl = $("item-template");
  list.replaceChildren();
  plan.items.forEach((item, index) => {
    const li = tpl.content.firstElementChild.cloneNode(true);
    li.dataset.id = item.id;
    li.dataset.kind = item.kind;
    li.querySelector(".kind").value = item.kind;
    li.querySelector(".weight").value = item.weight;
    li.querySelector(".reps").value = item.reps;
    li.querySelector(".text").value = item.text;
    li.querySelector(".unit-label").textContent = plan.unit;
    const gap = li.querySelector(".item-gap");
    gap.value = item.gap;
    gap.placeholder = String(num(plan.gap) ?? DEFAULT_GAP);
    li.querySelector(".up").disabled = index === 0;
    li.querySelector(".down").disabled = index === plan.items.length - 1;
    list.append(li);
  });
}

function renderSchedule() {
  const now = new Date();
  $("clock").textContent = hhmmss(now);
  if (!plan || !current) return;

  const sched = schedule(plan, now);
  const ol = $("schedule");
  ol.replaceChildren();
  if (!sched) {
    setNow("Set the time", "When are you on the platform?", "", "");
    $("summary").textContent = "";
    return;
  }

  const t = now.getTime();
  const lift = LIFT_NAMES[current.lift];
  const opener = attemptLabel(plan.attempts[0], plan.unit);
  const entries = [
    ...sched.rows.map((r) => ({ what: label(r.item), start: r.start })),
    {
      what: `First ${lift.toLowerCase()} attempt${opener ? ` — ${opener}` : ""}`,
      start: sched.platform,
      platform: true,
    },
  ];
  // The entry in progress is the last one that has started.
  let cur = -1;
  entries.forEach((e, i) => {
    if (e.start.getTime() <= t) cur = i;
  });

  // Caffeine is a cue alongside the warm-ups, not a step in them: it is
  // listed in time order but never becomes "now" or "next".
  const caffeine = caffeineAt(plan, sched);
  const rows = entries.map((e, i) => ({ ...e, i }));
  if (caffeine) {
    const at = rows.findIndex((r) => r.start >= caffeine);
    rows.splice(at === -1 ? rows.length : at, 0, { what: "☕ Caffeine", start: caffeine, cue: true });
  }

  rows.forEach((e) => {
    const i = e.cue ? null : e.i;
    const li = document.createElement("li");
    if (e.platform) li.classList.add("platform");
    if (e.cue) {
      li.classList.add("cue");
      if (caffeineNow(caffeine, t)) li.classList.add("current");
      else if (caffeine.getTime() <= t) li.classList.add("done");
    }
    if (!e.cue && i < cur) li.classList.add("done");
    if (!e.cue && i === cur) li.classList.add("current");
    if (!e.cue && i === cur + 1) li.classList.add("next");
    const time = document.createElement("span");
    time.className = "time";
    time.textContent = hhmm(e.start);
    const what = document.createElement("span");
    what.className = "what";
    what.textContent = e.what;
    const rel = document.createElement("span");
    rel.className = "rel";
    const dt = e.start.getTime() - t;
    const now = e.cue ? caffeineNow(caffeine, t) : i === cur;
    rel.textContent = now ? "now" : dt > 0 ? `in ${minutes(dt)}` : "";
    li.append(time, what, rel);
    ol.append(li);
  });

  const first = entries[0].start;
  $("summary").textContent = sched.rows.length
    ? `Start warming up at ${hhmm(first)} — ${minutes(sched.platform - first)} before the platform.`
    : "Add some warm-ups below.";

  const who = `${current.name} · ${lift}`;
  if (!sched.rows.length) {
    setNow(who, "Add your warm-ups below", countdown(sched.platform - t), `to the platform at ${hhmm(sched.platform)}`);
  } else if (cur === -1) {
    setNow(`${who} — start warming up in`, entries[0].what, countdown(first - t), `at ${hhmm(first)}`);
  } else if (entries[cur].platform) {
    setNow(who, opener ? `On the platform — ${opener}` : "On the platform", "Go!", `since ${hhmm(sched.platform)}`);
  } else {
    const next = entries[cur + 1];
    setNow(`${who} — now: ${entries[cur].what}`, `Next: ${next.what}`, countdown(next.start - t), `at ${hhmm(next.start)}`);
  }

  const cue = $("now-cue");
  if (caffeineNow(caffeine, t)) {
    cue.textContent = "☕ Take your caffeine now";
    cue.classList.add("due");
  } else if (caffeine && caffeine.getTime() > t) {
    cue.textContent = `☕ Caffeine at ${hhmm(caffeine)} — in ${countdown(caffeine - t)}`;
    cue.classList.remove("due");
  } else {
    cue.textContent = "";
  }
  cue.hidden = !cue.textContent;
}

// ---------------------------------------------------------------- caffeine
//
// Minutes before the first attempt, or before a warm-up it is pinned to (the
// first warm-up is the start of warming up); blank for none, 0 for "with it".
// The page pins by item ID so the pin follows a warm-up that is moved; the
// server stores its index. The server sends the same reminder as a
// notification (src/push.rs).

const MAX_CAFFEINE = 240;
// How long the reminder stays up once it is due.
const CAFFEINE_SHOWN = 5 * MINUTE;

function caffeineMinutes(p) {
  if (String(p.caffeine ?? "").trim() === "") return null;
  const n = Number(p.caffeine);
  return Number.isFinite(n) && n >= 0 && n <= MAX_CAFFEINE ? n : null;
}
function pinIndex(p) {
  const i = p.caffeinePin === "" || p.caffeinePin === undefined ? -1 : p.items.findIndex((it) => it.id === p.caffeinePin);
  return i === -1 ? null : i;
}
function caffeineAt(p, sched) {
  const m = caffeineMinutes(p);
  if (m === null) return null;
  const i = pinIndex(p);
  const anchor = i === null ? sched.platform : sched.rows[i].start;
  return new Date(anchor.getTime() - m * MINUTE);
}
// The "before" choices follow the warm-ups as they are added, edited, moved
// and deleted; a pin to a deleted warm-up falls back to the first attempt.
function renderCaffeinePin() {
  const sel = $("caffeine-pin");
  if (pinIndex(plan) === null) plan.caffeinePin = "";
  const opts = [["", "First attempt"]];
  plan.items.forEach((it, i) => opts.push([String(it.id), i === 0 ? `Start of warm-ups (${label(it)})` : label(it)]));
  const same = sel.options.length === opts.length && opts.every(([v, t], i) => sel.options[i].value === v && sel.options[i].text === t);
  if (!same) {
    sel.replaceChildren(...opts.map(([v, t]) => new Option(t, v)));
  }
  sel.value = String(plan.caffeinePin);
}
function caffeineNow(at, t) {
  return !!at && at.getTime() <= t && t - at.getTime() < CAFFEINE_SHOWN;
}

function setNow(lbl, what, count, sub) {
  $("now-label").textContent = lbl;
  $("now-what").textContent = what;
  $("now-countdown").textContent = count;
  $("now-sub").textContent = sub;
}

function findItem(el) {
  const li = el.closest(".item");
  if (!li) return [null, -1];
  const index = plan.items.findIndex((i) => String(i.id) === li.dataset.id);
  return [plan.items[index], index];
}

// -------------------------------------------------------- plate calculator

// Competition plates, heaviest first, in kg. Every bar's worth of them is
// assumed to be on hand, as it is in a warm-up room. Lifts are always taken
// in multiples of 2.5 kg, so 1.25 a side is the smallest plate ever needed;
// anything finer shows as "short" with the nearest loadable weight.
const PLATES = [25, 20, 15, 10, 5, 2.5, 1.25];
const POWER_BAR = 20;
const COLLAR = 2.5; // each; a pair is 5 kg
const PLATES_KEY = "warmups.plates.v1"; // { squat: { bar, collars }, ..., open }

function plateSettings(lift) {
  const all = readJSON(PLATES_KEY, {});
  const mine = all[lift] || {};
  // Only squats have a choice of bar; bench and deadlift use the power bar.
  const bar = lift === "squat" && mine.bar === 25 ? 25 : POWER_BAR;
  return { bar, collars: !!mine.collars, open: !!all.open };
}
function savePlateSettings(lift, change) {
  const all = readJSON(PLATES_KEY, {});
  if ("open" in change) all.open = change.open;
  else all[lift] = { ...(all[lift] || {}), ...change };
  writeJSON(PLATES_KEY, all);
}

// What goes on each side for `total` kg, or why it cannot be loaded.
function loadBar(total, bar, collars) {
  const fixed = bar + (collars ? 2 * COLLAR : 0);
  if (total < fixed - 1e-9) return { error: `less than the bar${collars ? " and collars" : ""} (${fixed} kg)` };
  // In grams, as integers: rounding kg to two places turned a 0.125 kg
  // remainder into 0.13 and reported "0.26 kg short" for a 0.25 gap.
  let left = Math.round(((total - fixed) * 1000) / 2);
  const side = [];
  for (const p of PLATES) {
    const g = Math.round(p * 1000);
    while (left >= g) {
      side.push(p);
      left -= g;
    }
  }
  return { side, short: (left * 2) / 1000 };
}

// One side of the bar as coloured squares, inside to outside, then the collar.
function plateChips(side, collars) {
  const wrap = document.createElement("span");
  wrap.className = "load";
  if (!side.length) {
    const e = document.createElement("span");
    e.className = "empty";
    e.textContent = "Empty bar";
    wrap.append(e);
  }
  for (const p of side) {
    const chip = document.createElement("span");
    const cls = p >= 2.5 ? `p${String(p).replace(".", "_")}` : "small";
    chip.className = `plate ${cls}`;
    chip.textContent = String(p);
    wrap.append(chip);
  }
  if (collars) {
    const c = document.createElement("span");
    c.className = "plate collar";
    c.textContent = "c";
    c.title = "2.5 kg collar";
    wrap.append(c);
  }
  return wrap;
}

function describeLoad(total, bar, collars) {
  const r = loadBar(total, bar, collars);
  if (r.error) return { text: "", note: r.error, side: null };
  const parts = [];
  for (const p of r.side) {
    const last = parts[parts.length - 1];
    if (last && last.p === p) last.n++;
    else parts.push({ p, n: 1 });
  }
  const text = parts.length ? parts.map(({ p, n }) => (n > 1 ? `${n}×${p}` : `${p}`)).join(" + ") + " a side" : "Empty bar";
  const extras = [];
  if (r.short) extras.push(`${+r.short.toFixed(2)} kg short — nearest is ${+(total - r.short).toFixed(2)} kg`);
  return { text, note: extras.join(" · "), side: r.side };
}

// The squares, with the plain-text version for screen readers.
function loadView(d, collars) {
  if (!d.side) return document.createTextNode("");
  const chips = plateChips(d.side, collars);
  chips.setAttribute("role", "img");
  chips.setAttribute("aria-label", d.text + (collars ? ", with collars" : ""));
  return chips;
}

function renderPlates() {
  if (!plan || !current) return;
  const { bar, collars } = plateSettings(current.lift);
  const squat = current.lift === "squat";
  $("bar-field").hidden = !squat;
  $("bar-fixed").hidden = squat;
  $("bar").value = String(bar);
  $("collars").checked = collars;

  const lb = plan.unit === "lb";
  $("plates-lb").hidden = !lb;
  const list = $("plate-list");
  list.replaceChildren();
  if (!lb) {
    const rows = plan.items
      .filter((i) => i.kind === "weight" && num(i.weight) !== null)
      .map((i) => ({ w: num(i.weight), what: "" }));
    plan.attempts.forEach((a, i) => {
      const w = num(a.weight);
      if (w === null) return;
      const lo = num(a.low);
      const hi = num(a.high);
      const range = a.mode === "range" && lo !== null && hi !== null ? ` (range ${kgs(lo)}–${kgs(hi)})` : "";
      rows.push({ w, what: `${ATTEMPT_NAMES[i]}${range}` });
    });
    for (const { w, what } of rows) {
      const d = describeLoad(w, bar, collars);
      if (what) d.note = d.note ? `${what} · ${d.note}` : what;
      const li = document.createElement("li");
      const total = document.createElement("span");
      total.className = "total";
      total.textContent = `${+w.toFixed(2)} kg`;
      const how = document.createElement("span");
      const side = document.createElement("span");
      side.className = "side";
      side.append(loadView(d, collars));
      how.append(side);
      if (d.note) {
        const note = document.createElement("div");
        note.className = "note";
        note.textContent = d.note;
        how.append(note);
      }
      li.append(total, how);
      list.append(li);
    }
  }
  const target = num($("plate-target").value);
  const out = $("plate-result");
  out.replaceChildren();
  if (target !== null && !lb) {
    const d = describeLoad(target, bar, collars);
    out.append(loadView(d, collars));
    if (d.note) {
      const note = document.createElement("div");
      note.className = "note";
      note.textContent = d.note;
      out.append(note);
    }
  }
}

function wirePlates() {
  // Once, here: setting it on every render would race the toggle event a
  // click queues, and snap the calculator shut under the user's finger.
  $("plates").open = !!readJSON(PLATES_KEY, {}).open;
  $("plates").addEventListener("toggle", (e) => {
    if (current) savePlateSettings(current.lift, { open: e.target.open });
  });
  $("bar").addEventListener("change", (e) => {
    savePlateSettings(current.lift, { bar: Number(e.target.value) });
    renderPlates();
  });
  $("collars").addEventListener("change", (e) => {
    savePlateSettings(current.lift, { collars: e.target.checked });
    renderPlates();
  });
  $("plate-target").addEventListener("input", renderPlates);
}

// ----------------------------------------------------------- notifications
//
// A page cannot remind anyone once the phone locks - its timers stop - so the
// server sends them as web push, and sw.js shows them. Each phone follows one
// lifter and lift: whichever is open here, following along when it changes.
// The server keeps subscriptions on disk; if it ever loses them its push key
// changes too (the X-Warmups-Push header), and the page re-subscribes.

const NOTIFY_KEY = "warmups.notify.v1"; // { on, boot }

function notifySupported() {
  return "serviceWorker" in navigator && "PushManager" in window && "Notification" in window;
}

function b64ToBytes(b64) {
  const s = atob(b64.replace(/-/g, "+").replace(/_/g, "/").padEnd(Math.ceil(b64.length / 4) * 4, "="));
  return Uint8Array.from(s, (c) => c.charCodeAt(0));
}
function bytesToB64(buf) {
  return btoa(String.fromCharCode(...new Uint8Array(buf))).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

function renderNotify() {
  const field = $("notify-field");
  const hint = $("notify-hint");
  if (!current) {
    field.hidden = true;
    hint.hidden = true;
    return;
  }
  if (!notifySupported()) {
    field.hidden = true;
    const ios = /iPhone|iPad|iPod/.test(navigator.userAgent);
    hint.textContent = ios
      ? "For notifications on iPhone: tap Share → Add to Home Screen, then open Warm-ups from there."
      : "This browser can't show notifications.";
    hint.hidden = false;
    return;
  }
  field.hidden = false;
  const on = !!readJSON(NOTIFY_KEY, {}).on;
  $("notify").checked = on;
  $("notify-label").textContent = on
    ? `Notifying this phone for ${current.name} · ${LIFT_NAMES[current.lift]}`
    : `Notify this phone when each of ${current.name}'s warm-ups is due`;
  hint.hidden = !(on && Notification.permission === "denied");
  if (!hint.hidden) hint.textContent = "Notifications are blocked for this site in your browser's settings.";
}

// Subscribes (or re-points) this phone at the open lifter and lift.
async function notifyOn({ ask }) {
  if (!current || !notifySupported()) return false;
  let perm = Notification.permission;
  if (perm === "default" && ask) perm = await Notification.requestPermission();
  if (perm !== "granted") {
    writeJSON(NOTIFY_KEY, { on: false });
    renderNotify();
    if (ask) setSync("Notifications weren't allowed, so none will be sent.", true);
    return false;
  }
  try {
    const reg = await navigator.serviceWorker.ready;
    const { key } = await api("GET", "/api/push/key");
    let sub = await reg.pushManager.getSubscription();
    // A subscription made with the key of an earlier server run is dead.
    if (sub && bytesToB64(sub.options.applicationServerKey) !== key) {
      await sub.unsubscribe();
      sub = null;
    }
    sub ??= await reg.pushManager.subscribe({ userVisibleOnly: true, applicationServerKey: b64ToBytes(key) });
    await api("PUT", "/api/push", {
      subscription: sub.toJSON(),
      lifter: current.name,
      lift: current.lift,
      tzOffset: -new Date().getTimezoneOffset(),
      // A test notification only when the box is ticked, not on every
      // switch of lifter or lift.
      hello: ask,
    });
    writeJSON(NOTIFY_KEY, { on: true, key: serverPush });
    renderNotify();
    return true;
  } catch (e) {
    writeJSON(NOTIFY_KEY, { on: false });
    renderNotify();
    setSync(`Couldn't turn on notifications: ${e.message}`, true);
    return false;
  }
}

async function notifyOff() {
  writeJSON(NOTIFY_KEY, { on: false });
  renderNotify();
  if (!notifySupported()) return;
  try {
    const reg = await navigator.serviceWorker.ready;
    const sub = await reg.pushManager.getSubscription();
    if (sub) {
      await api("DELETE", "/api/push", { endpoint: sub.endpoint }).catch(() => {});
      await sub.unsubscribe();
    }
  } catch (_) {
    // Already gone; the server drops it on its next failed send anyway.
  }
}

// After switching lifter or lift, or when the server has restarted.
function notifyFollow() {
  const state = readJSON(NOTIFY_KEY, {});
  if (state.on && current) notifyOn({ ask: false });
  renderNotify();
}

function wireNotify() {
  if (notifySupported()) {
    navigator.serviceWorker.register("/sw.js").catch(() => {});
  }
  $("notify").addEventListener("change", async (e) => {
    if (e.target.checked) {
      setSync("Turning on notifications…");
      if (await notifyOn({ ask: true })) setSync(`Notifications on — you should get a test one now.`);
    } else {
      await notifyOff();
      setSync("Notifications off for this phone.");
    }
  });
}

// ------------------------------------------------------------ wiring it up

async function addLifter() {
  const raw = prompt("Lifter's name");
  if (raw === null) return;
  const name = raw.trim();
  if (!name || name.length > 40) {
    alert("A name needs 1 to 40 characters.");
    return;
  }
  try {
    const r = await api("PUT", `/api/lifters/${enc(name)}`);
    markSeen(r.name);
    const legacy = !Object.keys(cached(r.name)?.plans || {}).length && takeLegacy();
    if (legacy) {
      const wire = toWire(legacy);
      if (wire) {
        cachePlan(r.name, "squat", wire);
        await api("PUT", `/api/lifters/${enc(r.name)}/squat`, wire).catch(() => {});
      }
    }
    await open(r.name, "squat");
  } catch (e) {
    alert(`Could not add ${name}: ${e.message}`);
  }
}

async function deleteLifter() {
  if (!current) return;
  const name = current.name;
  if (!confirm(`Delete ${name} and all three plans, on every device?`)) return;
  clearTimeout(saveTimer);
  saveTimer = null;
  dirty = false;
  try {
    await api("DELETE", `/api/lifters/${enc(name)}`);
  } catch (e) {
    alert(`Could not delete ${name}: ${e.message}`);
    return;
  }
  closeLifter("");
}

// Back to choosing a lifter, forgetting this phone's copy of the open one.
function closeLifter(message) {
  if (readJSON(NOTIFY_KEY, {}).on) notifyOff();
  clearTimeout(saveTimer);
  saveTimer = null;
  dirty = false;
  if (current) uncache(current.name);
  current = null;
  plan = null;
  writeJSON(CURRENT_KEY, null);
  const url = new URL(location.href);
  url.search = "";
  history.replaceState(null, "", url);
  setSync(message);
  refreshLifters();
}

function init() {
  $("lifter").addEventListener("change", (e) => {
    const name = e.target.value;
    if (name) open(name, current?.lift || "squat");
  });
  $("add-lifter").addEventListener("click", addLifter);
  $("delete-lifter").addEventListener("click", deleteLifter);
  document.querySelectorAll("[data-lift]").forEach((b) =>
    b.addEventListener("click", () => {
      if (current && b.dataset.lift !== current.lift) open(current.name, b.dataset.lift);
    }),
  );

  $("eta").addEventListener("input", (e) => {
    plan.eta = e.target.value;
    edited();
  });
  $("gap").addEventListener("input", (e) => {
    plan.gap = e.target.value;
    // The per-item placeholders show the default, so they follow it.
    document.querySelectorAll(".item-gap").forEach((g) => (g.placeholder = String(num(plan.gap) ?? DEFAULT_GAP)));
    edited();
  });
  $("caffeine-pin").addEventListener("change", (e) => {
    plan.caffeinePin = e.target.value === "" ? "" : Number(e.target.value);
    edited();
  });
  $("caffeine").addEventListener("input", (e) => {
    plan.caffeine = e.target.value;
    edited();
  });
  $("unit").addEventListener("change", (e) => {
    plan.unit = e.target.value;
    renderItems();
    renderAttempts();
    edited();
  });

  document.querySelectorAll("[data-shift]").forEach((b) =>
    b.addEventListener("click", () => {
      const p = platformTime(plan.eta, new Date());
      if (!p) return;
      plan.eta = hhmm(new Date(p.getTime() + Number(b.dataset.shift) * MINUTE));
      $("eta").value = plan.eta;
      edited();
    }),
  );

  const items = $("items");
  items.addEventListener("input", (e) => {
    const [item] = findItem(e.target);
    if (!item) return;
    const c = e.target.classList;
    if (c.contains("weight")) item.weight = e.target.value;
    else if (c.contains("reps")) item.reps = e.target.value;
    else if (c.contains("text")) item.text = e.target.value;
    else if (c.contains("item-gap")) item.gap = e.target.value;
    else return;
    edited();
  });
  items.addEventListener("change", (e) => {
    if (!e.target.classList.contains("kind")) return;
    const [item] = findItem(e.target);
    if (!item) return;
    item.kind = e.target.value;
    renderItems();
    edited();
  });
  items.addEventListener("click", (e) => {
    const btn = e.target.closest("button");
    if (!btn) return;
    const [, index] = findItem(btn);
    if (index < 0) return;
    if (btn.classList.contains("remove")) plan.items.splice(index, 1);
    else if (btn.classList.contains("up") && index > 0) swap(index, index - 1);
    else if (btn.classList.contains("down") && index < plan.items.length - 1) swap(index, index + 1);
    else return;
    renderItems();
    edited();
  });

  $("add-weight").addEventListener("click", () => addItem({ kind: "weight" }, ".weight"));
  $("add-other").addEventListener("click", () => addItem({ kind: "other" }, ".text"));
  $("reset").addEventListener("click", () => {
    if (!confirm(`Clear ${current.name}'s ${current.lift} warm-ups?`)) return;
    plan = { ...plan, items: [] };
    renderPlan();
    edited();
  });

  setupWakeLock();
  wirePlates();
  wireAttempts();
  wireNotify();

  // A link with ?lifter=&lift= opens that plan; otherwise the last one opened
  // on this phone.
  const q = new URLSearchParams(location.search);
  const last = readJSON(CURRENT_KEY, null);
  const name = (q.get("lifter") || last?.name || "").trim();
  const lift = LIFTS.includes(q.get("lift")) ? q.get("lift") : LIFTS.includes(last?.lift) ? last.lift : "squat";
  if (name) open(name, lift);
  else refreshLifters();

  // Aligned to the second, so the clock and countdowns tick together.
  const tick = () => {
    renderSchedule();
    setTimeout(tick, 1000 - (Date.now() % 1000) + 5);
  };
  setTimeout(tick, 1000 - (Date.now() % 1000) + 5);
  setInterval(poll, POLL_MS);
  // A save that failed offline is retried when the phone comes back.
  window.addEventListener("online", () => dirty && save());
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState === "hidden") flush();
    else poll();
  });
}

function swap(a, b) {
  [plan.items[a], plan.items[b]] = [plan.items[b], plan.items[a]];
}

function addItem(item, focus) {
  plan.items.push(withId(item));
  renderItems();
  edited();
  $("items").lastElementChild?.querySelector(focus)?.focus();
}

// A phone that locks itself between sets is a timer nobody looks at.
function setupWakeLock() {
  const btn = $("wake");
  if (!("wakeLock" in navigator)) {
    btn.hidden = true;
    return;
  }
  let wanted = false;
  let lock = null;
  const acquire = async () => {
    try {
      lock = await navigator.wakeLock.request("screen");
      lock.addEventListener("release", () => {
        lock = null;
        sync();
      });
    } catch (_) {
      wanted = false;
    }
    sync();
  };
  const sync = () => {
    const on = wanted && lock !== null;
    btn.setAttribute("aria-pressed", String(on));
    btn.textContent = on ? "Screen stays on ✓" : "Keep screen on";
  };
  btn.addEventListener("click", async () => {
    wanted = !wanted;
    if (wanted) await acquire();
    else {
      await lock?.release();
      lock = null;
      sync();
    }
  });
  // The browser drops the lock whenever the tab is hidden; take it back.
  document.addEventListener("visibilitychange", () => {
    if (wanted && !lock && document.visibilityState === "visible") acquire();
  });
}

document.addEventListener("DOMContentLoaded", init);

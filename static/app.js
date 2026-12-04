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

// ---------------------------------------------------------------- examples

const EXAMPLES = {
  squat: [
    ["other", "Bands and mobility", 10],
    [20, 10], [60, 5], [100, 3], [130, 2], [150, 1], [165, 1],
  ],
  bench: [
    ["other", "Bands, shoulders", 10],
    [20, 10], [40, 5], [60, 3], [75, 2], [85, 1], [92.5, 1],
  ],
  deadlift: [
    ["other", "Hip openers", 10],
    [60, 5], [100, 3], [140, 2], [170, 1], [190, 1],
  ],
};

function example(lift, unit = "kg") {
  return {
    eta: roundedEta(),
    gap: "5",
    unit,
    items: EXAMPLES[lift].map((e) =>
      e[0] === "other"
        ? withId({ kind: "other", text: e[1], gap: String(e[2]) })
        : withId({ kind: "weight", weight: String(e[0]), reps: String(e[1]) }),
    ),
  };
}

// An hour from now, on a five-minute boundary, so the example is plausible.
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
  return {
    eta: p.eta,
    gap: str(p.gap),
    unit: p.unit === "lb" ? "lb" : "kg",
    items: (p.items || []).map((i) =>
      withId({
        kind: i.kind === "other" ? "other" : "weight",
        weight: str(i.weight),
        reps: str(i.reps),
        text: i.text || "",
        gap: str(i.gap),
      }),
    ),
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
    gap: minutes(p.gap) ?? 5,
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
  };
}

// ------------------------------------------------------------------ server

const enc = encodeURIComponent;
let serverBoot = null; // which run of the server answered last

async function api(method, path, body) {
  const res = await fetch(path, {
    method,
    headers: body ? { "Content-Type": "application/json" } : {},
    body: body ? JSON.stringify(body) : undefined,
  });
  serverBoot = res.headers.get("X-Warmups-Boot") || serverBoot;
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
  const fallback = num(p.gap) ?? 5;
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
function minutes(ms) {
  const m = Math.round(ms / MINUTE);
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
  renderSchedule();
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
    // A new plan starts from the example, in whichever unit this lifter uses.
    const unit = Object.values(plans)[0]?.plan?.unit || plan?.unit || "kg";
    plan = example(lift, unit);
    rev = 0;
  }
  setSync(
    online
      ? saved
        ? `Saved · ${current.name} · ${LIFT_NAMES[lift]}`
        : `${current.name} · ${LIFT_NAMES[lift]} — example; edit it to save.`
      : "Offline — showing this phone's copy.",
    !online,
  );
  renderPlan();
  refreshLifters();
}

// Another device may be editing the same plan. Its changes are taken only
// when this page has nothing unsaved and nobody is typing into it.
async function poll() {
  if (!current || saving || saveTimer) return;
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
  $("unit").value = plan.unit;
  renderLifters();
  renderItems();
  renderSchedule();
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
    gap.placeholder = String(num(plan.gap) ?? 5);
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
  const entries = [
    ...sched.rows.map((r) => ({ what: label(r.item), start: r.start })),
    { what: `First ${lift.toLowerCase()} attempt`, start: sched.platform, platform: true },
  ];
  // The entry in progress is the last one that has started.
  let cur = -1;
  entries.forEach((e, i) => {
    if (e.start.getTime() <= t) cur = i;
  });

  entries.forEach((e, i) => {
    const li = document.createElement("li");
    if (e.platform) li.classList.add("platform");
    if (i < cur) li.classList.add("done");
    if (i === cur) li.classList.add("current");
    if (i === cur + 1) li.classList.add("next");
    const time = document.createElement("span");
    time.className = "time";
    time.textContent = hhmm(e.start);
    const what = document.createElement("span");
    what.className = "what";
    what.textContent = e.what;
    const rel = document.createElement("span");
    rel.className = "rel";
    const dt = e.start.getTime() - t;
    rel.textContent = i === cur ? "now" : dt > 0 ? `in ${minutes(dt)}` : "";
    li.append(time, what, rel);
    ol.append(li);
  });

  const first = entries[0].start;
  $("summary").textContent = sched.rows.length
    ? `Start warming up at ${hhmm(first)} — ${minutes(sched.platform - first)} before the platform.`
    : "Add some warm-ups below.";

  const who = `${current.name} · ${lift}`;
  if (cur === -1) {
    setNow(`${who} — start warming up in`, entries[0].what, countdown(first - t), `at ${hhmm(first)}`);
  } else if (entries[cur].platform) {
    setNow(who, "On the platform", "Go!", `since ${hhmm(sched.platform)}`);
  } else {
    const next = entries[cur + 1];
    setNow(`${who} — now: ${entries[cur].what}`, `Next: ${next.what}`, countdown(next.start - t), `at ${hhmm(next.start)}`);
  }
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
    document.querySelectorAll(".item-gap").forEach((g) => (g.placeholder = String(num(plan.gap) ?? 5)));
    edited();
  });
  $("unit").addEventListener("change", (e) => {
    plan.unit = e.target.value;
    renderItems();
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
    if (!confirm(`Replace ${current.name}'s ${current.lift} warm-ups with the example?`)) return;
    plan = example(current.lift, plan.unit);
    renderPlan();
    edited();
  });

  setupWakeLock();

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

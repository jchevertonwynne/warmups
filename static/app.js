// Powerlifting warm-up timer.
//
// Everything happens here, in the browser: the server only hands out this file,
// the page and the stylesheet. State lives in localStorage, so a refresh at the
// meet loses nothing, and nothing about anyone's lifts leaves the phone.
//
// The schedule is worked backwards from the platform: the last warm-up starts
// one gap before the first attempt, the one before it one gap earlier, and so
// on. Each item may override the default gap, which is the time from starting
// that item to starting whatever comes after it.
"use strict";

const STORAGE_KEY = "warmups.v1";
const MINUTE = 60 * 1000;

function example() {
  return {
    eta: roundedEta(),
    gap: 5,
    unit: "kg",
    items: [
      { kind: "other", text: "Bands and mobility", gap: 10 },
      { kind: "weight", kg: 20, reps: 10 },
      { kind: "weight", kg: 60, reps: 5 },
      { kind: "weight", kg: 100, reps: 3 },
      { kind: "weight", kg: 130, reps: 2 },
      { kind: "weight", kg: 150, reps: 1 },
      { kind: "weight", kg: 165, reps: 1 },
    ].map(withId),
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
  return { id: nextId++, kind: "weight", kg: "", reps: "", text: "", gap: "", ...item };
}

function load() {
  try {
    const raw = localStorage.getItem(STORAGE_KEY);
    if (raw) {
      const s = JSON.parse(raw);
      if (s && Array.isArray(s.items) && typeof s.eta === "string") {
        s.items = s.items.map((i) => withId({ ...i, id: undefined }));
        s.unit = s.unit === "lb" ? "lb" : "kg";
        return s;
      }
    }
  } catch (_) {
    // Corrupt or unavailable storage: start from the example rather than a blank page.
  }
  return example();
}

function save() {
  try {
    const items = state.items.map(({ id, ...rest }) => rest);
    localStorage.setItem(STORAGE_KEY, JSON.stringify({ ...state, items }));
  } catch (_) {
    // Private browsing can refuse writes; the page still works for this visit.
  }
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
function schedule(s, now) {
  const platform = platformTime(s.eta, now);
  if (!platform) return null;
  const fallback = num(s.gap) ?? 5;
  const rows = [];
  let next = platform.getTime();
  for (let i = s.items.length - 1; i >= 0; i--) {
    const item = s.items[i];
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
  const kg = num(item.kg);
  const reps = num(item.reps);
  if (kg === null && reps === null) return "Weight";
  const w = kg === null ? "?" : `${+kg.toFixed(2)} ${state.unit}`;
  return reps === null ? w : `${w} × ${reps}`;
}

// ------------------------------------------------------------------ the page

const $ = (id) => document.getElementById(id);
let state;

function renderItems() {
  const list = $("items");
  const tpl = $("item-template");
  list.replaceChildren();
  state.items.forEach((item, index) => {
    const li = tpl.content.firstElementChild.cloneNode(true);
    li.dataset.id = item.id;
    li.dataset.kind = item.kind;
    li.querySelector(".kind").value = item.kind;
    li.querySelector(".kg").value = item.kg ?? "";
    li.querySelector(".reps").value = item.reps ?? "";
    li.querySelector(".text").value = item.text ?? "";
    li.querySelector(".unit-label").textContent = state.unit;
    const gap = li.querySelector(".item-gap");
    gap.value = item.gap ?? "";
    gap.placeholder = String(num(state.gap) ?? 5);
    li.querySelector(".up").disabled = index === 0;
    li.querySelector(".down").disabled = index === state.items.length - 1;
    list.append(li);
  });
}

function renderSchedule() {
  const now = new Date();
  $("clock").textContent = hhmmss(now);

  const plan = schedule(state, now);
  const ol = $("schedule");
  ol.replaceChildren();
  if (!plan) {
    setNow("Set the time", "When are you on the platform?", "", "");
    $("summary").textContent = "";
    return;
  }

  const t = now.getTime();
  const entries = [
    ...plan.rows.map((r) => ({ what: label(r.item), start: r.start, end: r.end })),
    { what: "First attempt", start: plan.platform, end: null, platform: true },
  ];
  // The entry in progress is the last one that has started.
  let current = -1;
  entries.forEach((e, i) => {
    if (e.start.getTime() <= t) current = i;
  });

  entries.forEach((e, i) => {
    const li = document.createElement("li");
    if (e.platform) li.classList.add("platform");
    if (i < current) li.classList.add("done");
    if (i === current) li.classList.add("current");
    if (i === current + 1) li.classList.add("next");

    const time = document.createElement("span");
    time.className = "time";
    time.textContent = hhmm(e.start);
    const what = document.createElement("span");
    what.className = "what";
    what.textContent = e.what;
    const rel = document.createElement("span");
    rel.className = "rel";
    const dt = e.start.getTime() - t;
    rel.textContent = i === current ? "now" : dt > 0 ? `in ${minutes(dt)}` : "";
    li.append(time, what, rel);
    ol.append(li);
  });

  const first = entries[0].start;
  $("summary").textContent = plan.rows.length
    ? `Start warming up at ${hhmm(first)} — ${minutes(plan.platform - first)} before the platform.`
    : "Add some warm-ups below.";

  if (current === -1) {
    setNow("Start warming up in", entries[0].what, countdown(first - t), `at ${hhmm(first)}`);
  } else if (entries[current].platform) {
    setNow("On the platform", "First attempt", "Go!", `since ${hhmm(plan.platform)}`);
  } else {
    const next = entries[current + 1];
    setNow(
      `Now: ${entries[current].what}`,
      `Next: ${next.what}`,
      countdown(next.start - t),
      `at ${hhmm(next.start)}`,
    );
  }
}

function setNow(lbl, what, count, sub) {
  $("now-label").textContent = lbl;
  $("now-what").textContent = what;
  $("now-countdown").textContent = count;
  $("now-sub").textContent = sub;
}

function changed({ items = false } = {}) {
  save();
  if (items) renderItems();
  renderSchedule();
}

function findItem(el) {
  const li = el.closest(".item");
  if (!li) return [null, -1];
  const index = state.items.findIndex((i) => String(i.id) === li.dataset.id);
  return [state.items[index], index];
}

// ------------------------------------------------------------ wiring it up

function init() {
  state = load();
  $("eta").value = state.eta;
  $("gap").value = state.gap;
  $("unit").value = state.unit;
  renderItems();
  renderSchedule();

  $("eta").addEventListener("input", (e) => {
    state.eta = e.target.value;
    changed();
  });
  $("gap").addEventListener("input", (e) => {
    state.gap = e.target.value;
    // The per-item placeholders show the default, so they follow it.
    document.querySelectorAll(".item-gap").forEach((g) => (g.placeholder = String(num(state.gap) ?? 5)));
    changed();
  });
  $("unit").addEventListener("change", (e) => {
    state.unit = e.target.value;
    changed({ items: true });
  });

  document.querySelectorAll("[data-shift]").forEach((b) =>
    b.addEventListener("click", () => {
      const p = platformTime(state.eta, new Date());
      if (!p) return;
      state.eta = hhmm(new Date(p.getTime() + Number(b.dataset.shift) * MINUTE));
      $("eta").value = state.eta;
      changed();
    }),
  );

  const items = $("items");
  items.addEventListener("input", (e) => {
    const [item] = findItem(e.target);
    if (!item) return;
    const c = e.target.classList;
    if (c.contains("kg")) item.kg = e.target.value;
    else if (c.contains("reps")) item.reps = e.target.value;
    else if (c.contains("text")) item.text = e.target.value;
    else if (c.contains("item-gap")) item.gap = e.target.value;
    else return;
    changed();
  });
  items.addEventListener("change", (e) => {
    if (!e.target.classList.contains("kind")) return;
    const [item] = findItem(e.target);
    if (!item) return;
    item.kind = e.target.value;
    changed({ items: true });
  });
  items.addEventListener("click", (e) => {
    const btn = e.target.closest("button");
    if (!btn) return;
    const [, index] = findItem(btn);
    if (index < 0) return;
    if (btn.classList.contains("remove")) state.items.splice(index, 1);
    else if (btn.classList.contains("up") && index > 0) swap(index, index - 1);
    else if (btn.classList.contains("down") && index < state.items.length - 1) swap(index, index + 1);
    else return;
    changed({ items: true });
  });

  $("add-weight").addEventListener("click", () => addItem({ kind: "weight" }, ".kg"));
  $("add-other").addEventListener("click", () => addItem({ kind: "other" }, ".text"));
  $("reset").addEventListener("click", () => {
    if (!confirm("Replace your warm-ups with the example?")) return;
    state = example();
    $("eta").value = state.eta;
    $("gap").value = state.gap;
    $("unit").value = state.unit;
    changed({ items: true });
  });

  setupWakeLock();

  // Aligned to the second, so the clock and countdowns tick together.
  const tick = () => {
    renderSchedule();
    setTimeout(tick, 1000 - (Date.now() % 1000) + 5);
  };
  setTimeout(tick, 1000 - (Date.now() % 1000) + 5);
}

function swap(a, b) {
  [state.items[a], state.items[b]] = [state.items[b], state.items[a]];
}

function addItem(item, focus) {
  state.items.push(withId(item));
  changed({ items: true });
  const last = $("items").lastElementChild;
  last?.querySelector(focus)?.focus();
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

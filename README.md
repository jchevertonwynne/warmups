# warmups

A powerlifting warm-up timer, served at <https://pl.jchevertonwynne.uk>.

Enter the time you're due on the platform for your first attempt, the minutes
between warm-ups, and the warm-ups in order — weights (`kg × reps`) or anything
else (bands, mobility, belt on…). The page works the schedule backwards from the
platform, tells you when to start, and counts down to each next thing.

- **Starts empty.** A new plan has no warm-ups to delete first; add your own
  with **+ Weight** / **+ Other**. The default gap is 10 minutes.
- **Attempts.** Opener, second and third for each lift: an exact weight, or a
  range with the weight you'll take by default. The opener shows on the
  platform row and in the platform notification.
- **Plate calculator.** A drop-down that lists the plates a side for every
  warm-up and attempt, plus any weight you type. Squats can use a power bar
  (20 kg) or a squat bar (25 kg); bench and deadlift use the power bar. 2.5 kg
  collars on or off, remembered per lift on each phone.
- **Notifications.** Tick *Notify this phone* and the phone buzzes when each of
  the open lifter's warm-ups is due, and when it's time for the platform,
  even with the screen locked. It follows whichever lifter and lift is open.
  On iPhone, add the page to the Home Screen first (Share → Add to Home
  Screen) and open it from there: iOS only notifies for home-screen web apps.
- **Per-item gaps.** Each warm-up's gap is the time from starting it to starting
  whatever comes next; leave it blank to use the default.
- **Flight running late?** The −5/−1/+1/+5 buttons shift the ETA and the whole
  schedule with it.
- **Keep screen on** uses the Screen Wake Lock API so the phone doesn't lock
  between sets.
- **Lifters, and a plan per lift.** Pick your name (or add it with **+ New**),
  then switch between Squat, Bench and Deadlift — each has its own platform
  time and warm-ups. There's no login: anyone with the link can see and edit
  any lifter.
- **Any device.** Plans save to the server as you type, so a coach can set them
  up and the lifter can watch the countdown on their own phone; an open page
  picks up the other's changes within ten seconds. `?lifter=Sam&lift=bench`
  links straight to a plan.

### Where the plans live

In the server's memory only — no disk, no database — so the app is still
stateless to the cluster: no volume and nothing for the backup job. A restart
or a deploy forgets every plan. Each page keeps a copy of the plans it has
opened in `localStorage` and puts back any the server has lost, so the phone
you used at the meet has your plans even across a redeploy.

To tell "the server restarted" from "someone deleted this lifter", every API
response carries an `X-Warmups-Boot` header that changes on each start. A page
only restores a missing lifter when the boot ID has changed since it last saw
them, so a phone left open on a deleted lifter doesn't bring them back.

Because the site is public, everything the server holds is capped
(`src/plans.rs`): 200 lifters, 40-character names, 40 items per plan, 16 KB
request bodies, and plans are typed and validated rather than stored as given.
The worst a stranger can do is fill the table, which a restart empties.

### Notifications

A page can't remind anyone once the phone locks (its timers stop), so the
server sends them as standard web push and `static/sw.js` shows them. Each
subscribed phone names one lifter and lift; a loop in `src/push.rs` checks every
5 seconds and reads the plan fresh, so a coach moving the ETA on another
device moves the notifications too. A reminder more than 2 minutes late is
dropped rather than sent.

The protocol is implemented directly (VAPID, RFC 8292; aes128gcm payload
encryption, RFC 8291) with pure-Rust crypto, so the static image still needs no
OpenSSL. The VAPID key is generated at start-up, so a restart drops every
subscription along with the plans; pages re-subscribe when they see the new
boot ID, which means a phone locked through a deploy gets no more reminders
until it's opened again.

Because anyone can subscribe, the server only ever POSTs to the browsers' push
services (FCM, Mozilla, Apple, WNS), never to an arbitrary URL, and keeps at
most 500 subscriptions.

### API

| | |
|---|---|
| `GET /api/lifters` | every lifter and which lifts they have a plan for |
| `GET /api/lifters/{name}` | a lifter's plans, each with a revision number |
| `PUT /api/lifters/{name}` | add a lifter (idempotent) |
| `DELETE /api/lifters/{name}` | delete a lifter and all their plans |
| `PUT /api/lifters/{name}/{squat\|bench\|deadlift}` | save a plan; creates the lifter if needed |
| `GET /api/push/key` | the VAPID public key to subscribe with |
| `PUT /api/push` | point this phone's notifications at a lifter and lift |
| `DELETE /api/push` | stop this phone's notifications |

Names are matched ignoring case and surrounding spaces.

## How it's built

The timing logic is in [`static/app.js`](static/app.js). The Rust server (from
[app-template](https://github.com/jchevertonwynne/app-template)) serves the
three files in `static/`, compiled into the binary with `include_str!`, under a
strict Content-Security-Policy, plus the plans API above and the `/healthz` and
`/metrics` the cluster expects. It must run as a single replica: a second pod
would hold a second, different set of plans.

```sh
make run     # http://localhost:8097
make check   # rustfmt, clippy, tests — what CI runs
```

Deployed by the [homelab](https://github.com/jchevertonwynne/homelab) repo's
`apps/warmups`: push to `main`, CI builds the image, Flux rolls it out.

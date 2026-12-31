# warmups

A powerlifting warm-up timer, served at <https://pl.jchevertonwynne.uk>.

Enter the time you're due on the platform for your first attempt, the minutes
between warm-ups, and the warm-ups in order — weights (`kg × reps`) or anything
else (bands, mobility, belt on…). The page works the schedule backwards from the
platform, tells you when to start, and counts down to each next thing.

- **Starts empty.** A new plan has no warm-ups to delete first; add your own
  with **+ Weight** / **+ Bands, mobility…**. The default gap is 10 minutes.
- **A line each.** A warm-up is a line saying what it is; tap it to change, move
  or remove it. The gap, caffeine and attempts fold away too, and say what is
  set. The platform time and its shift buttons are always in reach.
- **Attempts.** Opener, second and third for each lift: an exact weight, or a
  range with the weight you'll take by default. The opener shows on the
  platform row and in the platform notification.
- **Caffeine.** Optionally, when to take caffeine: N minutes before the first
  attempt, the start of warm-ups, or any one warm-up (0 means with it). A pin
  to a warm-up follows it when it's moved, and falls back to the first attempt
  if it's deleted. It's listed in the schedule in time order, counted down on the Now
  card, and sent as its own notification; it never takes the place of the
  warm-up that's in progress.
- **Plate calculator.** A drop-down that lists the plates a side for every
  warm-up and attempt, plus any weight you type. Squats can use a power bar
  (20 kg) or a squat bar (25 kg); bench and deadlift use the power bar. 2.5 kg
  collars on or off, remembered per lift on each phone.
- **Notifications**, with an account. Tick *Notify this phone* and the phone buzzes when each of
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
  time and warm-ups. An account can have
  several, and share them with other people (below).
- **No account needed.** Plans are then kept in the browser, and nothing about
  them is sent to the server.
- **Any device, with one.** Signed in, plans save to the server as you type, so
  a coach can set them up and the lifter can watch the countdown on their own
  phone; an open page picks up the other's changes within ten seconds. The
  page's address links straight to the plan that is open, for anyone it is
  shared with. Plans made before signing in are offered to the account.

### Where the plans live

In memory, saved to JSON files under `--data-dir` (`src/disk.rs`), so they
survive restarts and deploys:

- `plans.json` — every account's lifters and plans. Rewritten whole a moment after each
  change (coalesced, written to a temp file and renamed, so it is never half
  written) and once more on shutdown. The backup job copies it nightly.
- `push.json` — the VAPID key and the phones subscribed to notifications. Not
  backed up: it is useless without the phones, and they re-subscribe on their
  own (below) if it is lost.

Version 2 of `plans.json` says which account each lifter belongs to. Lifters in
a version 1 file belong to nobody, and nobody can see them, until the owner of
the accounts service signs in and is given them all. An image from before
accounts would read a version 2 file and then drop the owners on its first
save, so rolling back that far means restoring a backup from before it too.

A file that exists but can't be parsed stops the server from starting, rather
than starting empty and overwriting it on the first save. Without
`--data-dir` (as `cargo run` does) everything is kept in memory only and a
restart forgets it.

Each page also keeps a copy of the plans it has opened in `localStorage` and
puts back any the server has lost, so if the data ever is lost the phone you
used at the meet still has your plans.

To tell "the server lost its data" from "someone deleted this lifter", every
API response carries an `X-Warmups-Boot` header: an ID for the data set, saved
in `plans.json`, so it only changes when the server starts without that file.
A page only restores a missing lifter when the boot ID has changed since it
last saw them, so a phone left open on a deleted lifter doesn't bring them
back.

Everything the server holds is capped
(`src/plans.rs`): 200 lifters on an account, 40-character names, 40 items per plan, 16 KB
request bodies, and plans are typed and validated rather than stored as given.

### Who can see what

The page is public. Sign-in is through
[accounts](https://github.com/jchevertonwynne/accounts), and every route that
touches a saved plan is behind it (`src/who.rs`). A lifter's account can do
anything with them, and can share all of its lifters, from Sharing on the page,
as one of two roles this app declares:

| | look | edit plans, add lifters | delete lifters |
|---|---|---|---|
| Coach | yes | yes | no |
| Viewer | yes | no | no |

Anyone else is told the lifter does not exist. Removing someone takes effect
within a minute, their notifications included. If accounts is down, signed-in
pages carry on from the phone's own copy and save when it is back, and a
lifter's own notifications still arrive.

When someone deletes their account, their lifters and the phones subscribed to
them go within a few minutes.

The app does not read the Cloudflare Access header, which on a public hostname
is whatever the visitor sent.

### Notifications

A page can't remind anyone once the phone locks (its timers stop), so the
server sends them as standard web push and `static/sw.js` shows them. Each
subscribed phone names one lifter and lift; a loop in `src/push.rs` checks every
5 seconds and reads the plan fresh, so a coach moving the ETA on another
device moves the notifications too. A reminder more than 2 minutes late is
dropped rather than sent.

The protocol is implemented directly (VAPID, RFC 8292; aes128gcm payload
encryption, RFC 8291) with pure-Rust crypto, so the static image still needs no
OpenSSL. The VAPID key and the subscriptions are kept in `push.json`, so a
phone locked through a deploy keeps getting reminders. If that file is lost the
key changes; responses carry its ID in `X-Warmups-Push`, and a page that sees
it change re-subscribes the next time it's open.

Because a subscription names its own endpoint, the server only ever POSTs to the browsers' push
services (FCM, Mozilla, Apple, WNS), never to an arbitrary URL, and keeps at
most 500 subscriptions.

### API

| | |
|---|---|
| `GET /api/me` | who is signed in, if anyone; the one route open to everybody |
| `GET /api/lifters` | every lifter you may see, and which lifts they have a plan for |
| `GET /api/lifters/{owner}/{name}` | a lifter's plans, each with a revision number |
| `PUT /api/lifters/{owner}/{name}` | add a lifter (idempotent) |
| `DELETE /api/lifters/{owner}/{name}` | delete a lifter and all their plans |
| `PUT /api/lifters/{owner}/{name}/{squat\|bench\|deadlift}` | save a plan; creates the lifter if needed |
| `GET /api/push/key` | the VAPID public key to subscribe with |
| `PUT /api/push` | point this phone's notifications at a lifter and lift |
| `DELETE /api/push` | stop this phone's notifications |

`owner` is an account id. Names are matched ignoring case and surrounding
spaces, and two accounts can use the same one.

## How it's built

The timing logic is in [`static/app.js`](static/app.js). The Rust server (from
[app-template](https://github.com/jchevertonwynne/app-template)) serves the
three files in `static/`, compiled into the binary with `include_str!`, under a
strict Content-Security-Policy, plus the plans API above and the `/healthz` and
`/metrics` the cluster expects. It must run as a single replica: a second pod
would hold a second, different set of plans.

```sh
make run     # http://localhost:8097, with nobody signed in
make run-accounts   # the same, with `make run` going in the accounts repo
make check   # rustfmt, clippy, tests — what CI runs
```

Deployed by the [homelab](https://github.com/jchevertonwynne/homelab) repo's
`apps/warmups`: push to `main`, CI builds the image, Flux rolls it out.

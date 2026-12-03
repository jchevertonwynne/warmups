# warmups

A powerlifting warm-up timer, served at <https://pl.jchevertonwynne.uk>.

Enter the time you're due on the platform for your first attempt, the minutes
between warm-ups, and the warm-ups in order — weights (`kg × reps`) or anything
else (bands, mobility, belt on…). The page works the schedule backwards from the
platform, tells you when to start, and counts down to each next thing.

- **Per-item gaps.** Each warm-up's gap is the time from starting it to starting
  whatever comes next; leave it blank to use the default.
- **Flight running late?** The −5/−1/+1/+5 buttons shift the ETA and the whole
  schedule with it.
- **Keep screen on** uses the Screen Wake Lock API so the phone doesn't lock
  between sets.
- Everything is saved in the browser's `localStorage`; nothing leaves the phone.

## How it's built

All the logic is in [`static/app.js`](static/app.js). The Rust server (from
[app-template](https://github.com/jchevertonwynne/app-template)) only serves the
three files in `static/`, compiled into the binary with `include_str!`, under a
strict Content-Security-Policy, plus the `/healthz` and `/metrics` the cluster
expects. It holds no data, so it is deployed stateless.

```sh
make run     # http://localhost:8097
make check   # rustfmt, clippy, tests — what CI runs
```

Deployed by the [homelab](https://github.com/jchevertonwynne/homelab) repo's
`apps/warmups`: push to `main`, CI builds the image, Flux rolls it out.

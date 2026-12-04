// Shows the warm-up notifications the server pushes, including while the page
// is closed or the phone is locked - the case they exist for.
"use strict";

self.addEventListener("install", () => self.skipWaiting());
self.addEventListener("activate", (e) => e.waitUntil(self.clients.claim()));

self.addEventListener("push", (e) => {
  let d = {};
  try {
    d = e.data ? e.data.json() : {};
  } catch (_) {
    d = { body: e.data ? e.data.text() : "" };
  }
  e.waitUntil(
    self.registration.showNotification(d.title || "Warm-ups", {
      body: d.body || "",
      // One per lifter; renotify so a replaced one still buzzes.
      tag: d.tag,
      renotify: !!d.tag,
      icon: "/icon.svg",
      badge: "/icon.svg",
      vibrate: [300, 100, 300],
      data: { url: d.url || "/" },
    }),
  );
});

// Tapping a notification opens the page on that lifter, reusing an open tab.
self.addEventListener("notificationclick", (e) => {
  e.notification.close();
  const url = new URL(e.notification.data?.url || "/", self.location.origin).href;
  e.waitUntil(
    self.clients.matchAll({ type: "window", includeUncontrolled: true }).then((tabs) => {
      for (const tab of tabs) {
        if ("focus" in tab) {
          tab.navigate?.(url);
          return tab.focus();
        }
      }
      return self.clients.openWindow(url);
    }),
  );
});

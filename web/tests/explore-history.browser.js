// Run as Playwright MCP browser_run_code_unsafe after navigating its page to the
// loopback NinjaNVR build. The scenario intercepts event traffic with synthetic
// data, and uses the application for navigation, rendering and UI state.
async (page) => {
  const { origin, hostname } = new URL(page.url());
  if (hostname !== "127.0.0.1" && hostname !== "localhost") throw Error("Use a loopback build");

  const assertEqual = (actual, expected, label) => {
    if (JSON.stringify(actual) !== JSON.stringify(expected)) {
      throw Error(`${label}: expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`);
    }
  };
  const ts = 1_825_563_600;
  const event = (id, start_time = ts, overrides = {}) => ({
    id, start_time, end_time: null, camera: "test_entry", label: "car", zones: ["driveway"],
    sub_label: null, top_score: 0.9, has_clip: false, has_snapshot: false,
    retain_indefinitely: true, data: {}, ...overrides,
  });

  const results = [];
  for (const mobile of [false, true]) {
    const context = await page.context().browser().newContext({
      timezoneId: "America/New_York",
      viewport: mobile ? { width: 390, height: 844 } : { width: 1600, height: 900 },
      isMobile: mobile,
      hasTouch: mobile,
      serviceWorkers: "block",
    });
    try {
      await context.addInitScript(() => localStorage.setItem("ninjanvr_locale", "en"));
      await context.route("**/*", (route) =>
        route.request().url().startsWith(origin + "/") ? route.continue() : route.abort()
      );
      const explore = await context.newPage();
      explore.setDefaultTimeout(8000);
      await explore.clock.setFixedTime(new Date("2027-11-07T16:00:00Z"));
      const working = new Map([
        ["tie-middle", event("tie-middle")],
        ["deleted", event("deleted", ts - 1)],
        ["remote-delete", event("remote-delete", ts - 2)],
        ["outside", event("outside", ts, { camera: "test_other" })],
      ]);
      const fallback = Array.from({ length: 58 }, (_, i) => event(`cache-${i}`, ts + 100 - i));
      let socket;
      await explore.routeWebSocket(/\/ws$/, (ws) => { socket = ws; });
      let firstFailure = true;
      let datedFailure = true;
      let resumed = false;
      let releasePage;
      const release = new Promise((resolve) => { releasePage = resolve; });
      const initial = [working.get("tie-middle"), working.get("deleted"), working.get("remote-delete")];
      await explore.route(/\/api\/events\?/, async (route) => {
        const params = new URL(route.request().url()).searchParams;
        if (params.get("page") !== "true") return route.fulfill({ json: fallback });
        if (!params.has("after") && firstFailure) {
          firstFailure = false;
          return route.fulfill({ status: 503 });
        }
        if (params.has("after") && datedFailure) {
          datedFailure = false;
          return route.fulfill({ status: 503 });
        }
        if (params.get("cursor") === "next") {
          await release;
          resumed = true;
          return route.fulfill({ json: {
            events: [...initial, event("old-match", ts - 10, { data: { notes: "needle" } })],
            next_cursor: null,
          } });
        }
        if (params.get("favorites") === "1") {
          return route.fulfill({ json: { events: [initial[1]], next_cursor: null } });
        }
        return route.fulfill({ json: { events: initial, next_cursor: "next" } });
      });
      await explore.route(/\/api\/event_ids\?/, (route) => {
        const ids = new URL(route.request().url()).searchParams.get("ids").split(",");
        return route.fulfill({ json: ids.flatMap((id) => working.has(id) ? [working.get(id)] : []) });
      });
      await explore.route(/\/api\/events\/deleted$/, (route) => {
        if (route.request().method() !== "DELETE") return route.continue();
        working.delete("deleted");
        return route.fulfill({ json: { success: true } });
      });
      await explore.route(/\/api\/recordings\/days\?/, (route) => route.fulfill({
        json: [{ day: "2027-11-07", events: 2, duration: 60, hours: [] }],
      }));

      await explore.goto(origin + "/explore");
      const alert = explore.getByRole("alert").filter({ hasText: "Could not load events." });
      const emptyText = explore.getByText("No tracked object events match the active filter criteria.");
      const retry = explore.getByRole("button", { name: "Retry", exact: true });
      const images = explore.locator(".nvr-list-row img.nvr-queue-thumb");
      const loadOlder = explore.getByRole("button", { name: "Load older from server" });
      const readIds = () => images.evaluateAll(nodes =>
        nodes.map(node => decodeURIComponent(node.getAttribute("src").split("/")[3]))
      );
      const waitIds = async (ids) => {
        await explore.waitForFunction((ids) => {
          const actual = Array.from(document.querySelectorAll(".nvr-list-row img.nvr-queue-thumb"),
            node => decodeURIComponent(node.getAttribute("src").split("/")[3]));
          return JSON.stringify(actual) === JSON.stringify(ids);
        }, ids);
        assertEqual(await readIds(), ids, "ordered Explore IDs");
      };

      await explore.getByTestId("explore-load-more").waitFor();
      await alert.waitFor();
      assertEqual(await images.count(), 50, "initial failure preserves first 50 of 58 cached items");
      await retry.click();
      await waitIds(["tie-middle", "deleted", "remote-delete"]);

      if (mobile) await explore.getByTestId("explore-filters-toggle").click();
      await explore.getByRole("button", { name: /^Date/ }).click();
      await explore.locator('button[title^="2027-11-07:"]:enabled').click();
      await alert.waitFor();
      assertEqual(await emptyText.count(), 0, "dated failure suppresses empty state");
      assertEqual(await images.count(), 0, "dated query excludes old cache");
      await retry.click();
      await waitIds(["tie-middle", "deleted", "remote-delete"]);

      const camera = explore.getByLabel("Filter objects by camera");
      await camera.selectOption("test_entry");
      await waitIds(["tie-middle", "deleted", "remote-delete"]);
      await explore.getByRole("button", { name: "Delete event deleted", exact: true }).press("Enter");
      await explore.getByRole("button", { name: /Click again to confirm deleting event deleted/ }).press("Enter");
      await waitIds(["tie-middle", "remote-delete"]);
      working.delete("remote-delete");
      socket.send(JSON.stringify({
        topic: "events",
        payload: { type: "delete", before: { id: "remote-delete", camera: "test_entry" } },
      }));
      await waitIds(["tie-middle"]);

      const search = explore.getByLabel("Filter tracked objects").filter({ visible: true });
      await search.fill("needle");
      await waitIds([]);
      const request = explore.waitForRequest((request) =>
        new URL(request.url()).searchParams.get("cursor") === "next"
      );
      await loadOlder.click();
      await request;
      await explore.getByRole("status").filter({ hasText: "Loading history..." }).waitFor();
      assertEqual(await emptyText.count(), 0, "loading suppresses empty state");

      const refreshed = [
        event("tie-z"), event("tie-a"), event("late", ts - 2),
        event("tie-middle", ts, { retain_indefinitely: false, data: { notes: "changed" } }),
      ];
      for (const value of refreshed) working.set(value.id, value);
      const refresh = explore.waitForResponse(/\/api\/event_ids\?/);
      for (const value of [...refreshed, working.get("outside"), event("deleted")]) {
        socket.send(JSON.stringify({
          topic: "events",
          payload: { type: "update", after: { ...value, data: { notes: "stale WS payload" } } },
        }));
      }
      await refresh;
      await search.clear();
      await waitIds(["tie-z", "tie-middle", "tie-a", "late"]);
      releasePage();
      await waitIds(["tie-z", "tie-middle", "tie-a", "late", "old-match"]);
      assertEqual(resumed, true, "cursor response consumed");
      await search.fill("changed");
      await waitIds(["tie-middle"]);
      await search.clear();
      await explore.getByRole("button", { name: "Retained Only" }).click();
      await explore.getByText("No tracked object events match the active filter criteria.").waitFor();
      await waitIds([]);
      // The fixture replays a stale initial row on filter change. A successful
      // delete must still fence it, so the application should show no rows.
      results.push({ mobile, retry: true, continuedFromEmpty: true, stalePageFenced: true, remoteDeletion: true });
    } finally {
      await context.close();
    }
  }
  return results;
}

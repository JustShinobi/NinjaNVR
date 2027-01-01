import { useCallback, useEffect, useRef, useState } from "react";
import type { EventItem } from "../types/nvr";
import { type EventMutationPatch, reconcileEventMutation } from "./operationalFeed";

export type SubscribeToEventUpdates = (
  listener: (id: string, camera: string) => void
) => () => void;

interface Observation {
  event: EventItem | null;
  revision: number;
}

export type ExploreEvents = ReadonlyMap<string, Observation>;

export function mergeExploreEvents(
  previous: ExploreEvents,
  incoming: ReadonlyMap<string, EventItem | null>,
  revision: number
): ExploreEvents {
  const merged = new Map(previous);
  for (const [id, event] of incoming) {
    const known = previous.get(id);
    if (!known || known.revision <= revision) {
      merged.set(id, { event, revision });
    }
  }
  return merged;
}

const encoder = new TextEncoder();

export function compareExploreEvents(a: EventItem, b: EventItem): number {
  if (a.start_time !== b.start_time) return b.start_time - a.start_time;
  // Match SQLite's BINARY collation, including IDs outside ASCII.
  const left = encoder.encode(a.id);
  const right = encoder.encode(b.id);
  for (let i = 0; i < Math.min(left.length, right.length); i++) {
    if (left[i] !== right[i]) return right[i] - left[i];
  }
  return right.length - left.length;
}

export function collectExploreEvents(
  records: ExploreEvents,
  fallback: readonly EventItem[],
  deletedIds: ReadonlySet<string>
): EventItem[] {
  const byId = new Map(fallback.map((event) => [event.id, event]));
  for (const [id, { event }] of records) {
    if (event) byId.set(id, event);
    else byId.delete(id);
  }
  for (const id of deletedIds) byId.delete(id);
  return [...byId.values()].sort(compareExploreEvents);
}

type HistoryStatus = "loading" | "ready" | "error";

interface ExploreHistory {
  url: string;
  status: HistoryStatus;
  records: ExploreEvents;
  hasPage: boolean;
  nextCursor: string | null;
}

function initialHistory(url: string): ExploreHistory {
  return { url, status: "loading", records: new Map(), hasPage: false, nextCursor: null };
}

interface ExplorePage {
  events: EventItem[];
  next_cursor: string | null;
}

const REFRESH_BATCH_SIZE = 50;
const REFRESH_BATCH_DELAY_MS = 200;

export function useExploreHistory(
  url: string,
  cameraFilter: string,
  subscribe: SubscribeToEventUpdates | undefined,
  fallback: readonly EventItem[]
) {
  const [history, setHistory] = useState(() => initialHistory(url));
  const controller = useRef<AbortController | null>(null);
  const busy = useRef(false);
  const revision = useRef(0);

  const load = useCallback(async (cursor: string | null, signal: AbortSignal, advanced?: () => void) => {
    if (busy.current || signal.aborted) return;
    busy.current = true;
    const started = ++revision.current;
    setHistory((prev) => ({ ...prev, status: "loading" }));
    try {
      const request = cursor ? `${url}&cursor=${encodeURIComponent(cursor)}` : url;
      const response = await fetch(request, { credentials: "include", signal });
      if (!response.ok) throw new Error(`HTTP ${response.status}`);
      const page: ExplorePage = await response.json();
      if (!Array.isArray(page.events) ||
          !(page.next_cursor === null || typeof page.next_cursor === "string")) {
        throw new Error("Invalid event page");
      }
      if (signal.aborted) return;
      setHistory((prev) => ({
        url,
        status: "ready",
        records: mergeExploreEvents(
          prev.records,
          new Map(page.events.map((event) => [event.id, event])),
          started
        ),
        hasPage: true,
        nextCursor: page.next_cursor,
      }));
      if (cursor) advanced?.();
    } catch {
      if (!signal.aborted) setHistory((prev) => ({ ...prev, status: "error" }));
    } finally {
      if (!signal.aborted) busy.current = false;
    }
  }, [url]);

  useEffect(() => {
    const scope = new AbortController();
    const { signal } = scope;
    controller.current = scope;
    busy.current = false;
    setHistory(initialHistory(url));

    // WS lifecycle payloads can predate persisted metadata edits. Resolve the
    // affected IDs through the authorized read route and coalesce bursts.
    const pendingIds = new Set<string>();
    let timer: ReturnType<typeof setTimeout> | undefined;
    let refreshing = false;
    const scheduleRefresh = () => {
      if (!signal.aborted && !refreshing && timer === undefined && pendingIds.size > 0) {
        timer = setTimeout(() => void refresh(), REFRESH_BATCH_DELAY_MS);
      }
    };
    const refresh = async () => {
      timer = undefined;
      refreshing = true;
      const ids = [...pendingIds].slice(0, REFRESH_BATCH_SIZE);
      ids.forEach((id) => pendingIds.delete(id));
      const started = ++revision.current;
      try {
        const query = new URLSearchParams({ ids: ids.join(",") });
        const response = await fetch(`/api/event_ids?${query}`, { credentials: "include", signal });
        if (!response.ok) return;
        const events: EventItem[] = await response.json();
        if (!Array.isArray(events)) return;
        const updates = new Map<string, EventItem | null>(ids.map((id) => [id, null]));
        for (const event of events) {
          if (updates.has(event.id)) updates.set(event.id, event);
        }
        if (!signal.aborted) {
          setHistory((prev) => ({
            ...prev,
            records: mergeExploreEvents(prev.records, updates, started),
          }));
        }
      } catch {
        // The loaded history remains usable when a live refresh fails.
      } finally {
        refreshing = false;
        scheduleRefresh();
      }
    };
    const unsubscribe = subscribe?.((id, camera) => {
      if (cameraFilter !== "all" && cameraFilter !== camera) return;
      pendingIds.add(id);
      scheduleRefresh();
    });
    void load(null, signal);
    return () => {
      scope.abort();
      clearTimeout(timer);
      unsubscribe?.();
    };
  }, [url, load, subscribe, cameraFilter]);

  const current = history.url === url ? history : initialHistory(url);

  const patch = (ids: string | ReadonlyArray<string>, change: EventMutationPatch) => {
    const targets = typeof ids === "string" ? [ids] : ids;
    const updatedAt = ++revision.current;
    setHistory((prev) => {
      if (prev.url !== url) return prev;
      const events = targets.flatMap((id) => {
        const record = prev.records.get(id);
        const event = record
          ? record.event
          : !prev.hasPage && fallback.find((event) => event.id === id);
        return event ? [event] : [];
      });
      const updated = reconcileEventMutation({ events, selectedEvent: null }, ids, change).events;
      return {
        ...prev,
        records: mergeExploreEvents(
          prev.records, new Map(updated.map((event) => [event.id, event])), updatedAt
        ),
      };
    });
  };

  return {
    ...current,
    patch,
    loadMore: (advanced: () => void) => {
      if (controller.current) void load(current.nextCursor, controller.current.signal, advanced);
    },
  };
}

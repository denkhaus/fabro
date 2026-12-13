import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { createElement } from "react";
import TestRenderer, { act } from "react-test-renderer";
import { SWRConfig, type Middleware } from "swr";
import type { AxiosResponse } from "axios";

import { generatedAxios } from "./api-client";
import { RUN_LIST_REFRESH_INTERVAL_MS, useAllRuns, useRunsPage } from "./queries";
import { setupReactTestEnv } from "./test-utils";

// The runs-list refresh contract (work#1649): every runs-list query asks
// SWR for a short revalidation cadence and focus revalidation, so a
// title/status patch surfaces in an open board tab without a manual
// browser refresh. Captured here through an SWR middleware that records
// the configuration the hooks hand to SWR.
const capturedConfigs: Array<Record<string, unknown>> = [];

const captureConfig: Middleware = (useSWRNext) => (key, fetcher, config) => {
  capturedConfigs.push(config as Record<string, unknown>);
  return useSWRNext(key, fetcher, config);
};

function stubRunListResponse() {
  const response: AxiosResponse = {
    data: { data: [], meta: { has_more: false } },
    status: 200,
    statusText: "OK",
    headers: {},
    config: { headers: {} } as unknown as AxiosResponse["config"],
  };
  generatedAxios.defaults.adapter = () => Promise.resolve(response);
}

function renderWithCapture(hook: () => unknown): () => void {
  let renderer: ReturnType<typeof TestRenderer.create> | undefined;
  act(() => {
    renderer = TestRenderer.create(
      createElement(
        SWRConfig,
        {
          value: {
            // The app-level default the runs lists must override
            // (entry.tsx disables focus revalidation globally).
            revalidateOnFocus: false,
            use: [captureConfig],
          },
        },
        createElement(function HookHost() {
          hook();
          return null;
        }),
      ),
    );
  });
  return () => {
    act(() => {
      renderer?.unmount();
    });
  };
}

function lastCaptured(): Record<string, unknown> {
  const config = capturedConfigs.at(-1);
  expect(config).toBeDefined();
  return config as Record<string, unknown>;
}

function expectRunListRefreshOptions(config: Record<string, unknown>) {
  expect(config.refreshInterval).toBe(RUN_LIST_REFRESH_INTERVAL_MS);
  expect(config.revalidateOnFocus).toBe(true);
}

describe("runs-list refresh options (work#1649)", () => {
  let teardown: () => void = () => {};
  let unmount: () => void = () => {};

  beforeEach(() => {
    teardown = setupReactTestEnv();
    capturedConfigs.length = 0;
    stubRunListResponse();
  });

  afterEach(() => {
    unmount();
    delete generatedAxios.defaults.adapter;
    capturedConfigs.length = 0;
    teardown();
  });

  test("the refresh cadence sits in the 10-15s band the item names", () => {
    expect(RUN_LIST_REFRESH_INTERVAL_MS).toBeGreaterThanOrEqual(10_000);
    expect(RUN_LIST_REFRESH_INTERVAL_MS).toBeLessThanOrEqual(15_000);
  });

  test("useAllRuns revalidates on the cadence and on focus", () => {
    unmount = renderWithCapture(() => useAllRuns({}));
    expectRunListRefreshOptions(lastCaptured());
  });

  test("useRunsPage revalidates on the cadence and on focus, keeping previous data", () => {
    unmount = renderWithCapture(() => useRunsPage({ limit: 25 }));
    const config = lastCaptured();
    expectRunListRefreshOptions(config);
    expect(config.keepPreviousData).toBe(true);
  });
});

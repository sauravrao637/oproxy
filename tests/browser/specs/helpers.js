// @ts-check
const http = require('node:http');
const { expect } = require('@playwright/test');

async function gotoRail(page, name, heading = name) {
  await page.goto('/');
  await page.getByRole('button', { name, exact: true }).click();
  await expect(page.getByRole('heading', { name: heading, exact: true })).toBeVisible();
}

async function resetWorkspace(request) {
  await request.patch('/admin/workspace', {
    data: {
      patch: {
        active_surface: 'sessions',
        sessions_view: {
          query: '',
          regex: false,
          methods: ['GET', 'POST', 'PUT', 'PATCH', 'DELETE', 'CONNECT', 'OPTIONS', 'HEAD', 'OTHER'],
          status_buckets: ['1', '2', '3', '4', '5', '-'],
          host_focus: [],
          host_filter: null,
          sort: { key: 'ts', dir: 'desc' },
          wire_filter: [],
          app_filter: [],
          view_mode: 'sequence',
          selected_session_id: null,
        },
      },
    },
  });
}

function sampleSession(overrides = {}) {
  const id = overrides.id || `session-${Date.now()}`;
  const host = overrides.host || 'example.test';
  const uri = overrides.uri || `http://${host}/path?q=1`;
  return {
    id,
    timestamp: overrides.timestamp || new Date().toISOString(),
    request: {
      method: overrides.method || 'GET',
      uri,
      headers: overrides.requestHeaders || { accept: 'application/json' },
      body: overrides.requestBody || '',
      host,
      body_bytes: null,
    },
    response: overrides.response === undefined ? {
      status: overrides.status || 200,
      headers: overrides.responseHeaders || { 'content-type': 'application/json' },
      body: overrides.responseBody || '{"ok":true}',
      request_uri: uri,
      session_id: id,
      ttfb_ms: 5,
      body_ms: 3,
      body_bytes: null,
    } : overrides.response,
    metrics: overrides.metrics === undefined ? {
      latency_ms: 42,
      request_size_bytes: 0,
      response_size_bytes: 11,
      status_code: overrides.status || 200,
      ttfb_ms: 5,
      body_ms: 3,
      protocol: overrides.protocol,
    } : overrides.metrics,
    downstream_protocol: overrides.downstream_protocol,
    protocol_context: overrides.protocol_context,
    inspector_data: overrides.inspector_data,
    ws_frames: overrides.ws_frames || [],
  };
}

async function importSession(request, session, merge = false) {
  const res = await request.post('/admin/sessions/import', { data: { sessions: [session], merge } });
  expect(res.ok()).toBeTruthy();
}

async function exportHar(page, choice) {
  await page.getByTitle('Export as HAR').click();
  await page.getByRole('menuitem', { name: choice }).click();
}

/** Runs `run` with the port of a server that answers with `handler`. */
async function withServer(handler, run) {
  const server = http.createServer(handler);
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  try {
    await run(server.address().port);
  } finally {
    server.closeAllConnections();
    await new Promise(resolve => server.close(resolve));
  }
}

module.exports = { exportHar, gotoRail, sampleSession, importSession, resetWorkspace, withServer };

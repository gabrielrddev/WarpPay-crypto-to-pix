const ORDER_HEADER = 'X-WarpPay-Order';
const REQUEST_TIMEOUT_MS = 10000;

// EventSource only sends GET. The PIX key belongs in the request body.
export async function readEventStream(path, body, orderToken, signal, onEvent) {
  const response = await fetch(path, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', [ORDER_HEADER]: orderToken },
    body: JSON.stringify(body),
    signal,
  });
  if (!response.ok) throw new Error(`${path} returned HTTP ${response.status}`);

  if (!response.body) throw new Error(`${path} returned an empty stream`);
  const reader = response.body.pipeThrough(new TextDecoderStream()).getReader();
  let partialFrame = '';
  try {
    for (;;) {
      const { value, done } = await reader.read();
      if (done) return;
      partialFrame += value;
      const frames = partialFrame.split('\n\n');
      partialFrame = frames.pop();
      for (const frame of frames) {
        if (frame.startsWith('data: ')) onEvent(JSON.parse(frame.slice('data: '.length)));
      }
    }
  } finally {
    reader.releaseLock();
  }
}

export async function fetchConfig(signal) {
  const response = await fetch('/api/config', {
    signal: AbortSignal.any([signal, AbortSignal.timeout(REQUEST_TIMEOUT_MS)]),
  });
  if (!response.ok) throw new Error(`/api/config returned HTTP ${response.status}`);
  return response.json();
}

export async function fetchOrder(orderToken, signal) {
  const response = await fetch('/api/order', {
    headers: { [ORDER_HEADER]: orderToken },
    cache: 'no-store',
    signal: AbortSignal.any([signal, AbortSignal.timeout(REQUEST_TIMEOUT_MS)]),
  });
  if (response.status === 404) return { state: 'missing' };
  if (!response.ok) throw new Error(`/api/order returned HTTP ${response.status}`);
  const snapshot = await response.json();
  if (
    !snapshot || typeof snapshot.id !== 'string' || !['buy', 'sell'].includes(snapshot.flow) ||
    !['running', 'completed', 'stopped', 'needs_review'].includes(snapshot.state) ||
    !Array.isArray(snapshot.events)
  ) {
    throw new Error('/api/order returned an invalid snapshot');
  }
  return snapshot;
}

export async function reconcileOrder(orderToken, signal) {
  const response = await fetch('/api/order/reconcile', {
    method: 'POST',
    headers: { [ORDER_HEADER]: orderToken },
    signal: AbortSignal.any([signal, AbortSignal.timeout(REQUEST_TIMEOUT_MS)]),
  });
  if (!response.ok) throw new Error(`/api/order/reconcile returned HTTP ${response.status}`);
}

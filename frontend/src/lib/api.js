// POST a JSON body and call onEvent for every Server-Sent Event in the streamed response.
// EventSource can't be used here: it only sends GET, and a PIX key must never go in a URL.
export async function readEventStream(path, body, signal, onEvent) {
  const response = await fetch(path, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body),
    signal,
  });
  if (!response.ok) throw new Error(`${path} returned HTTP ${response.status}`);

  const reader = response.body.pipeThrough(new TextDecoderStream()).getReader();
  let pending = '';
  // Ends when the server closes the stream (or the signal aborts the read).
  for (;;) {
    const { value, done } = await reader.read();
    if (done) return;
    pending += value;
    const messages = pending.split('\n\n');
    pending = messages.pop();
    for (const message of messages) {
      if (message.startsWith('data: ')) onEvent(JSON.parse(message.slice('data: '.length)));
    }
  }
}

export async function fetchConfig() {
  const response = await fetch('/api/config');
  if (!response.ok) throw new Error(`/api/config returned HTTP ${response.status}`);
  return response.json();
}

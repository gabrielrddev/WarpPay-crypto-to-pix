<script>
  import { onMount } from 'svelte';
  import { readEventStream, fetchConfig } from './lib/api.js';
  import { fmtBRL, fmtSecs, reaisToCents, stepFor } from './lib/format.js';
  import Receipt from './lib/Receipt.svelte';

  const TIMER_TICK_MS = 100;
  const CONNECTION_LOST = 'Conexão com o servidor perdida.';

  let mode = $state('buy'); // 'buy' | 'sell'
  let amount = $state('100.00'); // reais, as typed
  let toAddress = $state('');
  let pixKey = $state('');
  let pixKeyType = $state('EMAIL');

  let isConfigLoaded = $state(false);
  let feeCents = $state(0);
  let explorerTxUrl = $state('');

  let phase = $state('form'); // 'form' | 'running' | 'finished'
  let events = $state([]);
  let qrCodeImage = $state('');
  let deposit = $state({ address: '', usdt: '' });
  let receipt = $state({});
  let errorMessage = $state('');
  let elapsedMs = $state(0);

  let streamController = new AbortController();
  let elapsedTimer = 0;
  let startedAt = 0;

  const isRunning = $derived(phase === 'running');
  const amountCents = $derived(reaisToCents(amount));
  const canStart = $derived(
    isConfigLoaded &&
      amountCents > 0 &&
      (mode === 'buy' ? toAddress.trim().length > 0 : pixKey.trim().length > 0) &&
      !isRunning
  );

  const preview = $derived(
    mode === 'buy'
      ? { label: 'Total no PIX', value: amountCents > 0 ? fmtBRL(amountCents + feeCents) : '—' }
      : { label: 'Você recebe', value: amountCents > feeCents ? fmtBRL(amountCents - feeCents) : '—' }
  );

  // Each step with how long it took since the previous one.
  const timeline = $derived(
    events
      .filter((event) => event.event && event.event !== 'quote')
      .map((event, i, steps) => {
        const previousMs = i > 0 ? steps[i - 1].elapsed_ms : 0;
        return { ...event, delta: Math.max(0, (event.elapsed_ms ?? 0) - previousMs), meta: stepFor(event.event) };
      })
  );

  onMount(async () => {
    try {
      const config = await fetchConfig();
      feeCents = config.fee_cents;
      explorerTxUrl = config.explorer_tx_url;
      isConfigLoaded = true;
    } catch (error) {
      console.error('failed to load /api/config', error);
      errorMessage = CONNECTION_LOST;
    }
  });

  async function start() {
    if (!canStart) return;
    clearRun();
    phase = 'running';

    const [path, body] =
      mode === 'buy'
        ? ['/api/buy', { amount_cents: amountCents, to_address: toAddress.trim() }]
        : ['/api/sell', { amount_cents: amountCents, pix_key: pixKey.trim(), pix_key_type: pixKeyType }];

    streamController = new AbortController();
    startedAt = performance.now();
    elapsedTimer = setInterval(() => (elapsedMs = Math.round(performance.now() - startedAt)), TIMER_TICK_MS);

    try {
      await readEventStream(path, body, streamController.signal, handleEvent);
      if (phase === 'running') fail(CONNECTION_LOST);
    } catch (error) {
      if (error.name === 'AbortError') return;
      console.error(`${path} stream failed`, error);
      fail(CONNECTION_LOST);
    }
  }

  function handleEvent(event) {
    events = [...events, event];
    if (event.event === 'qrcode_created') qrCodeImage = event.br_code_base64;
    if (event.event === 'awaiting_deposit') deposit = { address: event.receive_address, usdt: event.expected_usdt };
    if (event.event === 'error') errorMessage = event.message;
    if (event.event === 'done' || event.event === 'stopped') finish(event);
  }

  function finish(finalEvent) {
    clearInterval(elapsedTimer);
    phase = 'finished';
    receipt = { ...finalEvent.receipt, mode };
  }

  // Keeps an error the server already explained instead of the generic one.
  function fail(message) {
    clearInterval(elapsedTimer);
    phase = 'form';
    errorMessage ||= message;
  }

  function reset() {
    streamController.abort();
    clearInterval(elapsedTimer);
    phase = 'form';
    clearRun();
  }

  function clearRun() {
    events = [];
    qrCodeImage = '';
    deposit = { address: '', usdt: '' };
    receipt = {};
    errorMessage = '';
    elapsedMs = 0;
  }
</script>

<main class="mx-auto flex min-h-screen max-w-xl flex-col gap-6 px-4 py-10">
  <header class="flex items-center justify-between">
    <div class="flex items-center gap-3">
      <div
        class="flex h-10 w-10 items-center justify-center rounded-xl bg-gradient-to-br from-indigo-500 to-emerald-400 text-xl font-black text-white shadow-lg"
      >
        ⚡
      </div>
      <div>
        <h1 class="text-lg font-bold tracking-tight text-white">WarpPay</h1>
        <p class="text-xs text-white/50">PIX ⇄ USDT · Polygon</p>
      </div>
    </div>
    {#if isRunning}
      <div class="flex items-center gap-2 rounded-full bg-white/5 px-3 py-1.5">
        <span class="h-2 w-2 animate-pulse rounded-full bg-emerald-400"></span>
        <span class="tabular-nums text-sm font-semibold text-white">{fmtSecs(elapsedMs)}</span>
      </div>
    {/if}
  </header>

  {#if phase === 'finished'}
    <Receipt {receipt} {explorerTxUrl} {elapsedMs} onReset={reset} />
  {:else}
    <section class="rounded-2xl border border-white/10 bg-white/[0.03] p-6 shadow-xl backdrop-blur">
      <div class="mb-6 grid grid-cols-2 gap-1 rounded-xl bg-black/30 p-1">
        <button
          onclick={() => (mode = 'buy')}
          disabled={isRunning}
          class="rounded-lg py-2 text-sm font-medium transition
          {mode === 'buy' ? 'bg-indigo-500 text-white shadow' : 'text-white/60 hover:text-white'}"
        >
          Comprar USDT
        </button>
        <button
          onclick={() => (mode = 'sell')}
          disabled={isRunning}
          class="rounded-lg py-2 text-sm font-medium transition
          {mode === 'sell' ? 'bg-emerald-500 text-white shadow' : 'text-white/60 hover:text-white'}"
        >
          Vender USDT
        </button>
      </div>

      <div class="space-y-4">
        <label class="block">
          <span class="mb-1 block text-xs font-medium text-white/60">
            {mode === 'buy' ? 'Valor a converter (R$)' : 'Valor bruto em USDT (R$)'}
          </span>
          <input
            type="text"
            inputmode="decimal"
            bind:value={amount}
            disabled={isRunning}
            class="w-full rounded-xl border border-white/10 bg-black/30 px-4 py-3 text-white outline-none focus:border-indigo-400/60 disabled:opacity-50"
          />
        </label>

        {#if mode === 'buy'}
          <label class="block">
            <span class="mb-1 block text-xs font-medium text-white/60">Endereço de destino (Polygon)</span>
            <input
              type="text"
              placeholder="0x…"
              bind:value={toAddress}
              disabled={isRunning}
              class="w-full rounded-xl border border-white/10 bg-black/30 px-4 py-3 font-mono text-sm text-white outline-none focus:border-indigo-400/60 disabled:opacity-50"
            />
          </label>
        {:else}
          <div class="grid grid-cols-3 gap-3">
            <label class="col-span-2 block">
              <span class="mb-1 block text-xs font-medium text-white/60">Chave PIX de destino</span>
              <input
                type="text"
                placeholder="email, CPF, telefone…"
                bind:value={pixKey}
                disabled={isRunning}
                class="w-full rounded-xl border border-white/10 bg-black/30 px-4 py-3 text-sm text-white outline-none focus:border-emerald-400/60 disabled:opacity-50"
              />
            </label>
            <label class="block">
              <span class="mb-1 block text-xs font-medium text-white/60">Tipo</span>
              <select
                bind:value={pixKeyType}
                disabled={isRunning}
                class="w-full rounded-xl border border-white/10 bg-black/30 px-3 py-3 text-sm text-white outline-none focus:border-emerald-400/60 disabled:opacity-50"
              >
                <option>EMAIL</option>
                <option>CPF</option>
                <option>CNPJ</option>
                <option>PHONE</option>
                <option>RANDOM</option>
              </select>
            </label>
          </div>
        {/if}

        <div class="flex items-center justify-between rounded-xl bg-black/20 px-4 py-3 text-sm">
          <span class="text-white/50">Taxa de serviço</span>
          <span class="font-medium text-amber-300">{fmtBRL(feeCents)}</span>
        </div>
        <div class="flex items-center justify-between rounded-xl bg-black/20 px-4 py-3 text-sm">
          <span class="text-white/50">{preview.label}</span>
          <span class="font-semibold text-white">{preview.value}</span>
        </div>

        <button
          onclick={start}
          disabled={!canStart}
          class="w-full rounded-xl bg-gradient-to-r from-indigo-500 to-emerald-500 py-3 font-semibold text-white shadow-lg transition hover:opacity-95 disabled:cursor-not-allowed disabled:opacity-40"
        >
          {isRunning ? 'Processando…' : mode === 'buy' ? 'Gerar PIX e comprar' : 'Iniciar venda'}
        </button>
      </div>
    </section>

    {#if errorMessage}
      <div class="rounded-xl border border-rose-500/30 bg-rose-500/10 px-4 py-3 text-sm text-rose-200">
        {errorMessage}
      </div>
    {/if}

    {#if qrCodeImage}
      <section class="flex flex-col items-center gap-3 rounded-2xl border border-white/10 bg-white/[0.03] p-6">
        <p class="text-sm font-medium text-white/70">Escaneie para pagar</p>
        <img src={qrCodeImage} alt="QR Code PIX" class="h-52 w-52 rounded-lg bg-white p-2" />
      </section>
    {/if}

    {#if deposit.address}
      <section class="rounded-2xl border border-white/10 bg-white/[0.03] p-6">
        <p class="text-sm font-medium text-white/70">Envie exatamente</p>
        <p class="mt-1 text-2xl font-bold text-emerald-300">{deposit.usdt} USDT</p>
        <p class="mt-3 text-xs text-white/50">para o endereço (Polygon):</p>
        <p class="mt-1 break-all rounded-lg bg-black/30 p-3 font-mono text-xs text-white">{deposit.address}</p>
      </section>
    {/if}

    {#if timeline.length}
      <section class="rounded-2xl border border-white/10 bg-white/[0.03] p-6">
        <h3 class="mb-4 text-sm font-semibold text-white/80">Andamento</h3>
        <ol class="space-y-3">
          {#each timeline as step (step.elapsed_ms + step.event)}
            <li class="flex items-center gap-3">
              <span
                class="h-2.5 w-2.5 shrink-0 rounded-full
                {step.meta.tone === 'ok'
                  ? 'bg-emerald-400'
                  : step.meta.tone === 'bad'
                    ? 'bg-rose-400'
                    : step.meta.tone === 'info'
                      ? 'bg-indigo-400'
                      : 'bg-white/30'}"
              ></span>
              <span class="flex-1 text-sm text-white/80">{step.meta.label}</span>
              <span class="tabular-nums text-xs text-white/40">
                {fmtSecs(step.elapsed_ms)}
                <span class="text-white/25">(+{step.delta}ms)</span>
              </span>
            </li>
          {/each}
        </ol>
      </section>
    {/if}
  {/if}

  <footer class="mt-auto pt-4 text-center text-[11px] text-white/30">
    Taxa fixa de {fmtBRL(feeCents)} por transação · cotação USDT ao vivo via CoinGecko
  </footer>
</main>

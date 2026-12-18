<script>
  import { onMount } from 'svelte';
  import { fetchConfig, fetchOrder, readEventStream, reconcileOrder } from './lib/api.js';
  import { fmtBRL, fmtSecs, reaisToCents, stepFor } from './lib/format.js';
  import Receipt from './lib/Receipt.svelte';

  const ORDER_TOKEN_KEY = 'warppay:order';
  const ORDER_REFRESH_MS = 2500;
  const ORDER_REFRESH_LIMIT = 120;
  const DISPLAY_CLOCK_MS = 1000;
  const TOKEN_PATTERN = /^[a-f\d]{8}(?:-[a-f\d]{4}){3}-[a-f\d]{12}$/i;
  const POLYGON_ADDRESS_PATTERN = /^0x[\da-f]{40}$/i;
  const ZERO_ADDRESS = '0x' + '0'.repeat(40);
  const CONNECTION_LOST = 'Conexão com o servidor perdida.';
  const AMOY_CHAIN_ID = 80002;
  const POLYGON_CHAIN_ID = 137;
  const deadlineFormat = new Intl.DateTimeFormat('pt-BR', { dateStyle: 'short', timeStyle: 'short' });
  const PLAN = {
    buy: ['Gerar o QR Code PIX', 'Confirmar pagamento PIX', 'Enviar USDT para sua carteira'],
    sell: ['Calcular cotação em USDT', 'Confirmar depósito na Polygon', 'Enviar PIX para sua chave'],
  };
  const PIX_KEY_TYPES = [
    { value: 'EMAIL', label: 'E-mail' },
    { value: 'CPF', label: 'CPF' },
    { value: 'CNPJ', label: 'CNPJ' },
    { value: 'PHONE', label: 'Telefone' },
    { value: 'RANDOM', label: 'Aleatória' },
  ];

  let mode = $state('buy');
  let amount = $state('');
  let toAddress = $state('');
  let pixKey = $state('');
  let pixKeyType = $state('EMAIL');
  let config = $state({ state: 'loading' });
  let order = $state({ state: 'idle' });
  let orderToken = $state('');
  let events = $state([]);
  let formError = $state('');
  let trackingError = $state('');
  let copyFeedback = $state('');
  let isRefreshing = $state(false);
  let isReconciling = $state(false);
  let isConfirmingExit = $state(false);
  let nowMs = $state(Date.now());
  let refreshTimer = 0;
  let refreshCount = 0;
  let requestController = new AbortController();
  const configController = new AbortController();

  const amountCents = $derived(reaisToCents(amount));
  const feeCents = $derived(config.fee_cents ?? 0);
  const totalCents = $derived(mode === 'buy' ? amountCents + feeCents : amountCents - feeCents);
  const network = $derived(
    config.polygon_chain_id === AMOY_CHAIN_ID
      ? 'Polygon Amoy'
      : config.polygon_chain_id === POLYGON_CHAIN_ID ? 'Polygon Mainnet' : 'Polygon'
  );
  const isTest = $derived(config.pix_sandbox === true || config.polygon_chain_id === AMOY_CHAIN_ID);
  const showsPayoutSubtotal = $derived(mode === 'sell' && config.pix_sandbox === false);
  const currentFlow = $derived(order.flow ?? mode);
  const terminal = $derived(events.findLast((event) => event.event === 'done' || event.event === 'stopped'));
  const quotedUSDT = $derived(events.findLast((event) => event.event === 'usdt_quoted' && typeof event.amount_usdt === 'string')?.amount_usdt ?? '');
  const hasPaidPix = $derived(events.some((event) => event.event === 'payment_confirmed'));
  const showBuyQuote = $derived(order.state === 'running' && currentFlow === 'buy' && quotedUSDT !== '' && !hasPaidPix);
  const qr = $derived(events.findLast((event) => event.event === 'qrcode_created'));
  const deposit = $derived(events.findLast((event) => event.event === 'awaiting_deposit'));
  const pendingExpiry = $derived(qr?.expires_at ?? deposit?.deposit_expires_at ?? 0);
  const hasExpired = $derived(Number.isSafeInteger(pendingExpiry) && pendingExpiry > 0 && pendingExpiry <= nowMs);
  const canPayPix = $derived(showBuyQuote && !hasExpired && qr);
  const canDeposit = $derived(
    order.state === 'running' && !hasExpired && deposit && !events.some((event) => event.event === 'deposit_detected')
  );
  const isTerminal = $derived(['completed', 'stopped', 'needs_review'].includes(order.state));
  const timeline = $derived(events
    .filter((event) => !['order_started', 'quote', 'summary'].includes(event.event))
    .map((event, index, steps) => ({
      ...event,
      ...stepFor(event.event, event.success),
      sequence: index,
      elapsedMs: event.elapsed_ms ?? 0,
      delta: Math.max(0, (event.elapsed_ms ?? 0) - (steps[index - 1]?.elapsed_ms ?? 0)),
    }))
  );

  onMount(() => {
    const displayClock = setInterval(() => (nowMs = Date.now()), DISPLAY_CLOCK_MS);
    loadConfig();
    try {
      const savedToken = localStorage.getItem(ORDER_TOKEN_KEY) ?? '';
      if (TOKEN_PATTERN.test(savedToken)) {
        orderToken = savedToken;
        order = { state: 'checking' };
        refreshOrder();
      }
    } catch (error) {
      console.error('failed to read the tracked order', error);
      formError = 'O navegador bloqueou a recuperação de transações.';
    }
    return () => {
      requestController.abort();
      configController.abort();
      clearInterval(displayClock);
      clearTimeout(refreshTimer);
    };
  });

  async function loadConfig() {
    config = { state: 'loading' };
    const signal = configController.signal;
    try {
      const settings = await fetchConfig(signal);
      if (
        !Number.isSafeInteger(settings.fee_cents) ||
        !Number.isSafeInteger(settings.max_amount_cents) ||
        !Number.isSafeInteger(settings.min_payout_cents)
      ) {
        throw new Error('/api/config returned invalid amount limits');
      }
      config = { ...settings, state: 'ready' };
    } catch (error) {
      if (signal.aborted) return;
      console.error('failed to load configuration', error);
      config = { state: 'error' };
    }
  }

  async function start(event) {
    event.preventDefault();
    if (order.state !== 'idle' || config.state !== 'ready') return;

    formError = validateOrder();
    if (formError) return;

    try {
      const savedToken = localStorage.getItem(ORDER_TOKEN_KEY) ?? '';
      if (TOKEN_PATTERN.test(savedToken)) {
        orderToken = savedToken;
        order = { state: 'checking' };
        await refreshOrder();
        return;
      }
      orderToken = crypto.randomUUID();
      localStorage.setItem(ORDER_TOKEN_KEY, orderToken);
    } catch (error) {
      console.error('failed to save the tracked order', error);
      formError = 'O navegador precisa permitir o armazenamento local para acompanhar a transação.';
      return;
    }

    order = { state: 'starting', flow: mode };
    const isBuy = mode === 'buy';
    const body = isBuy
      ? { amount_cents: amountCents, to_address: toAddress.trim() }
      : { amount_cents: amountCents, pix_key: pixKey.trim(), pix_key_type: pixKeyType };
    if (!isBuy) pixKey = '';

    const signal = requestController.signal;
    try {
      await readEventStream(isBuy ? '/api/buy' : '/api/sell', body, orderToken, signal, receiveEvent);
    } catch (error) {
      if (signal.aborted) return;
      console.error('order event stream disconnected', error);
    }
    await refreshOrder();
  }

  function validateOrder() {
    if (amountCents <= 0 || amountCents > config.max_amount_cents) {
      return `Informe um valor entre ${fmtBRL(1)} e ${fmtBRL(config.max_amount_cents)}.`;
    }
    if (mode === 'buy') {
      const address = toAddress.trim();
      return POLYGON_ADDRESS_PATTERN.test(address) && address !== ZERO_ADDRESS
        ? '' : 'Informe um endereço válido da rede Polygon.';
    }
    if (totalCents < config.min_payout_cents) {
      return `O valor a receber no PIX deve ser de pelo menos ${fmtBRL(config.min_payout_cents)}.`;
    }
    return pixKey.trim() ? '' : 'Informe a chave PIX de destino.';
  }

  function receiveEvent(event) {
    events.push(event);
    if (event.event === 'order_started') {
      order = { ...order, id: event.order_id, state: 'running' };
    }
    if (event.event === 'done' || event.event === 'stopped') {
      const state = event.success === true ? 'completed'
        : event.reason === 'needs_review' ? 'needs_review'
        : event.event === 'stopped' ? 'stopped' : 'checking';
      order = { ...order, state };
    }
  }

  async function refreshOrder() {
    if (!orderToken || isRefreshing) return;
    clearTimeout(refreshTimer);
    isRefreshing = true;
    trackingError = '';
    const signal = requestController.signal;

    try {
      const snapshot = await fetchOrder(orderToken, signal);
      if (signal.aborted) return;
      if (snapshot.state === 'missing') {
        const rejection = !order.id && events.find((event) => event.event === 'error');
        if (rejection) {
          resetOrder();
          formError = rejection.message || 'O servidor recusou a solicitação.';
          return;
        }
        order = { ...order, state: 'missing' };
        return;
      }
      order = snapshot;
      events = snapshot.events;
      if (snapshot.state !== 'running') return;
    } catch (error) {
      if (signal.aborted) return;
      console.error('failed to recover order status', error);
      trackingError = CONNECTION_LOST;
    } finally {
      isRefreshing = false;
    }

    refreshCount += 1;
    if (refreshCount < ORDER_REFRESH_LIMIT) {
      refreshTimer = setTimeout(refreshOrder, ORDER_REFRESH_MS);
    } else {
      trackingError ||= 'A atualização automática foi pausada. Consulte o status para continuar.';
    }
  }

  function retryStatus() {
    refreshCount = 0;
    refreshOrder();
  }

  async function verifyOrder() {
    if (isReconciling) return;
    isReconciling = true;
    isConfirmingExit = false;
    const signal = requestController.signal;
    trackingError = '';
    try {
      await reconcileOrder(orderToken, signal);
      refreshCount = 0;
      await refreshOrder();
    } catch (error) {
      if (signal.aborted) return;
      console.error('failed to request order reconciliation', error);
      trackingError = 'Não foi possível iniciar a verificação. Consulte o status e tente novamente.';
    } finally {
      isReconciling = false;
    }
  }

  function resetOrder() {
    try {
      if (localStorage.getItem(ORDER_TOKEN_KEY) === orderToken) localStorage.removeItem(ORDER_TOKEN_KEY);
    } catch (error) {
      console.error('failed to clear the tracked order', error);
      trackingError = 'O navegador não conseguiu liberar o acompanhamento desta transação.';
      return;
    }
    requestController.abort();
    requestController = new AbortController();
    clearTimeout(refreshTimer);
    refreshCount = 0;
    orderToken = '';
    order = { state: 'idle' };
    events = [];
    formError = '';
    trackingError = '';
    copyFeedback = '';
    isConfirmingExit = false;
  }

  async function copy(text, label) {
    try {
      await navigator.clipboard.writeText(text);
      copyFeedback = label;
    } catch (error) {
      console.error('failed to copy payment details', error);
      copyFeedback = 'Não foi possível copiar. Selecione o texto para copiar manualmente.';
    }
  }
</script>

<a class="skip-link" href="#main">Ir para o conteúdo</a>

<header class="site-header">
  <div class="shell header-inner">
    <div class="wordmark">
      <span class="brand-mark" aria-hidden="true"><i></i><i></i></span>
      <span>WarpPay</span>
    </div>
    {#if config.state === 'ready'}
      <div class={['network-label', { 'is-test': isTest }]}>
        <span aria-hidden="true"></span>
        {isTest ? 'Ambiente de teste' : network}
      </div>
    {/if}
  </div>
</header>

<main class="shell page" id="main">
  <div class="page-heading">
    <h1>PIX <span aria-hidden="true">⇄</span><span class="sr-only"> e </span> USDT</h1>
    <p>Compre USDT via PIX ou venda USDT e receba em reais.</p>
  </div>

  <div class="workbench">
    <section class="order-panel" aria-labelledby="order-heading">
      {#if order.state === 'idle'}
        <div class="panel-heading">
          <h2 id="order-heading">Nova transação</h2>
        </div>
        <div class="direction" role="group" aria-label="Tipo de transação">
          <button type="button" aria-pressed={mode === 'buy'} onclick={() => { mode = 'buy'; formError = ''; }}>
            Comprar USDT
          </button>
          <button type="button" aria-pressed={mode === 'sell'} onclick={() => { mode = 'sell'; formError = ''; }}>
            Vender USDT
          </button>
        </div>

        <form onsubmit={start}>
          <label class="field">
            <span>{mode === 'buy' ? 'Valor a converter (R$)' : 'Valor bruto em USDT (R$)'}</span>
            <span class="amount-field">
              <span aria-hidden="true">R$</span>
              <input type="text" inputmode="decimal" placeholder="0,00" bind:value={amount} required />
            </span>
          </label>
          {#if mode === 'buy'}
            <label class="field">
              <span>Endereço de destino (Polygon)</span>
              <input class="code-text" type="text" placeholder="0x…" spellcheck="false" autocomplete="off" bind:value={toAddress} required />
            </label>
          {:else}
            <div class="field-pair">
              <label class="field">
                <span>Chave PIX de destino</span>
                <input type="text" placeholder="email, CPF, telefone…" spellcheck="false" autocomplete="off" bind:value={pixKey} required />
              </label>
              <label class="field">
                <span>Tipo</span>
                <select bind:value={pixKeyType}>
                  {#each PIX_KEY_TYPES as keyType (keyType.value)}
                    <option value={keyType.value}>{keyType.label}</option>
                  {/each}
                </select>
              </label>
            </div>
          {/if}

          <dl class="totals">
            <div><dt>Taxa de serviço</dt><dd>{config.state === 'ready' ? fmtBRL(feeCents) : '—'}</dd></div>
            <div class="total">
              <dt>{mode === 'buy' ? 'Total no PIX' : showsPayoutSubtotal ? 'Subtotal do PIX' : 'Você recebe'}</dt>
              <dd>{amountCents > 0 && totalCents > 0 && config.state === 'ready' ? fmtBRL(totalCents) : '—'}</dd>
            </div>
          </dl>
          {#if showsPayoutSubtotal}
            <p class="provider-note">O provedor PIX desconta sua taxa deste valor.</p>
          {/if}

          {#if formError}
            <p class="notice error" role="alert">{formError}</p>
          {/if}
          {#if config.state === 'error'}
            <p class="notice error" role="alert">{CONNECTION_LOST} <button class="text-button" type="button" onclick={loadConfig}>Tentar novamente</button></p>
          {/if}
          <button class="primary" type="submit" disabled={config.state !== 'ready'}>
            <span>{config.state === 'loading' ? 'Carregando configuração…' : mode === 'buy' ? 'Gerar PIX e comprar' : 'Iniciar venda'}</span>
            <span aria-hidden="true">→</span>
          </button>
        </form>
      {:else if isTerminal}
        <Receipt receipt={terminal?.receipt ?? {}} flow={currentFlow} orderState={order.state}
          reason={terminal?.reason ?? ''} orderId={order.id ?? ''} explorerTxUrl={config.explorer_tx_url ?? ''}
          elapsedMs={terminal?.elapsed_ms ?? 0} onReset={resetOrder} />
        {#if order.state === 'needs_review'}
          <button type="button" class="primary" onclick={verifyOrder} disabled={isReconciling || isRefreshing}>
            {isReconciling ? 'Verificando…' : 'Verificar ordem'}
          </button>
          <button type="button" class="text-button secondary" disabled={isReconciling} onclick={() => (isConfirmingExit = true)}>Encerrar acompanhamento</button>
        {/if}
      {:else}
        <div class="panel-heading">
          <h2 id="order-heading">{order.state === 'missing' ? 'Transação não localizada' : 'Sua transação'}</h2>
          {#if order.id}<p class="code-text order-id">{order.id}</p>{/if}
        </div>

        {#if showBuyQuote}
          <dl class="locked-quote">
            <div><dt>Você recebe</dt><dd>{quotedUSDT.replace('.', ',')} <span>USDT</span></dd></div>
          </dl>
        {/if}

        {#if order.state === 'missing'}
          <p>O servidor não encontrou a transação. Consulte o status novamente antes de iniciar outra.</p>
          <button class="primary" type="button" onclick={retryStatus} disabled={isRefreshing}>Consultar status</button>
          {#if !order.id}<button type="button" class="text-button secondary" onclick={() => (isConfirmingExit = true)}>Encerrar acompanhamento</button>{/if}
        {:else if canPayPix}
          <p>Escaneie para pagar ou copie o código no aplicativo do seu banco.</p>
          <div class="payment-details">
            <img src={qr.br_code_base64} alt="QR Code PIX" width="172" height="172" />
            {#if qr.br_code}
              <label class="field"><span>PIX copia e cola</span><input class="code-text" readonly value={qr.br_code} /></label>
              <button class="primary" type="button" onclick={() => copy(qr.br_code, 'Código PIX copiado.')}>Copiar código PIX</button>
            {/if}
          </div>
        {:else if canDeposit}
          <p>Envie exatamente <strong class="deposit-amount">{deposit.expected_usdt} USDT</strong></p>
          <div class="payment-details">
            <label class="field"><span>Endereço de depósito · {network}</span><input class="code-text" readonly value={deposit.receive_address} /></label>
            <button class="primary" type="button" onclick={() => copy(deposit.receive_address, 'Endereço copiado.')}>Copiar endereço</button>
          </div>
        {:else}
          <p role="status">{hasExpired ? 'Prazo de envio encerrado. Aguardando confirmação do servidor.'
            : order.state === 'running' ? 'Processando…' : 'Consultando o status da transação…'}</p>
        {/if}
        {#if (canPayPix || canDeposit) && Number.isSafeInteger(pendingExpiry) && pendingExpiry > 0}
          <p class="deadline">Envie até {deadlineFormat.format(pendingExpiry)}.</p>
        {/if}
        <p class="copy-feedback" role="status">{copyFeedback}</p>
      {/if}

      {#if isConfirmingExit}
        <div class="notice">
          <p>Este navegador deixará de acompanhar esta transação. Se você já enviou PIX ou USDT, consulte o status antes de enviar novamente.</p>
          <button type="button" class="text-button secondary" onclick={resetOrder}>Confirmar encerramento</button>
          <button type="button" class="text-button secondary" onclick={() => (isConfirmingExit = false)}>Voltar</button>
        </div>
      {/if}

      {#if trackingError}
        <p class="notice error" role="alert">
          {trackingError}
          <button type="button" class="text-button" onclick={retryStatus} disabled={isRefreshing}>Consultar status</button>
        </p>
      {/if}
    </section>

    <aside class="activity" aria-labelledby="activity-heading">
      <div class="activity-heading">
        <span class="activity-glyph" aria-hidden="true"></span>
        <h2 id="activity-heading">Andamento</h2>
      </div>
      {#if timeline.length}
        <ol class="timeline" aria-live="polite">
          {#each timeline as step (step.sequence)}
            <li class={step.tone}>
              <span class="step-marker" aria-hidden="true"></span>
              <span>{step.label}</span>
              <time class="step-time" datetime={`PT${fmtSecs(step.elapsedMs).toUpperCase()}`} title={`+${step.delta} ms`}>{fmtSecs(step.elapsedMs)}</time>
            </li>
          {/each}
        </ol>
      {:else}
        <p class="activity-description">{order.state === 'idle' ? 'Acompanhe cada etapa assim que iniciar a transação.' : 'Aguardando os primeiros eventos da transação.'}</p>
        <ol class="timeline planned">
          {#each PLAN[currentFlow] as step (step)}
            <li><span class="step-marker" aria-hidden="true"></span><span>{step}</span></li>
          {/each}
        </ol>
      {/if}

      {#if config.state === 'ready'}
        <div class="activity-network">
          <p>Rede <strong>{network}</strong></p>
          {#if isTest}<p>Use apenas ativos de teste neste ambiente.</p>{/if}
        </div>
      {/if}
    </aside>
  </div>

  <footer class="site-footer">
    <span>WarpPay</span>
    <span>Cotação USDT ao vivo via CoinGecko</span>
  </footer>
</main>

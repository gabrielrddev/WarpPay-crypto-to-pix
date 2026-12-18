<script>
  import { fmtBRL, fmtSecs, shortHash } from './format.js';

  let { receipt, explorerTxUrl, elapsedMs, onReset } = $props();

  const isBuy = $derived(receipt.flow === 'buy');
  const isSuccess = $derived(receipt.success === true);
  const explorerLink = (hash) => new URL(hash, explorerTxUrl).href;

  const COPIED_FEEDBACK_MS = 1500;

  let isCopied = $state(false);
  async function copy(text) {
    try {
      await navigator.clipboard.writeText(text);
      isCopied = true;
      setTimeout(() => (isCopied = false), COPIED_FEEDBACK_MS);
    } catch (error) {
      console.error('failed to copy the transaction hash', error);
    }
  }
</script>

<div class="rounded-2xl border border-white/10 bg-white/[0.03] p-6 shadow-xl backdrop-blur">
  <div class="mb-5 flex items-center justify-between">
    <div class="flex items-center gap-3">
      <span
        class="flex h-9 w-9 items-center justify-center rounded-full text-lg
        {isSuccess ? 'bg-emerald-500/15 text-emerald-400' : 'bg-rose-500/15 text-rose-400'}"
      >
        {isSuccess ? '✓' : '✕'}
      </span>
      <div>
        <h2 class="text-lg font-semibold text-white">Comprovante</h2>
        <p class="text-xs text-white/50">
          {isBuy ? 'Compra de USDT' : 'Venda de USDT'} · {isSuccess ? 'Concluída' : 'Não concluída'}
        </p>
      </div>
    </div>
    <div class="text-right">
      <div class="text-2xl font-bold tabular-nums text-white">{fmtSecs(elapsedMs)}</div>
      <div class="text-[11px] uppercase tracking-wide text-white/40">tempo total</div>
    </div>
  </div>

  <dl class="divide-y divide-white/5 text-sm">
    {#if isBuy}
      <div class="flex justify-between py-2.5">
        <dt class="text-white/50">Valor convertido</dt>
        <dd class="font-medium text-white">{fmtBRL(receipt.net_brl_cents)}</dd>
      </div>
      <div class="flex justify-between py-2.5">
        <dt class="text-white/50">Taxa de serviço</dt>
        <dd class="font-medium text-amber-300">{fmtBRL(receipt.fee_cents)}</dd>
      </div>
      <div class="flex justify-between py-2.5">
        <dt class="text-white/50">Total pago no PIX</dt>
        <dd class="font-semibold text-white">{fmtBRL(receipt.pix_total_cents)}</dd>
      </div>
      <div class="flex justify-between py-2.5">
        <dt class="text-white/50">Cotação</dt>
        <dd class="font-medium text-white">
          {receipt.exchange_rate ? `R$ ${receipt.exchange_rate} / USDT` : '—'}
          <span class="ml-1 text-xs text-white/40">({receipt.rate_source ?? '—'})</span>
        </dd>
      </div>
      <div class="flex justify-between py-2.5">
        <dt class="text-white/50">USDT enviado</dt>
        <dd class="font-semibold text-emerald-300">
          {receipt.amount_usdt ? `${receipt.amount_usdt} USDT` : '—'}
        </dd>
      </div>
    {:else}
      <div class="flex justify-between py-2.5">
        <dt class="text-white/50">USDT recebido</dt>
        <dd class="font-semibold text-emerald-300">
          {receipt.received_usdt_base_units ? `${receipt.expected_usdt} USDT` : '—'}
        </dd>
      </div>
      <div class="flex justify-between py-2.5">
        <dt class="text-white/50">Valor bruto</dt>
        <dd class="font-medium text-white">{fmtBRL(receipt.gross_brl_cents)}</dd>
      </div>
      <div class="flex justify-between py-2.5">
        <dt class="text-white/50">Taxa de serviço</dt>
        <dd class="font-medium text-amber-300">{fmtBRL(receipt.fee_cents)}</dd>
      </div>
      <div class="flex justify-between py-2.5">
        <dt class="text-white/50">Você recebe no PIX</dt>
        <dd class="font-semibold text-white">{fmtBRL(receipt.payout_cents)}</dd>
      </div>
      {#if receipt.payout_id}
        <div class="flex justify-between py-2.5">
          <dt class="text-white/50">ID do saque</dt>
          <dd class="font-mono text-xs text-white/80">{receipt.payout_id}</dd>
        </div>
      {/if}
    {/if}

    {#if receipt.tx_hash}
      <div class="flex items-center justify-between gap-3 py-2.5">
        <dt class="text-white/50">TXID {isBuy ? '(envio)' : '(depósito)'}</dt>
        <dd class="flex items-center gap-2">
          <a
            href={explorerLink(receipt.tx_hash)}
            target="_blank"
            rel="noreferrer"
            class="font-mono text-xs text-indigo-300 hover:text-indigo-200"
          >
            {shortHash(receipt.tx_hash)}
          </a>
          <button
            onclick={() => copy(receipt.tx_hash)}
            class="rounded border border-white/10 px-1.5 py-0.5 text-[10px] text-white/60 hover:bg-white/5"
          >
            {isCopied ? 'copiado' : 'copiar'}
          </button>
        </dd>
      </div>
    {/if}
  </dl>

  <button
    onclick={onReset}
    class="mt-6 w-full rounded-xl bg-white/10 py-2.5 text-sm font-medium text-white transition hover:bg-white/15"
  >
    Nova transação
  </button>
</div>

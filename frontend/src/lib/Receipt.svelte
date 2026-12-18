<script>
  import { fmtBRL, fmtSecs, shortHash } from './format.js';

  const STOP_MESSAGES = {
    expired: 'PIX expirado. Gere um novo código se quiser tentar novamente.',
    deposit_timeout: 'O depósito não foi confirmado a tempo.',
    payout_timeout: 'O envio do PIX ainda não foi confirmado.',
    pix_error: 'O provedor PIX não conseguiu concluir esta etapa.',
    deposit_error: 'A confirmação do depósito falhou.',
    deposit_unavailable: 'Não foi possível reservar um valor de depósito para esta cotação.',
    quote_error: 'Não foi possível obter uma cotação.',
    too_many_open_orders: 'Há muitas transações abertas. Tente novamente em alguns minutos.',
    needs_review: 'Uma etapa precisa ser conferida antes de repetir a transação.',
    interrupted: 'A transação foi interrompida.',
  };

  let { receipt, flow, orderState, reason, orderId, explorerTxUrl, elapsedMs, onReset } = $props();
  let copyFeedback = $state('');

  const isBuy = $derived(flow === 'buy');
  const isSuccess = $derived(orderState === 'completed' && receipt.success === true);
  const outcome = $derived(orderState === 'needs_review' ? 'Em análise' : isSuccess ? 'Concluída' : 'Não concluída');
  const message = $derived(orderState === 'needs_review' ? STOP_MESSAGES.needs_review
    : STOP_MESSAGES[reason] ?? 'A transação não pôde ser concluída.');
  const hash = $derived(receipt.tx_hash ?? '');
  const hasExplorerLink = $derived(
    /^(https?):\/\//.test(explorerTxUrl) && /^0x[\da-f]{64}$/i.test(hash)
  );

  async function copyHash() {
    try {
      await navigator.clipboard.writeText(hash);
      copyFeedback = 'TXID copiado.';
    } catch (error) {
      console.error('failed to copy the transaction hash', error);
      copyFeedback = 'Não foi possível copiar o TXID.';
    }
  }
</script>

<div class="panel-heading">
  <div class={['result-label', { 'is-success': isSuccess }]}>{outcome}</div>
  <h2 id="order-heading">{isSuccess ? 'Comprovante' : 'Status da transação'}</h2>
  <p>{isBuy ? 'Compra de USDT' : 'Venda de USDT'}</p>
  {#if orderId}<p class="code-text order-id">{orderId}</p>{/if}
  {#if receipt.simulated === true}<p>Pagamento simulado</p>{/if}
</div>

{#if !isSuccess}
  <p class="notice" role="status">{message}</p>
{/if}

<dl class="receipt-details">
  {#if isSuccess && isBuy}
    <div><dt>Valor convertido</dt><dd>{fmtBRL(receipt.net_brl_cents)}</dd></div>
    <div><dt>Taxa de serviço</dt><dd>{fmtBRL(receipt.fee_cents)}</dd></div>
    <div><dt>Total pago no PIX</dt><dd>{fmtBRL(receipt.pix_total_cents)}</dd></div>
    {#if receipt.exchange_rate}
      <div><dt>Cotação</dt><dd>R$ {receipt.exchange_rate} / USDT</dd></div>
    {/if}
    {#if receipt.amount_usdt}
      <div><dt>USDT enviado</dt><dd>{receipt.amount_usdt} USDT</dd></div>
    {/if}
  {:else if isSuccess}
    {#if receipt.received_usdt_base_units && receipt.expected_usdt}
      <div><dt>USDT recebido</dt><dd>{receipt.expected_usdt} USDT</dd></div>
    {/if}
    <div><dt>Valor bruto</dt><dd>{fmtBRL(receipt.gross_brl_cents)}</dd></div>
    <div><dt>Taxa de serviço</dt><dd>{fmtBRL(receipt.fee_cents)}</dd></div>
    {#if Number.isSafeInteger(receipt.payout_provider_fee_cents)}
      <div><dt>Taxa do provedor PIX</dt><dd>{fmtBRL(receipt.payout_provider_fee_cents)}</dd></div>
    {/if}
    <div><dt>Você recebe no PIX</dt><dd>{fmtBRL(receipt.payout_net_cents ?? receipt.payout_cents)}</dd></div>
  {:else if isBuy && receipt.pix_paid === true && Number.isSafeInteger(receipt.pix_total_cents)}
    <div><dt>Total pago no PIX</dt><dd>{fmtBRL(receipt.pix_total_cents)}</dd></div>
  {:else if !isBuy && receipt.deposit_confirmed === true && receipt.expected_usdt}
    <div><dt>USDT recebido</dt><dd>{receipt.expected_usdt} USDT</dd></div>
  {/if}
  {#if receipt.payout_id}
    <div><dt>ID do saque</dt><dd class="code-text">{receipt.payout_id}</dd></div>
  {/if}
  {#if hash}
    <div>
      <dt>TXID {isBuy ? '(envio)' : '(depósito)'}</dt>
      <dd class="receipt-hash">
        {#if hasExplorerLink}
          <a class="code-text" href={explorerTxUrl + hash} target="_blank" rel="noreferrer">{shortHash(hash)}</a>
        {:else}
          <span class="code-text" title={hash}>{shortHash(hash)}</span>
        {/if}
        <button type="button" class="text-button" onclick={copyHash}>copiar</button>
      </dd>
    </div>
  {/if}
  {#if elapsedMs > 0}<div><dt>Tempo total</dt><dd>{fmtSecs(elapsedMs)}</dd></div>{/if}
</dl>

<p class="copy-feedback" role="status">{copyFeedback}</p>
{#if orderState !== 'needs_review'}
  <button class="primary" type="button" onclick={onReset}>Nova transação <span aria-hidden="true">→</span></button>
{/if}

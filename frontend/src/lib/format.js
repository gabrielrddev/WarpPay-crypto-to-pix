// Formatting helpers and human labels for the CLI event stream.
// Money stays in integer centavos; nothing here goes through fractional numbers.

export const fmtBRL = (cents) => {
  const sign = cents < 0 ? '-' : '';
  const absolute = Math.abs(cents);
  const reais = Math.floor(absolute / 100).toLocaleString('pt-BR');
  const centavos = String(absolute % 100).padStart(2, '0');
  return `${sign}R$ ${reais},${centavos}`;
};

export const fmtSecs = (ms) => `${Math.floor(ms / 1000)}.${Math.floor((ms % 1000) / 100)}s`;

// "100", "100.5", "100,50" -> centavos. Anything else -> 0, which the form treats as invalid.
export const reaisToCents = (text) => {
  const match = /^(\d{1,9})(?:[.,](\d{1,2}))?$/.exec(text.trim());
  if (!match) return 0;
  return Number(match[1]) * 100 + Number((match[2] ?? '').padEnd(2, '0'));
};

export const shortHash = (hash) => (hash ? `${hash.slice(0, 8)}…${hash.slice(-6)}` : '—');

// Event name -> { label, tone } for the timeline.
const STEPS = {
  quote: { label: 'Cotação calculada', tone: 'muted' },
  qrcode_created: { label: 'QR Code PIX gerado', tone: 'info' },
  payment_confirmed: { label: 'Pagamento PIX confirmado', tone: 'ok' },
  summary: { label: 'Resumo da etapa', tone: 'muted' },
  conversion_calculated: { label: 'Conversão BRL → USDT', tone: 'info' },
  tx_broadcasted: { label: 'Transação enviada ao mempool', tone: 'info' },
  tx_confirmed: { label: 'Transação confirmada on-chain', tone: 'ok' },
  awaiting_deposit: { label: 'Aguardando depósito de USDT', tone: 'info' },
  deposit_detected: { label: 'Depósito detectado', tone: 'info' },
  deposit_confirmed: { label: 'Depósito confirmado', tone: 'ok' },
  payout_created: { label: 'Saque PIX criado', tone: 'info' },
  payout_completed: { label: 'Saque PIX concluído', tone: 'ok' },
  payout_failed: { label: 'Saque PIX falhou', tone: 'bad' },
  expired: { label: 'PIX expirado', tone: 'bad' },
  deposit_timeout: { label: 'Depósito não recebido a tempo', tone: 'bad' },
  payout_timeout: { label: 'Saque não concluído a tempo', tone: 'bad' },
  stopped: { label: 'Interrompido', tone: 'bad' },
  error: { label: 'Erro', tone: 'bad' },
  done: { label: 'Concluído', tone: 'ok' },
};

export const stepFor = (eventName) => STEPS[eventName] || { label: eventName, tone: 'muted' };

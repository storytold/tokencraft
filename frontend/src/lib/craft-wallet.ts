export type CraftWalletBalance = {
  currency: "USD";
  availableUsdUnits: string;
  postedUsdUnits: string;
  reservedUsdUnits: string;
  underReview: boolean;
};

export type WalletTopup = {
  id: string;
  provider: "stripe" | "paypal";
  amountCents: number;
  checkoutUrl: string | null;
  createdAt?: string | null;
  paidAt: string | null;
  closedAt?: string | null;
  expiresAt: string;
  refundedCents: number;
  presentmentCurrency?: string | null;
  presentmentAmount?: string | null;
};

export type WalletEntry = {
  id: string;
  kind: string;
  caller: string;
  reference: string | null;
  deltaUsdUnits: string;
  postedAt: string;
};

export const walletBillingPath = "/v1/billing/craft-wallet";
const usd = new Intl.NumberFormat("en-US", { style: "currency", currency: "USD" });
export const formatWalletCents = (cents: number) => usd.format(cents / 100);

export function walletPaymentAmount({ presentmentCurrency, presentmentAmount, paidAt, amountCents }: WalletTopup) {
  if (!paidAt) return;
  if (!presentmentCurrency && !presentmentAmount) return formatWalletCents(amountCents);
  if (!presentmentCurrency || !presentmentAmount || !/^\d+$/.test(presentmentAmount)) return;
  const minor = Number(presentmentAmount);
  if (!Number.isSafeInteger(minor) || !/^[a-z]{3}$/i.test(presentmentCurrency)) return;
  const format = new Intl.NumberFormat("en-US", {
    style: "currency", currency: presentmentCurrency, currencyDisplay: "code",
  });
  const digits = ["ISK", "UGX"].includes(presentmentCurrency.toUpperCase())
    ? 2 : format.resolvedOptions().maximumFractionDigits ?? 2;
  return format.format(minor / 10 ** digits);
}

export function walletTopupStatus(topup: WalletTopup) {
  if (topup.refundedCents >= topup.amountCents) return "Refunded";
  if (topup.refundedCents > 0) return "Partially refunded";
  if (topup.paidAt) return "Confirmed";
  if (topup.closedAt) return "Closed";
  return "Payment pending";
}

const unitsPerDollar = 10n ** 24n;
const wholeDollars = new Intl.NumberFormat("en-US");

export function formatWalletUsd(value: string): string {
  const units = BigInt(value);
  const magnitude = units < 0n ? -units : units;
  const whole = wholeDollars.format(magnitude / unitsPerDollar);
  const fraction = (magnitude % unitsPerDollar).toString().padStart(24, "0")
    .replace(/0+$/, "").padEnd(2, "0");
  return `${units < 0n ? "-" : ""}$${whole}.${fraction}`;
}

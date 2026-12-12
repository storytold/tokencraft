export type CraftWalletBalance = {
  currency: "USD";
  availableUsdUnits: string;
  postedUsdUnits: string;
  reservedUsdUnits: string;
  underReview: boolean;
};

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

import { useEffect, useState } from "react";
import { Link } from "react-router-dom";
import { Badge, Button, Card, ToggleChips, skeleton } from "@/components/ui";
import { formatWalletCents, formatWalletUsd, walletBillingPath, walletTopupStatus, type WalletEntry, type WalletTopup } from "@/lib/craft-wallet";
import { errorMessage, gatewayRequest } from "@/lib/gateway";

type View = "activity" | "payments";
type Record = WalletEntry | WalletTopup;
type Page = { entries?: WalletEntry[]; topups?: WalletTopup[]; next: string | null };
const tabs = [{ value: "activity", label: "Activity" }, { value: "payments", label: "Payments" }] as const;
const date = new Intl.DateTimeFormat("en-US", { dateStyle: "medium", timeStyle: "short" });
const labels: { [kind: string]: string } = {
  funding: "Wallet top-up",
  payment_refund: "Payment refund",
  capture: "Job charge",
  job_refund: "Job refund",
  dispute_withdrawal: "Dispute withdrawal",
  dispute_restoration: "Dispute restoration",
};

export const walletDate = (value: string | null | undefined) => value ? date.format(new Date(value)) : undefined;
export const walletProvider = (provider: string) => provider === "stripe" ? "Stripe"
  : provider === "paypal" ? "PayPal" : provider === "tokencraft" ? "TokenCraft" : provider;

export function CraftWalletActivity({ account, revision, onReceipt }: {
  account: string; revision: number; onReceipt: (id: string) => void;
}) {
  const [view, setView] = useState<View>("activity");
  return <Card className="min-w-0 space-y-4 p-card">
    <div className="flex flex-wrap items-center justify-between gap-3">
      <h2 className="font-display text-lg font-semibold">Wallet history</h2>
      <ToggleChips label="Wallet history" look="segmented" items={tabs} value={view} onValueChange={setView} />
    </div>
    <HistoryList key={`${view}/${revision}`} {...{ account, view, onReceipt }} />
  </Card>;
}

function HistoryList({ account, view, onReceipt }: {
  account: string; view: View; onReceipt: (id: string) => void;
}) {
  const [items, setItems] = useState<Record[]>();
  const [next, setNext] = useState<string | null>(null);
  const [page, setPage] = useState<{ before?: string }>({});
  const [error, setError] = useState<string>();
  const [busy, setBusy] = useState(true);

  useEffect(() => {
    const controller = new AbortController();
    const params = new URLSearchParams({ account_id: account });
    if (page.before) params.set("before", page.before);
    void gatewayRequest<Page>(`${walletBillingPath}/${view === "activity" ? "history" : "topups"}?${params}`,
      { signal: controller.signal }).then((result) => {
      if (controller.signal.aborted) return;
      const records = result.entries ?? result.topups ?? [];
      setItems((previous) => page.before ? [...(previous ?? []), ...records] : records);
      setNext(result.next);
    }).catch((cause) => {
      if (!controller.signal.aborted) setError(errorMessage(cause));
    }).finally(() => {
      if (!controller.signal.aborted) setBusy(false);
    });
    return () => controller.abort();
  }, [account, page, view]);

  function load(before?: string) {
    setError(undefined);
    setBusy(true);
    setPage({ before });
  }

  return <>
    {!items && busy && <div role="status" aria-label="Loading wallet history" className={`h-14 ${skeleton}`} />}
    {items?.length === 0 && <p className="text-sm text-muted">
      {view === "activity" ? "Wallet activity will appear here after a payment or job posts." : "No TokenCraft top-ups yet."}
    </p>}
    {items && items.length > 0 && <ul className="divide-y divide-border border-y border-border">
      {items.map((item) => <li key={item.id} className="flex flex-wrap items-center justify-between gap-x-4 gap-y-2 py-3">
        {"deltaUsdUnits" in item ? <>
          <div className="min-w-0">
            <p className="text-sm font-medium">{labels[item.kind] ?? "Wallet adjustment"}</p>
            <p className="text-xs text-muted">{walletProvider(item.caller)} · {walletDate(item.postedAt)}</p>
            {item.reference && <Link className="text-xs font-medium text-brand hover:underline"
              to={`/dashboard/${encodeURIComponent(account)}/requests?${new URLSearchParams({ request_id: item.reference })}`}>
              View request
            </Link>}
          </div>
          <span className="min-w-0 wrap-break-word font-mono text-sm tabular-nums">{formatWalletUsd(item.deltaUsdUnits)}</span>
        </> : <>
          <div className="min-w-0">
            <p className="text-sm font-medium">{formatWalletCents(item.amountCents)} top-up</p>
            <p className="text-xs text-muted">{walletProvider(item.provider)}
              {item.createdAt && ` · ${walletDate(item.createdAt)}`}</p>
          </div>
          <div className="flex flex-wrap items-center gap-2">
            <Badge tone={item.refundedCents || item.closedAt ? "muted" : item.paidAt ? "green" : "amber"}>{walletTopupStatus(item)}</Badge>
            <Button type="button" size="sm" variant="ghost" onClick={() => onReceipt(item.id)}
              aria-label={`View receipt for ${formatWalletCents(item.amountCents)} top-up`}>Receipt</Button>
          </div>
        </>}
      </li>)}
    </ul>}
    {error && <div className="flex flex-wrap items-center gap-2">
      <p role="alert" className="text-sm text-muted">{error}</p>
      <Button type="button" variant="outline" size="sm" onClick={() => load(page.before)}>Retry history</Button>
    </div>}
    {next && !error && <Button type="button" variant="outline" disabled={busy} onClick={() => load(next)}>
      {busy ? "Loading…" : "Load more"}
    </Button>}
  </>;
}

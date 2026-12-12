import { useEffect, useRef, useState } from "react";
import { Link, useSearchParams } from "react-router-dom";
import { Badge, Button, Card, DialogTitle, Modal, Select, buttonClass, skeleton } from "@/components/ui";
import { formatWalletCents, formatWalletUsd, walletBillingPath, walletPaymentAmount, walletTopupStatus,
  type CraftWalletBalance, type WalletTopup } from "@/lib/craft-wallet";
import { errorMessage, gatewayRequest, withProject } from "@/lib/gateway";
import { CraftWalletActivity, walletDate, walletProvider } from "./CraftWalletActivity";
import { WorkspaceHeader } from "./WorkspacePage";

type FundingOptions = { packs: number[]; providers: { id: string; label: string }[] };

function walletWindowUrl(raw: string | undefined) {
  if (!raw) return;
  try {
    const origin = new URL(raw);
    const local = ["localhost", "127.0.0.1", "[::1]"].includes(origin.hostname);
    if ((origin.protocol === "https:" || (local && origin.protocol === "http:"))
      && origin.pathname === "/" && !origin.search && !origin.hash && !origin.username && !origin.password) {
      return new URL("/account", origin).href;
    }
  } catch {
    return;
  }
}

const accountUrl = walletWindowUrl(import.meta.env.VITE_CRAFT_WALLET_ACCOUNT_ORIGIN);

export function CraftWalletBilling({ account }: { account: string }) {
  const [params, setParams] = useSearchParams();
  const attempt = params.get("craft_wallet_topup");
  const [balance, setBalance] = useState<CraftWalletBalance>();
  const [options, setOptions] = useState<FundingOptions>();
  const [choice, setChoice] = useState("");
  const provider = options?.providers.find(({ id }) => id === choice)?.id ?? options?.providers[0]?.id;
  const [error, setError] = useState<string>();
  const [busy, setBusy] = useState(false);
  const [refresh, setRefresh] = useState(0);
  const pending = useRef<AbortController | undefined>(undefined);

  useEffect(() => () => pending.current?.abort(), []);
  useEffect(() => {
    const controller = new AbortController();
    const { signal } = controller;
    async function load() {
      try {
        const [current, funding] = await Promise.all([
          gatewayRequest<CraftWalletBalance>(withProject(walletBillingPath, undefined, account), { signal }),
          gatewayRequest<FundingOptions>(withProject(walletBillingPath + "/options", undefined, account), { signal }),
        ]);
        if (signal.aborted) return;
        setBalance(current);
        setOptions(funding);
        setError(undefined);
      } catch (cause) {
        if (!signal.aborted) setError(errorMessage(cause));
      }
    }
    void load();
    return () => controller.abort();
  }, [account, refresh]);

  function selectReceipt(id?: string) {
    const next = new URLSearchParams(params);
    if (id) next.set("craft_wallet_topup", id);
    else next.delete("craft_wallet_topup");
    setParams(next, { replace: true });
  }

  async function fund(amount: number) {
    if (!provider || pending.current) return;
    const controller = new AbortController();
    pending.current = controller;
    setBusy(true);
    setError(undefined);
    try {
      const intent = ["tokencraft.craft-wallet.topup", account, provider, amount].join(":");
      const key = sessionStorage.getItem(intent) ?? crypto.randomUUID();
      sessionStorage.setItem(intent, key);
      const topup = await gatewayRequest<WalletTopup>(withProject(walletBillingPath + "/topups", undefined, account), {
        method: "POST", signal: controller.signal,
        headers: { "Content-Type": "application/json", "Idempotency-Key": key },
        body: JSON.stringify({ amount_cents: amount, provider }),
      });
      if (controller.signal.aborted) return;
      sessionStorage.removeItem(intent);
      if (topup.checkoutUrl) window.location.assign(topup.checkoutUrl);
      else {
        setRefresh(value => value + 1);
        if (topup.id) selectReceipt(topup.id);
      }
    } catch (cause) {
      if (!controller.signal.aborted) setError(errorMessage(cause));
    } finally {
      pending.current = undefined;
      if (!controller.signal.aborted) setBusy(false);
    }
  }

  return <section className="mx-auto max-w-7xl space-y-5">
    <WorkspaceHeader title="Billing" actions={accountUrl && <a href={accountUrl} target="_blank" rel="noopener noreferrer"
        className={buttonClass({ variant: "outline", size: "sm" })}
        onClick={(event) => {
          if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
          event.preventDefault();
          window.open(accountUrl, "_blank", "popup,noopener,noreferrer,width=500,height=760");
        }}>
        Manage Craft Wallet <span className="sr-only">(opens in a new window)</span>
      </a>} />
    {error && <Card className="space-y-2 p-card">
        <p className="text-sm" role="alert">{error}</p>
        {error.includes("Connect ArtCraft ID") && <Link className="mr-3 text-sm text-brand hover:underline"
          to="/dashboard/user/settings">Open sign-in settings</Link>}
        <Button type="button" variant="outline" onClick={() => setRefresh(value => value + 1)}>Refresh wallet</Button>
    </Card>}
    <div className="grid gap-list lg:grid-cols-2">
      <Card className="min-w-0 space-y-4 p-card">
        <div className="flex flex-wrap items-center justify-between gap-2">
          <h2 className="font-display text-lg font-semibold">Craft Wallet</h2>
          <Badge tone="amber">Sandbox</Badge>
        </div>
        {balance ? <dl className="space-y-3">
          <div>
            <dt className="text-sm text-muted">Available balance</dt>
            <dd className="wrap-break-word font-display text-3xl font-bold tabular-nums">{formatWalletUsd(balance.availableUsdUnits)}</dd>
          </div>
          <div className="flex flex-wrap gap-x-6 gap-y-2 border-t border-border pt-3 text-sm">
            <div><dt className="text-muted">Posted</dt><dd className="font-mono">{formatWalletUsd(balance.postedUsdUnits)}</dd></div>
            <div><dt className="text-muted">Reserved</dt><dd className="font-mono">{formatWalletUsd(balance.reservedUsdUnits)}</dd></div>
          </div>
        </dl> : !error && <div role="status" aria-label="Loading balance" className={`h-20 ${skeleton}`} />}
        {balance?.underReview && <p role="status" className="text-sm text-muted">Wallet spending and top-ups are paused for review.</p>}
      </Card>
      <Card className="min-w-0 space-y-4 p-card">
        <h2 className="font-display text-lg font-semibold">Add funds</h2>
        {!options && !error && <div role="status" aria-label="Loading payment methods" className={`h-20 ${skeleton}`} />}
        {options && options.providers.length === 0 && <p className="text-sm text-muted">Top-ups are unavailable.</p>}
        {provider && options && <>
          <p className="text-sm text-muted">Use a test payment method. Checkout shows the total before payment.</p>
          {options.providers.length > 1 ? <label className="block w-full max-w-xs space-y-1.5 text-sm font-medium">
            Payment method
            <Select value={provider} onValueChange={setChoice} disabled={busy || balance?.underReview}>
              {options.providers.map(({ id, label }) => <option key={id} value={id}>{label}</option>)}
            </Select>
          </label> : <p className="text-sm font-medium">{options.providers[0]?.label}</p>}
          <div className="flex flex-wrap gap-2">
            {options.packs.map((amount) => <Button key={amount} type="button" variant="outline"
              disabled={busy || !balance || balance.underReview} onClick={() => void fund(amount)}>
              Add {formatWalletCents(amount)}
            </Button>)}
          </div>
        </>}
      </Card>
    </div>
    {balance && <CraftWalletActivity account={account} revision={refresh} onReceipt={selectReceipt} />}
    {attempt && <WalletReceipt key={attempt} id={attempt} account={account} onClose={() => {
      selectReceipt();
      setRefresh(value => value + 1);
    }} />}
  </section>;
}

function WalletReceipt({ id, account, onClose }: { id: string; account: string; onClose: () => void }) {
  const [receipt, setReceipt] = useState<WalletTopup>();
  const [error, setError] = useState<string>();
  const [refresh, setRefresh] = useState(0);

  useEffect(() => {
    const controller = new AbortController();
    let timer: ReturnType<typeof setTimeout> | undefined;
    let tries = 0;
    async function load() {
      try {
        const result = await gatewayRequest<WalletTopup>(withProject(
          walletBillingPath + "/topups/" + encodeURIComponent(id), undefined, account), { signal: controller.signal });
        if (controller.signal.aborted) return;
        setReceipt(result);
        setError(undefined);
        if (!result.paidAt && !result.closedAt && tries++ < 30) timer = setTimeout(load, 2000);
      } catch (cause) {
        if (!controller.signal.aborted) setError(errorMessage(cause));
      }
    }
    void load();
    return () => {
      controller.abort();
      clearTimeout(timer);
    };
  }, [account, id, refresh]);

  const paid = receipt && walletPaymentAmount(receipt);
  return <Modal open onClose={onClose} className="space-y-4">
    <DialogTitle className="font-display text-lg font-semibold">Top-up receipt</DialogTitle>
    {!receipt && !error && <div role="status" aria-label="Loading receipt" className={`h-24 ${skeleton}`} />}
    {error && <p role="alert" className="text-sm">{error}</p>}
    {receipt && <>
      <p role="status" className="text-sm">{walletTopupStatus(receipt)}</p>
      <dl className="space-y-2 text-sm">
        <div className="flex justify-between gap-3"><dt className="text-muted">Payment method</dt><dd>{walletProvider(receipt.provider)}</dd></div>
        {paid && <div className="flex justify-between gap-3"><dt className="text-muted">Amount paid</dt><dd>{paid}</dd></div>}
        <div className="flex justify-between gap-3"><dt className="text-muted">{receipt.paidAt ? "Wallet credit" : "Top-up amount"}</dt>
          <dd>{formatWalletCents(receipt.amountCents)}</dd></div>
        {receipt.refundedCents > 0 && <div className="flex justify-between gap-3"><dt className="text-muted">Refunded</dt>
          <dd>{formatWalletCents(receipt.refundedCents)}</dd></div>}
        {receipt.paidAt && <div className="flex justify-between gap-3"><dt className="text-muted">Confirmed</dt><dd>{walletDate(receipt.paidAt)}</dd></div>}
      </dl>
    </>}
    <div className="flex flex-wrap gap-2">
      {receipt?.checkoutUrl && <a href={receipt.checkoutUrl} className={buttonClass({ variant: "primary" })}>Resume checkout</a>}
      {(error || (receipt && !receipt.paidAt && !receipt.closedAt)) &&
        <Button type="button" variant="outline" onClick={() => setRefresh(value => value + 1)}>Refresh receipt</Button>}
      <Button type="button" variant="outline" onClick={onClose}>Close</Button>
    </div>
  </Modal>;
}

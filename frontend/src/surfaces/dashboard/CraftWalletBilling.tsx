import { useEffect, useRef, useState } from "react";
import { useSearchParams } from "react-router-dom";
import { Button, Card, buttonClass } from "@/components/ui";
import { formatWalletUsd, type CraftWalletBalance } from "@/lib/craft-wallet";
import { errorMessage, gatewayRequest, withProject } from "@/lib/gateway";
import { WorkspaceHeader } from "./WorkspacePage";

type Topup = { checkoutUrl: string | null; paidAt: string | null; expiresAt: string };
const packs = [1000, 2500, 5000];
const usd = new Intl.NumberFormat("en-US", { style: "currency", currency: "USD", currencyDisplay: "code" });
const path = "/v1/billing/craft-wallet";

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
  const [params] = useSearchParams();
  const attempt = params.get("craft_wallet_topup");
  const [balance, setBalance] = useState<CraftWalletBalance>();
  const [receipt, setReceipt] = useState<Topup>();
  const [error, setError] = useState<string>();
  const [busy, setBusy] = useState(false);
  const [refresh, setRefresh] = useState(0);
  const pending = useRef<AbortController | undefined>(undefined);
  const intents = useRef(new Map<number, string>());

  useEffect(() => () => pending.current?.abort(), []);
  useEffect(() => {
    const controller = new AbortController();
    const { signal } = controller;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let tries = 0;
    async function load() {
      try {
        const [current, topup] = await Promise.all([
          gatewayRequest<CraftWalletBalance>(withProject(path, undefined, account), { signal }),
          attempt ? gatewayRequest<Topup>(withProject(path + "/topups/" + encodeURIComponent(attempt), undefined, account), { signal }) : undefined,
        ]);
        if (signal.aborted) return;
        setBalance(current);
        setReceipt(topup);
        setError(undefined);
        if (topup && !topup.paidAt && Date.parse(topup.expiresAt) > Date.now() && tries++ < 30) {
          timer = setTimeout(load, 2000);
        }
      } catch (cause) {
        if (!signal.aborted) setError(errorMessage(cause));
      }
    }
    void load();
    return () => {
      controller.abort();
      clearTimeout(timer);
    };
  }, [account, attempt, refresh]);

  async function fund(amount: number) {
    if (pending.current) return;
    const controller = new AbortController();
    pending.current = controller;
    setBusy(true);
    setError(undefined);
    const key = intents.current.get(amount) ?? crypto.randomUUID();
    intents.current.set(amount, key);
    try {
      const topup = await gatewayRequest<Topup>(withProject(path + "/topups", undefined, account), {
        method: "POST", signal: controller.signal,
        headers: { "Content-Type": "application/json", "Idempotency-Key": key },
        body: JSON.stringify({ amount_cents: amount }),
      });
      if (controller.signal.aborted) return;
      intents.current.delete(amount);
      if (topup.checkoutUrl) window.location.assign(topup.checkoutUrl);
      else setRefresh(value => value + 1);
    } catch (cause) {
      if (!controller.signal.aborted) setError(errorMessage(cause));
    } finally {
      pending.current = undefined;
      if (!controller.signal.aborted) setBusy(false);
    }
  }

  return <section className="mx-auto max-w-7xl space-y-6">
    <WorkspaceHeader title="Billing" />
    <Card className="space-y-4 p-6">
      <h2 className="font-display text-lg font-semibold">Craft Wallet sandbox</h2>
      {balance
        ? <p className="wrap-break-word font-display text-3xl font-bold tabular-nums">{formatWalletUsd(balance.availableUsdUnits)}</p>
        : !error && <p role="status">Loading balance…</p>}
      {balance?.underReview && <p role="status">Wallet spending and top-ups are paused for review.</p>}
      {accountUrl && <a href={accountUrl} target="_blank" rel="noopener noreferrer"
        className={buttonClass({ variant: "outline", size: "sm" })}
        onClick={(event) => {
          if (event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
          event.preventDefault();
          window.open(accountUrl, "_blank", "popup,noopener,noreferrer,width=500,height=760");
        }}>
        Manage Craft Wallet <span className="sr-only">(opens in a new window)</span>
      </a>}
      <p className="text-sm text-muted">Use a Stripe test card. Checkout shows the charge in your local currency when supported.</p>
      <div className="flex flex-wrap gap-2">
        {packs.map((amount) => <Button key={amount} type="button" variant="outline"
          disabled={busy || !balance || balance.underReview} onClick={() => void fund(amount)}>
          Add {usd.format(amount / 100)}
        </Button>)}
      </div>
      {receipt && <p role="status">{receipt.paidAt ? "Top-up confirmed."
        : Date.parse(receipt.expiresAt) <= Date.now() ? "Checkout expired." : "Waiting for payment confirmation."}</p>}
      {error && <div className="space-y-2">
        <p role="alert">{error}</p>
        <Button type="button" variant="outline" onClick={() => setRefresh(value => value + 1)}>Refresh wallet</Button>
      </div>}
    </Card>
  </section>;
}

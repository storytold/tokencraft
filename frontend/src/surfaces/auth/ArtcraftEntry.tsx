import { useEffect, useState, type ReactNode } from "react";
import { Link, useSearchParams } from "react-router-dom";
import { Button } from "@/components/ui";
import { api, ApiError } from "@/lib/api";
import { artcraftNotice, startArtcraftSignIn, tokenCraftLoginPath } from "@/lib/artcraft";
import { gatewayEnabled } from "@/lib/gateway";
import { AuthCard } from "./AuthCard";

export function ArtcraftEntry({ destination, register = false, children }: {
  destination: string; register?: boolean; children: ReactNode;
}) {
  const [params] = useSearchParams();
  const status = params.get("artcraft");
  if (!gatewayEnabled) return children;

  return (
    <ArtcraftRedirect key={JSON.stringify([destination, status, register])} destination={destination}
      notice={artcraftNotice(status)} register={register}>
      {children}
    </ArtcraftRedirect>
  );
}

type EntryAction = "sign-in" | "register" | "reauthenticate";

function ArtcraftRedirect({ destination, notice, register, children }: {
  destination: string;
  notice: string | null;
  register: boolean;
  children: ReactNode;
}) {
  const [attempt, setAttempt] = useState<{ action: EntryAction } | null>(notice ? null : { action: register ? "register" : "sign-in" });
  const [phase, setPhase] = useState<"local" | "unavailable" | null>(null);

  useEffect(() => {
    if (!attempt) return;
    const controller = new AbortController();
    const signal = AbortSignal.any([controller.signal, AbortSignal.timeout(10_000)]);

    async function openArtcraft(action: EntryAction) {
      try {
        await startArtcraftSignIn(destination, false, { signal, replace: true,
          intent: action === "register" ? "register" : undefined, reauthenticate: action === "reauthenticate" });
      } catch (error) {
        if (!(error instanceof ApiError) || (error.status !== 404 && error.status !== 503)) throw error;
        const { enabled } = await api.artcraftAvailability(signal).catch((failure: unknown) => {
          if (failure instanceof ApiError && failure.status === 404) return { enabled: false };
          throw failure;
        });
        signal.throwIfAborted();
        if (enabled) throw error;
        setPhase("local");
      }
    }

    void openArtcraft(attempt.action).catch(() => {
      if (!controller.signal.aborted) setPhase("unavailable");
    });
    return () => controller.abort();
  }, [attempt, destination]);

  if (phase === "local") return children;

  if (attempt && phase !== "unavailable") {
    return <span className="sr-only" role="status">Loading sign-in</span>;
  }

  function retry(action: EntryAction) {
    setPhase(null);
    setAttempt({ action });
  }

  const retryAction = attempt?.action ?? (register ? "register" : "reauthenticate");

  return (
    <AuthCard
      title="Sign-in didn’t complete"
      footer={
        <Link to={tokenCraftLoginPath(destination)} className="font-medium text-brand hover:underline">
          Use your original TokenCraft sign-in
        </Link>
      }
    >
      <p role="alert" className="text-sm text-muted">
        {phase === "unavailable" ? "Craft ID is temporarily unavailable. Try again." : notice}
      </p>
      <Button type="button" className="w-full" onClick={() => retry(retryAction)}>
        {notice && !register && phase !== "unavailable" ? "Try another sign-in method" : "Try again"}
      </Button>
      {notice && (
        <Button type="button" variant="outline" className="w-full" onClick={() => retry(register ? "sign-in" : "register")}>
          {register ? "Sign in with Craft ID" : "Register a Craft account"}
        </Button>
      )}
    </AuthCard>
  );
}

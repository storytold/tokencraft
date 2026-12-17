import { useState, type FormEvent } from "react";
import { Link, useLocation, useNavigate, useSearchParams } from "react-router-dom";
import { Button, Input } from "@/components/ui";
import { api, ApiError } from "@/lib/api";
import { artcraftNotice } from "@/lib/artcraft";
import { useAuth } from "@/lib/auth";
import { entryPath, isConnectDestination } from "@/lib/onboarding";
import { safeRedirectPath } from "@/lib/redirect";
import { ArtcraftEntry } from "./ArtcraftEntry";
import { ArtCraftSignIn, AuthCard, CraftSignInStatus, Divider, openCraftAuthorization, SsoRow, useCraftSignInOptions } from "./AuthCard";

export default function Login() {
  const location = useLocation();
  const [params] = useSearchParams();
  const requestedDestination = safeRedirectPath(params.get("redirect_to")) ??
    safeRedirectPath((location.state as { from?: string } | null)?.from);
  const from = requestedDestination ?? "/dashboard";
  const form = <LoginForm from={from} requestedDestination={requestedDestination} />;
  if (params.has("craft") || params.get("method") === "tokencraft" || params.get("artcraft") === "link_required") return form;
  return <ArtcraftEntry destination={from}>{form}</ArtcraftEntry>;
}

function LoginForm({ from, requestedDestination }: { from: string; requestedDestination: string | null | undefined }) {
  const navigate = useNavigate();
  const [params] = useSearchParams();
  const { login } = useAuth();
  const [email, setEmail] = useState("");
  const [password, setPassword] = useState("");
  const [organization, setOrganization] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [restartRequired, setRestartRequired] = useState(false);
  const { options: craft, unavailable } = useCraftSignInOptions();
  const shared = craft?.enabled && !craft.direct;
  const craftResult = params.get("craft");
  const provisionAttempt = params.get("attempt");
  const invitationPage = craftResult === "join" ? new URL(from, window.location.origin) : null;
  const invitation = invitationPage?.pathname === "/join"
    ? invitationPage.searchParams.get("token") ?? invitationPage.searchParams.get("code") ?? undefined
    : undefined;
  const canRestart = craftResult === "create" || Boolean(invitation);
  const [connecting, setConnecting] = useState(craftResult === "needs-link" || craftResult === "google-reauthenticate"
    || params.get("artcraft") === "link_required");
  const providerNotice = craft?.direct ? artcraftNotice(params.get("artcraft")) : null;

  const signupPath = requestedDestination ? entryPath("/signup", requestedDestination) : "/signup";

  const submit = async (e: FormEvent) => {
    e.preventDefault();
    setBusy(true);
    setError(null);
    try {
      if (connecting && shared) {
        const result = await api.craftSignIn({
          email, password, organization: organization.trim() || undefined, return_to: from,
        });
        openCraftAuthorization(result.authorization_url);
        return;
      }
      if (!craft?.legacy_sign_in) return;
      await login(email, password);
      navigate(from, { replace: true });
    } catch (err) {
      setError(err instanceof ApiError ? err.message : "Something went wrong — try again.");
    } finally {
      setBusy(false);
    }
  };

  const startCraft = async (provider: "google" | "github") => {
    setBusy(true);
    setError(null);
    try {
      const result = await api.craftSignInWithProvider(provider, organization.trim() || undefined, from);
      openCraftAuthorization(result.authorization_url);
    } catch (err) {
      setError(err instanceof ApiError ? err.message : "Craft sign-in is temporarily unavailable.");
      setBusy(false);
    }
  };

  const confirm = async () => {
    setBusy(true);
    setError(null);
    try {
      await api.confirmCraftLink();
      window.location.replace(from);
    } catch (err) {
      setError(err instanceof ApiError ? err.message : "The accounts could not be connected. Try again.");
      setBusy(false);
    }
  };

  const createProfile = async () => {
    if (!provisionAttempt) return;
    setBusy(true);
    setError(null);
    try {
      const result = await api.provisionCraftProfile(provisionAttempt);
      window.location.replace(safeRedirectPath(result.redirect_to) ?? "/dashboard");
    } catch (err) {
      if (canRestart && err instanceof ApiError && (err.status === 0 || err.status === 401 || err.status >= 500)) {
        setRestartRequired(true);
        setError("Profile setup was interrupted. Sign in again with the same ArtCraft ID to continue.");
      } else {
        setError(err instanceof ApiError ? err.message : "Your TokenCraft profile couldn’t be created. Try again.");
      }
      setBusy(false);
    }
  };

  const restartProvisioning = async () => {
    setBusy(true);
    setError(null);
    try {
      const result = await api.craftSignIn({ invitation, return_to: from });
      openCraftAuthorization(result.authorization_url);
    } catch (err) {
      setError(err instanceof ApiError ? err.message : "Sign-in is temporarily unavailable. Try again.");
      setBusy(false);
    }
  };

  if ((craftResult === "create" || craftResult === "join") && provisionAttempt && !connecting) {
    const invited = craftResult === "join";
    return (
      <AuthCard title={invited ? "Join your TokenCraft workspace" : "Create your TokenCraft profile"}
        subtitle={invited
          ? "Use your ArtCraft ID to create a TokenCraft profile and accept your invitation."
          : "Use your ArtCraft ID to create a TokenCraft profile and a personal workspace."} footer={null}>
        <div className="space-y-4">
          {error && <p role="alert" className="text-sm text-rose-500">{error}</p>}
          {restartRequired ? (
            <Button type="button" className="w-full" disabled={busy} onClick={() => void restartProvisioning()}>
              {busy ? "Opening ArtCraft ID…" : "Sign in again"}
            </Button>
          ) : (
            <Button type="button" className="w-full" disabled={busy} onClick={() => void createProfile()}>
              {busy ? "Creating…" : invited ? "Create profile and join" : "Create TokenCraft profile"}
            </Button>
          )}
          <Button type="button" variant="outline" className="w-full" disabled={busy || !craft?.enabled}
            onClick={() => { setError(null); setConnecting(true); }}>
            Connect an existing TokenCraft account
          </Button>
          <Link to={`/login?${new URLSearchParams({ redirect_to: from })}`} reloadDocument className="block text-center text-sm text-muted hover:text-fg">Cancel</Link>
        </div>
      </AuthCard>
    );
  }

  if (craftResult === "confirm") {
    return (
      <AuthCard title="Connect your TokenCraft account" subtitle="Keep your existing projects, team access, and billing history." footer={null}>
        <div className="space-y-4">
          <p className="text-sm text-muted">Use your Craft account to sign in to this TokenCraft profile from now on.</p>
          {error && <p role="alert" className="text-sm text-rose-500">{error}</p>}
          <Button type="button" className="w-full" disabled={busy} onClick={() => void confirm()}>
            {busy ? "Connecting…" : "Confirm account connection"}
          </Button>
          <Link to={`/login?${new URLSearchParams({ redirect_to: from })}`} reloadDocument className="block text-center text-sm text-muted hover:text-fg">Cancel</Link>
        </div>
      </AuthCard>
    );
  }

  return (
    <AuthCard
      title={connecting && craft?.enabled ? "Connect your TokenCraft account" : "Sign in to TokenCraft"}
      subtitle={craft?.enabled && !connecting ? "Use your ArtCraft ID to sign in."
        : isConnectDestination(from) ? "Sign in to get your API key." : "Sign in to your TokenCraft account."}
      footer={craft?.direct ? (
        <Link to={entryPath("/login", from)} className="font-medium text-brand hover:underline">Continue with ArtCraft ID</Link>
      ) : craft?.legacy_sign_in && !connecting ? (
        <>
          New here?{" "}
          <Link to={signupPath} className="font-medium text-brand hover:underline">
            Create an account
          </Link>
        </>
      ) : null}
    >
      {!craft && <CraftSignInStatus unavailable={unavailable} />}
      {providerNotice && <p role="alert" className="text-sm text-rose-500">{providerNotice}</p>}
      {craft && !craft.enabled && !craft.legacy_sign_in && <CraftSignInStatus unavailable />}
      {craftResult === "reauthenticate" && (
        <p role="status" className="text-sm text-muted">Sign in again with ArtCraft ID to continue.</p>
      )}
      {shared && craft && (
        <div className="space-y-3">
          {!connecting && <ArtCraftSignIn options={craft} returnTo={from} disabled={busy} reauthenticate={craftResult === "reauthenticate"} />}
          {!connecting && craft.legacy_artcraft_portal && (
            <a href={craft.legacy_artcraft_portal} className="block text-center text-sm font-medium text-brand hover:underline">Connect an existing ArtCraft profile</a>
          )}
          <Button type="button" variant="ghost" className="w-full" disabled={busy} onClick={() => { setConnecting(!connecting); setError(null); }}>
            {connecting ? "Back to sign-in" : "Connect an existing TokenCraft account"}
          </Button>
          {connecting && <p className="text-sm text-muted">Confirm your TokenCraft sign-in, then sign in with ArtCraft ID.</p>}
          {connecting && craft.enterprise_sso && <label className="block space-y-1.5 text-sm font-medium">
            <span>Organization domain (optional)</span>
            <Input inputMode="url" autoCapitalize="none" maxLength={253} value={organization}
              onChange={(event) => setOrganization(event.target.value)} />
          </label>}
          {connecting && craft.legacy_google_proof && (
            <Button type="button" variant="secondary" className="w-full" disabled={busy} onClick={() => void startCraft("google")}>
              Connect with Google
            </Button>
          )}
          {connecting && craft.legacy_github_proof && (
            <Button type="button" variant="secondary" className="w-full" disabled={busy} onClick={() => void startCraft("github")}>
              Connect with GitHub
            </Button>
          )}
        </div>
      )}
      {craftResult === "cancelled" && <p role="status" className="text-sm text-muted">ArtCraft ID sign-in was cancelled.</p>}
      {craftResult === "failed" && <p role="alert" className="text-sm text-rose-500">Craft sign-in didn’t finish. Try again.</p>}
      {craftResult === "google-reauthenticate" && <p role="alert" className="text-sm text-rose-500">Sign in to Google again in this browser, then retry the connection.</p>}
      {craft?.legacy_sign_in && (!connecting || craft.direct) && <>
        <SsoRow onSignedIn={() => navigate(from, { replace: true })} destination={from} />
        <Divider />
      </>}
      {(craft?.legacy_sign_in || (shared && connecting)) && <form className="space-y-4" onSubmit={submit}>
        <label className="block space-y-1.5 text-sm font-medium">
          <span>Email</span>
          <Input
            type="email"
            placeholder="you@company.com"
            autoComplete="email"
            value={email}
            onChange={(e) => setEmail(e.target.value)}
            required
          />
        </label>
        <div>
          <label className="block space-y-1.5 text-sm font-medium">
            <span>Password</span>
            <Input
              type="password"
              placeholder="••••••••"
              autoComplete="current-password"
              value={password}
              onChange={(e) => setPassword(e.target.value)}
              required
            />
          </label>
          <div className="mt-1.5 text-right">
            <Link to="/reset" className="text-xs text-muted hover:text-fg">
              Forgot password?
            </Link>
          </div>
        </div>
        {error && <p role="alert" className="rounded-lg bg-rose-500/10 px-3 py-2 text-sm text-rose-500">{error}</p>}
        <Button type="submit" className="w-full" disabled={busy}>
          {busy ? "Signing in…" : connecting ? "Continue to Craft sign-in" : "Sign in"}
        </Button>
      </form>}
    </AuthCard>
  );
}

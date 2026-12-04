import { useState } from "react";
import { Button } from "@/components/ui";
import { api, ApiError } from "@/lib/api";
import { useAuth } from "@/lib/auth";

export function EmailVerificationPrompt() {
  const { user } = useAuth();
  const [busy, setBusy] = useState(false);
  const [notice, setNotice] = useState<{ message: string; error?: boolean } | null>(null);
  if (!user || user.email_verified) return null;
  async function send() {
    setBusy(true);
    setNotice(null);
    try {
      const result = await api.requestEmailVerification();
      setNotice({ message: result.message });
    } catch (error) {
      setNotice({
        message: error instanceof ApiError ? error.message : "Couldn’t start email verification. Try again.",
        error: true,
      });
    } finally {
      setBusy(false);
    }
  }

  return (
    <section id="email-verification" aria-labelledby="verify-email-title"
      className="scroll-mt-24 rounded-lg border border-amber-500/30 bg-amber-500/5 px-4 py-3">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div>
          <h2 id="verify-email-title" className="text-sm font-semibold">Verify your email</h2>
          <p className="text-sm text-muted">Confirm {user.email}.</p>
        </div>
        <Button type="button" variant="outline" size="sm" onClick={send} disabled={busy}>
          {busy ? "Starting verification…" : "Send verification email"}
        </Button>
      </div>
      {notice && (
        <p role={notice.error ? "alert" : "status"} className={`mt-2 text-sm ${notice.error ? "text-rose-500" : "text-muted"}`}>
          {notice.message}
        </p>
      )}
    </section>
  );
}

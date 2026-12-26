import { ChevronDown, ExternalLink } from "lucide-react";
import { createI18n, resolveLanguage } from "@craft/i18n";
import type { ApiUser } from "@/lib/api";
import { MenuItem } from "@/components/ui";
import { UserAvatar } from "@/components/UserAvatar";

const catalogs = {
  "es": { "Account Manager": "Administrador de cuentas" },
  "de": { "Account Manager": "Kontoverwaltung" },
  "fr": { "Account Manager": "Gestion du compte" },
  "pt-BR": { "Account Manager": "Gerenciador de contas" },
};

function accountName(user: ApiUser) {
  return user.display_name?.trim() || user.craft_profile?.handle || "Craft ID";
}

export function AccountIdentity({ user }: { user: ApiUser }) {
  const name = accountName(user);
  return (
    <span className="inline-flex items-center gap-2 font-sans text-[14px] font-semibold tracking-normal text-fg normal-case">
      <UserAvatar user={user} className="size-8 text-xs md:size-6 touch:md:size-8" navigation />
      <span className="hidden max-w-26 truncate md:block">{name}</span>
      <ChevronDown size={14} aria-hidden className="hidden md:block" />
    </span>
  );
}

export function AccountManager({ user, menu = false }: { user: ApiUser; menu?: boolean }) {
  if (!user.account_manager_url) return null;
  const { t } = createI18n(resolveLanguage(user.preferred_locale, navigator.languages), catalogs);
  const link = { href: user.account_manager_url, referrerPolicy: "no-referrer" } as const;
  return menu ? (
    <MenuItem render={<a {...link} />}>
      <ExternalLink className="size-4" aria-hidden /> {t("Account Manager")}
    </MenuItem>
  ) : <a {...link} className="inline-block mt-2 text-sm font-medium text-brand hover:underline">{t("Account Manager")}</a>;
}

export function AccountMenuHeading({ user }: { user: ApiUser }) {
  return (
    <>
      <div className="px-2 py-2 wrap-anywhere">
        {(user.display_name || user.craft_profile) && <p className="text-sm font-semibold">{accountName(user)}</p>}
        {user.craft_profile?.handle && <p className="text-xs text-muted">@{user.craft_profile.handle}</p>}
        <p className="truncate text-xs text-muted">{user.email}</p>
      </div>
      <AccountManager user={user} menu />
    </>
  );
}

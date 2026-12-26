import { useState } from "react";
import type { ApiAvatar, CraftProfile } from "@/lib/api";
import { cn } from "@/lib/cn";
import { monogramGradientCss } from "@/lib/gradients";

/** The minimum a caller must know to render someone: any of ApiUser / ApiMember /
 * ApiAccountUser satisfies this shape. */
export type AvatarUser = {
  craft_profile?: CraftProfile;
  display_name: string | null;
  email: string;
  avatar?: ApiAvatar | null;
};

/** Monogram initials from the display name (fallback: email). */
export function userInitials(user: AvatarUser): string {
  const name = user.display_name?.trim();
  if (name) {
    const parts = name.split(/\s+/);
    const first = parts[0]?.[0] ?? "";
    const last = parts.length > 1 ? (parts[parts.length - 1][0] ?? "") : "";
    return (first + last).toUpperCase() || "?";
  }
  return (user.email[0] ?? "?").toUpperCase();
}

/**
 * The user's avatar. When the API reports CDN links (custom upload or mirrored gravatar),
 * renders the image straight from the CDN; otherwise — or if the image fails to load —
 * renders the letter monogram.
 */
export function UserAvatar({ user, className, navigation }: { user: AvatarUser; className?: string; navigation?: boolean }) {
  const [failed, setFailed] = useState<string | null>(null);
  const image = user.craft_profile ? user.craft_profile.picture : user.avatar?.links?.cdn_url;

  if (image && failed !== image) {
    return (
      <img
        src={image}
        referrerPolicy="no-referrer"
        alt=""
        onError={() => setFailed(image)}
        className={cn("object-cover", !navigation && "rounded-full", className)}
      />
    );
  }
  if (navigation) {
    const name = user.display_name?.trim() || user.craft_profile?.handle || "Craft ID";
    return <span aria-hidden className={cn("grid place-items-center bg-brand/10 text-brand font-bold", className)}>
      {Array.from(name)[0]?.toUpperCase()}
    </span>;
  }
  return (
    <span
      className={cn("grid place-items-center rounded-full font-semibold text-white", className)}
      style={{ background: monogramGradientCss(user.avatar?.monogram_gradient) }}
    >
      {userInitials(user)}
    </span>
  );
}

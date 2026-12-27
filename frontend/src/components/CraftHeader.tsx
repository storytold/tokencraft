import type { ReactNode } from "react";
import { ArrowUpRight } from "lucide-react";
import { Link } from "react-router-dom";
import { ThemeToggle } from "@/components/ui";

/** Keep product controls between the shared home links and the account corner. */
export function CraftHeader({ children, account, menu }: {
  children: ReactNode;
  account: ReactNode;
  menu?: ReactNode;
}) {
  return (
    <header className="craft-header sticky top-0 z-40 border-b border-border bg-surface text-fg">
      <div className="mx-auto flex min-h-[3.375rem] max-w-[84rem] flex-wrap items-center gap-x-2 px-2.5 max-[375px]:px-2 sm:gap-x-5 sm:px-8">
        <Link to="/" aria-label="TokenCraft home" className="inline-flex min-h-[3.375rem] items-center text-[1.35rem]/none font-extrabold tracking-[-.04em] sm:text-[1.56rem] max-[375px]:text-lg">
          token<span className="text-brand">.</span>craft<span className="font-normal tracking-[-.02em] text-brand">.ing</span>
        </Link>
        <a href="https://craft.ing/" aria-label="Crafting Hub"
          className="flex min-h-11 min-w-7 items-center justify-center gap-1.5 font-mono text-[11px] font-medium tracking-[.14em] text-muted uppercase transition-colors hover:text-fg sm:ml-3">
          <span className="hidden sm:inline">Crafting Hub</span>
          <span className="max-[375px]:hidden sm:hidden">Hub</span>
          <ArrowUpRight className="size-3.5" aria-hidden />
        </a>
        {children}
        <div className="ml-auto flex items-center gap-0.5 sm:gap-2">
          <ThemeToggle className="border-transparent bg-transparent" />
          {account}
          {menu}
        </div>
      </div>
    </header>
  );
}

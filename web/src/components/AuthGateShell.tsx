import type { ReactNode } from "react";
import { LocaleSwitch, ThemeSwitch } from "./Sidebar";
import { cx } from "./ui";

export function AuthGateShell(p: { maxWidth?: string; ariaLabelledBy?: string; children: ReactNode }) {
  return (
    <div className="h-dvh w-full overflow-y-auto bg-page-canvas text-label text-foreground">
      <div className="flex min-h-full flex-col">
        <header className="flex shrink-0 items-center justify-end gap-2 px-4 pt-3 sm:px-6 sm:pt-4">
          <LocaleSwitch compact />
          <ThemeSwitch />
        </header>
        <main className="flex flex-1 items-center justify-center px-4 py-4 sm:px-6">
          <section
            aria-labelledby={p.ariaLabelledBy}
            className={cx("w-full rounded-card bg-surface p-6 shadow-card sm:p-7", p.maxWidth ?? "max-w-[420px]")}
          >
            {p.children}
          </section>
        </main>
      </div>
    </div>
  );
}

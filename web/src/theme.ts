import { useEffect } from "react";

export const THEME_KEY = "spawn.theme";
export const THEME_EVENT = "spawn:theme-change";
export const THEME_CHOICES = ["system", "light", "dark"] as const;
export type ThemeChoice = (typeof THEME_CHOICES)[number];

const LIGHT_QUERY = "(prefers-color-scheme: light)";

export function resolveTheme(choice: ThemeChoice, systemDark: boolean): "light" | "dark" {
  return choice === "system" ? (systemDark ? "dark" : "light") : choice;
}

function apply(choice: ThemeChoice) {
  const light = window.matchMedia?.(LIGHT_QUERY).matches ?? false;
  const theme = resolveTheme(choice, !light);
  document.documentElement.dataset.theme = theme;
  document.querySelector('meta[name="color-scheme"]')?.setAttribute("content", theme);
}

export function useTheme(choice: ThemeChoice) {
  useEffect(() => {
    apply(choice);
    if (choice !== "system" || !window.matchMedia) return;
    const query = window.matchMedia(LIGHT_QUERY);
    const follow = () => apply(choice);
    query.addEventListener("change", follow);
    return () => query.removeEventListener("change", follow);
  }, [choice]);
}

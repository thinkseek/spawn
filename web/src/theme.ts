import { useEffect, useState } from "react";

import { browserStorage, readStoredText } from "./browserStorage.ts";

export const THEME_KEY = "spawn.theme";
export const THEME_EVENT = "spawn:theme-change";
export const THEME_CHOICES = ["system", "light", "dark"] as const;
export type ThemeChoice = (typeof THEME_CHOICES)[number];

const LIGHT_QUERY = "(prefers-color-scheme: light)";

export function resolveTheme(choice: ThemeChoice, systemDark: boolean): "light" | "dark" {
  return choice === "system" ? (systemDark ? "dark" : "light") : choice;
}

function readStoredTheme(): ThemeChoice {
  const stored = readStoredText(browserStorage(), THEME_KEY);
  return THEME_CHOICES.includes(stored as ThemeChoice) ? (stored as ThemeChoice) : "system";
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

export function useGlobalTheme() {
  const [choice, setChoice] = useState<ThemeChoice>(readStoredTheme);
  useTheme(choice);
  useEffect(() => {
    const sync = () => setChoice(readStoredTheme());
    window.addEventListener(THEME_EVENT, sync);
    window.addEventListener("storage", sync);
    return () => {
      window.removeEventListener(THEME_EVENT, sync);
      window.removeEventListener("storage", sync);
    };
  }, []);
}

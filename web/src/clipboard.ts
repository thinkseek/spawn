// One copy path for the whole app. The async clipboard API needs a secure
// context (https or localhost); over plain http it is undefined, so the
// older copy command is tried through a hidden textarea. Never throws.

/** Copy the copy command's way: a hidden, read-only textarea is selected
 * and copied, then focus goes back where it was (a terminal keeps its
 * keyboard). Whether the browser says it worked. */
function copyByCommand(text: string): boolean {
  const previous = document.activeElement as HTMLElement | null;
  const area = document.createElement("textarea");
  area.value = text;
  area.setAttribute("readonly", "");
  area.style.position = "fixed";
  area.style.opacity = "0";
  document.body.appendChild(area);
  area.select();
  let copied = false;
  try {
    copied = document.execCommand("copy");
  } catch {
    copied = false;
  }
  area.remove();
  previous?.focus?.();
  return copied;
}

/** Copy `text` to the clipboard; resolves to whether it was copied. */
export async function copyText(text: string): Promise<boolean> {
  const clipboard = typeof navigator === "undefined" ? undefined : navigator.clipboard;
  if (clipboard?.writeText) {
    try {
      await clipboard.writeText(text);
      return true;
    } catch {
      // Denied or unfocused: the copy command may still succeed.
    }
  }
  return typeof document === "undefined" ? false : copyByCommand(text);
}

export interface Labels {
  label: string | null;
  task_title: string | null;
  mission_name: string | null;
}

function line(value: unknown): string | null {
  if (typeof value !== "string") return null;
  const one = value.replace(/\s+/g, " ").trim();
  return one || null;
}

export function labels(value: unknown): Labels {
  const raw =
    typeof value === "object" && value !== null && !Array.isArray(value)
      ? (value as Record<string, unknown>)
      : {};
  return {
    label: line(raw.label),
    task_title: line(raw.task_title),
    mission_name: line(raw.mission_name),
  };
}

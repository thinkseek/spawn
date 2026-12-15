import { cx } from "../ui";
import type { AgentPresenceKind } from "./agentPresence.ts";

export interface AgentPresenceSceneProps {
  kind: AgentPresenceKind;
  size?: "sm" | "md";
  className?: string;
}

export const PRESENCE_ACTIVE_KINDS: ReadonlySet<AgentPresenceKind> = new Set([
  "reading",
  "editing",
  "running",
  "searching",
  "thinking",
  "coordinating",
  "attention",
]);

function SceneArt({ kind, compact }: { kind: AgentPresenceKind; compact: boolean }) {
  const sw = compact ? 2.2 : 1.7;
  switch (kind) {
    case "idle":
      return (
        <>
          {/* Gentle floating steam wisps */}
          <path
            className="presence-anim-steam"
            d="M15.5 14.5c0-1.9 1.6-2.3 1.6-4.2"
            stroke="var(--presence-accent)"
            strokeWidth={sw}
            strokeLinecap="round"
            fill="none"
          />
          <path
            className="presence-anim-steam-2"
            d="M21 13.5c0-2 1.6-2.5 1.6-4.6"
            stroke="var(--presence-accent)"
            strokeWidth={sw}
            strokeLinecap="round"
            fill="none"
          />
          {!compact && (
            <path
              className="presence-anim-steam-3"
              d="M26 14.8c0-1.7 1.4-2.1 1.4-3.8"
              stroke="var(--presence-accent)"
              strokeWidth={1.4}
              strokeLinecap="round"
              fill="none"
            />
          )}
          {/* Ceramic coffee cup */}
          <path
            d="M11.5 18.5h17.5v7.5a7 7 0 0 1-7 7h-3.5a7 7 0 0 1-7-7v-7.5Z"
            fill="var(--surface)"
            stroke="var(--presence-ink)"
            strokeWidth={sw}
            strokeLinejoin="round"
          />
          {/* Warm brew band */}
          <path
            d="M13 21h14.5v2.6H13Z"
            fill="var(--presence-soft)"
            opacity="0.7"
          />
          {/* Cup handle */}
          <path
            d="M29 20.5h2.2a3.3 3.3 0 0 1 0 6.6H29"
            fill="none"
            stroke="var(--presence-ink)"
            strokeWidth={sw}
            strokeLinecap="round"
          />
          {/* Saucer */}
          <path
            d="M9.5 35.5h24"
            stroke="var(--presence-accent)"
            strokeWidth={sw}
            strokeLinecap="round"
          />
        </>
      );

    case "reading":
      return (
        <>
          {/* Open book / codebook pages */}
          <path
            d="M7.5 12.5c3.8-1 9.5-.8 14.5 1.8 5-2.6 10.7-2.8 14.5-1.8v20.2c-3.8-1-9.5-.7-14.5 1.8-5-2.5-10.7-2.8-14.5-1.8V12.5Z"
            fill="var(--surface)"
            stroke="var(--presence-ink)"
            strokeWidth={sw}
            strokeLinejoin="round"
          />
          <path
            d="M22 14.3v20.2"
            stroke="var(--presence-border)"
            strokeWidth={1.4}
          />
          {/* Text lines */}
          <path
            d="M11.5 18.5h6.5M11.5 23h5.5M11.5 27.5h6.5M25.5 18.5h7M25.5 23h5.5M25.5 27.5h6.5"
            stroke="var(--presence-soft)"
            strokeWidth={sw}
            strokeLinecap="round"
          />
          {/* Animated scanning highlight bar */}
          <rect
            className="presence-anim-scan"
            x="10.2"
            y="16.2"
            width="23.6"
            height="3.6"
            rx="1.8"
            fill="var(--presence-accent)"
            opacity="0.32"
          />
        </>
      );

    case "editing":
      return (
        <>
          {/* Clean code sheet */}
          <rect
            x="8.5"
            y="8.5"
            width="23.5"
            height="27.5"
            rx="4"
            fill="var(--surface)"
            stroke="var(--presence-ink)"
            strokeWidth={sw}
          />
          {/* Indented syntax strokes */}
          <path
            d="M13 15.5h8.5M15.5 20.5h11M15.5 25.5h7.5M13 30.5h10"
            stroke="var(--presence-soft)"
            strokeWidth={sw}
            strokeLinecap="round"
          />
          <path
            d="M15.5 20.5h7"
            stroke="var(--presence-accent)"
            strokeWidth={sw}
            strokeLinecap="round"
          />
          {/* Animated editorial stylus */}
          <g className="presence-anim-write">
            <path
              d="M34.8 11.2 25.2 20.8l-1.5 4.2 4.2-1.5 9.6-9.6a1.9 1.9 0 0 0-2.7-2.7Z"
              fill="var(--presence-pill-bg)"
              stroke="var(--presence-ink)"
              strokeWidth={sw}
              strokeLinejoin="round"
            />
            <circle cx="24" cy="24.8" r="1.1" fill="var(--presence-accent)" />
          </g>
        </>
      );

    case "running":
      return (
        <>
          {/* Soft runner disc */}
          <circle
            cx="22"
            cy="21"
            r="12.5"
            fill="var(--surface)"
            stroke="var(--presence-border)"
            strokeWidth={1.3}
          />
          {/* Smooth rotating segmented gear-orbit */}
          <g className="presence-anim-spin">
            <circle
              cx="22"
              cy="21"
              r="12.5"
              fill="none"
              stroke="var(--presence-accent)"
              strokeWidth={sw}
              strokeLinecap="round"
              strokeDasharray="11 8.6"
            />
          </g>
          {/* Crisp light-UI play chevron */}
          <path
            d="M19.2 15.8 27.6 21l-8.4 5.2v-10.4Z"
            fill="var(--presence-soft)"
            stroke="var(--presence-ink)"
            strokeWidth={sw}
            strokeLinejoin="round"
          />
          {/* Execution cadence waveform dots */}
          {!compact && (
            <>
              <circle cx="15.5" cy="37.5" r="1.4" fill="var(--presence-accent)" opacity="0.45" />
              <circle cx="22" cy="37.5" r="1.6" fill="var(--presence-accent)" />
              <circle cx="28.5" cy="37.5" r="1.4" fill="var(--presence-accent)" opacity="0.45" />
            </>
          )}
        </>
      );

    case "searching":
      return (
        <>
          {/* Background document nodes */}
          <circle cx="13" cy="14" r="2.2" fill="var(--presence-soft)" />
          <circle cx="32" cy="13.5" r="2" fill="var(--presence-soft)" />
          <circle cx="12.5" cy="31" r="2" fill="var(--presence-soft)" />
          {/* Expanding radar pulse */}
          <circle
            className="presence-anim-ring"
            cx="20.5"
            cy="20.5"
            r="9"
            fill="none"
            stroke="var(--presence-accent)"
            strokeWidth={1.4}
          />
          {/* Magnifying lens */}
          <circle
            cx="20.5"
            cy="20.5"
            r="8.2"
            fill="var(--surface)"
            stroke="var(--presence-ink)"
            strokeWidth={sw}
          />
          <circle cx="20.5" cy="20.5" r="2.4" fill="var(--presence-accent)" opacity="0.7" />
          <path
            d="M26.6 26.6 34.5 34.5"
            stroke="var(--presence-ink)"
            strokeWidth={sw + 0.6}
            strokeLinecap="round"
          />
        </>
      );

    case "thinking":
      return (
        <>
          {/* Soft breathing ripple halo */}
          <circle
            className="presence-anim-breathe"
            cx="22"
            cy="22"
            r="13.5"
            fill="var(--presence-soft)"
            opacity="0.45"
          />
          <circle
            cx="22"
            cy="22"
            r="9.2"
            fill="var(--surface)"
            stroke="var(--presence-border)"
            strokeWidth={1.2}
          />
          {/* Editorial 4-point contemplation spark */}
          <path
            d="M22 12.2 24.4 19.6 31.8 22 24.4 24.4 22 31.8 19.6 24.4 12.2 22 19.6 19.6 22 12.2Z"
            fill="var(--presence-pill-bg)"
            stroke="var(--presence-ink)"
            strokeWidth={sw}
            strokeLinejoin="round"
          />
          {/* Orbital constellation dots */}
          {!compact && (
            <>
              <circle cx="11" cy="12" r="1.7" fill="var(--presence-accent)" />
              <circle cx="33.5" cy="12.5" r="1.5" fill="var(--presence-accent)" opacity="0.75" />
              <circle cx="32.5" cy="33" r="1.7" fill="var(--presence-accent)" opacity="0.6" />
            </>
          )}
        </>
      );

    case "coordinating":
      return (
        <>
          {/* Relay links between hub nodes */}
          <path
            className="presence-anim-relay"
            d="M12.5 14.5 22 22 32 14M22 22v11.5"
            fill="none"
            stroke="var(--presence-accent)"
            strokeWidth={sw}
            strokeLinecap="round"
          />
          {/* Satellite nodes */}
          <circle cx="12" cy="14" r="3.6" fill="var(--surface)" stroke="var(--presence-ink)" strokeWidth={sw} />
          <circle cx="32" cy="14" r="3.6" fill="var(--surface)" stroke="var(--presence-ink)" strokeWidth={sw} />
          <circle cx="22" cy="33.5" r="3.6" fill="var(--surface)" stroke="var(--presence-ink)" strokeWidth={sw} />
          {/* Central hub */}
          <circle cx="22" cy="22" r="4.6" fill="var(--presence-soft)" stroke="var(--presence-ink)" strokeWidth={sw} />
          <circle cx="22" cy="22" r="1.6" fill="var(--presence-ink)" />
        </>
      );

    case "attention":
      return (
        <>
          {/* Pulsing warm amber beacon halo */}
          <circle
            className="presence-anim-ring"
            cx="22"
            cy="22"
            r="13.5"
            fill="none"
            stroke="var(--presence-accent)"
            strokeWidth={1.7}
          />
          {/* Rounded warm beacon emblem */}
          <circle
            cx="22"
            cy="22"
            r="11.5"
            fill="var(--surface)"
            stroke="var(--presence-ink)"
            strokeWidth={sw}
          />
          <path
            d="M22 15.2v7.8"
            stroke="var(--presence-ink)"
            strokeWidth={sw + 0.6}
            strokeLinecap="round"
          />
          <circle cx="22" cy="27.6" r="1.6" fill="var(--presence-accent)" />
        </>
      );

    case "offline":
      return (
        <>
          {/* Quiet sleeping crescent moon */}
          <path
            d="M27.8 25.8A9.8 9.8 0 0 1 16.2 14.2a9.8 9.8 0 1 0 11.6 11.6Z"
            fill="var(--surface)"
            stroke="var(--presence-ink)"
            strokeWidth={sw}
            strokeLinejoin="round"
          />
          {/* Quiet desk line */}
          <path
            d="M11 34.5h22"
            stroke="var(--presence-soft)"
            strokeWidth={sw}
            strokeLinecap="round"
          />
          {!compact && (
            <>
              <circle cx="28.5" cy="13.5" r="1.3" fill="var(--presence-accent)" opacity="0.65" />
              <circle cx="33" cy="17.5" r="1" fill="var(--presence-accent)" opacity="0.5" />
            </>
          )}
        </>
      );
  }
}

export function AgentPresenceScene({ kind, size = "md", className }: AgentPresenceSceneProps) {
  const compact = size === "sm";
  const dim = compact ? 20 : 44;
  return (
    <span
      data-presence-scene={kind}
      data-presence-tone={kind}
      data-presence-size={size}
      aria-hidden="true"
      className={cx(
        "relative inline-flex shrink-0 items-center justify-center overflow-hidden border",
        "presence-stage",
        compact ? "size-5 rounded-md" : "size-11 rounded-lg",
        className,
      )}
    >
      <svg
        width={dim}
        height={dim}
        viewBox="0 0 44 44"
        className="block size-full"
        focusable="false"
      >
        <SceneArt kind={kind} compact={compact} />
      </svg>
    </span>
  );
}

// Public barrel for the Wave 3 Track 3A web client micro-framework (issue
// #389): strict runtime decoders, the pure virtual-list engine and its React
// viewport, the local-first reactive resource store with its React adapter,
// and the standardized keyboard/theme utilities the app already owns
// (`../keys.ts`, `../theme.ts`) re-exported through one entry point.

export {
  MAX_DECODE_DEPTH,
  DecodeError,
  describeValue,
  decode,
  tryDecode,
  decodeOrNull,
  decodeOrDefault,
  wireStringIssue,
  decodeString,
  decodeWireString,
  decodeFiniteNumber,
  decodeSafeInt,
  decodeBoolean,
  decodeNull,
  decodeRecord,
  decodeArray,
  decodeNullable,
  decodeOptional,
  decodeLiteral,
  decodeShape,
  decodeTaggedUnion,
  decodeObjectList,
} from "./decoders.ts";
export type {
  Decoder,
  DecodeContext,
  DecodeResult,
  TaggedVariant,
} from "./decoders.ts";

export { retainTreeFocus, isTreeNavKey, TREE_NAV_KEYS } from "./treeFocus.ts";
export type { TreeFocusNode } from "./treeFocus.ts";

export {
  DEFAULT_OVERSCAN,
  VirtualLayout,
  clamp,
  maxScrollTop,
  computeVirtualRange,
  isAtBottom,
  bottomScrollTop,
  captureScrollAnchor,
  scrollTopForAnchor,
  captureKeyAnchor,
  scrollTopForKeyAnchor,
  clampIndex,
  moveSelection,
  moveSelectionPage,
  selectionRange,
  scrollTopForIndex,
} from "./virtualList.ts";
export type { VirtualRange, ScrollAnchor, KeyAnchor } from "./virtualList.ts";

export { VirtualViewport } from "./VirtualViewport.tsx";
export type { VirtualViewportProps } from "./VirtualViewport.tsx";

export {
  DEFAULT_POLL_INTERVAL_MS,
  DEFAULT_LIVE_INTERVAL_MS,
  DEFAULT_HIDDEN_INTERVAL_MS,
  ResourceStore,
} from "./store.ts";
export type {
  ResourceStatus,
  ResourceSnapshot,
  ResourceOptions,
  ResourceHandle,
  ResourceStoreDeps,
} from "./store.ts";

export { useResource, useResourceData } from "./react.ts";

// Standardized keyboard and theme utilities, available from the framework
// entry so new framework-based views import one surface.
export {
  KEY_NAMES,
  panelKey,
  clickArms,
  keyName,
  keyLabel,
  keyHint,
  armHint,
  slashFocusesSearch,
  focusOf,
} from "../keys.ts";
export type { KeyName } from "../keys.ts";
export { THEME_KEY, THEME_CHOICES, resolveTheme, useTheme } from "../theme.ts";
export type { ThemeChoice } from "../theme.ts";

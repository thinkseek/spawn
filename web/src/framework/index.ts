// Public barrel for the Wave 3 Track 3A web client micro-framework (issue
// #389), decoupled from the app shell in Wave 6 Slice 1 / issue #484: strict
// runtime decoders, the pure virtual-list engine and its React viewport,
// the local-first reactive resource store with its React adapter, and the
// stable-key scroll anchor hook. The keyboard/theme utilities that used to
// be re-exported here live in `../keys.ts` and `../theme.ts` (app shell
// modules); framework code never imports upward, and callers import those
// modules directly.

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
  resourceSpecKey,
} from "./store.ts";
export type {
  ResourceStatus,
  ResourceSnapshot,
  ResourceSpec,
  ResourceCadence,
  ResourceUrlSpec,
  ResourceLoadSpec,
  ResourceHandle,
  ResourceStoreDeps,
  ResourceReader,
  ResourceReadOptions,
  FreshSignalMarker,
  TopicResolver,
  StoreFetch,
} from "./store.ts";

export { useResource, useResourceData } from "./react.ts";

export { useKeyScrollAnchor } from "./useKeyScrollAnchor.ts";
export type { KeyScrollAnchorApi } from "./useKeyScrollAnchor.ts";

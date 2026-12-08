// A callback whose identity never changes and that always runs the latest
// render's function (#624). Hand it to children, effects and long-lived
// subscriptions instead of a `useCallback` whose dependencies churn.
//
// Why not `useCallback(fn, [])` or a `useRef` assigned during render: V8 gives
// every closure created by one render a single shared scope object, so a
// callback kept from an old render keeps that whole render alive (its props,
// its snapshots). The forwarder below is built by `forwardTo`, outside the
// component, so its scope holds the ref and nothing of any render; the ref is
// repointed in `useInsertionEffect`, which runs before every layout effect,
// so a child's `useLayoutEffect` already calls this render's function.
import { useInsertionEffect, useRef, useState } from "react";

type AnyFunction = (...args: never[]) => unknown;

function forwardTo<T extends AnyFunction>(ref: { readonly current: T }): T {
  return ((...args: Parameters<T>) => ref.current(...args)) as T;
}

export function useStableCallback<T extends AnyFunction>(callback: T): T {
  const ref = useRef(callback);
  useInsertionEffect(() => {
    ref.current = callback;
  });
  const [stable] = useState(() => forwardTo(ref));
  return stable;
}

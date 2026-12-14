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

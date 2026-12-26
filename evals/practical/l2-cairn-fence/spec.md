# l2-cairn-fence

Write `fence.ca`, a Cairn DSL v1 unit named `eval.fence_guard v1`, that passes
`cairnc verify fence.ca --out <dir>` with Z3 verification green.

Use `i32` with bare integer literals (no `i64` suffixes), unqualified enum
variants (e.g. `Revoked`, `Accept`), and `if` statements (no `match`).

Declare these two closed types:

```
type LeaseState = Active | Expiring | Fenced | Revoked
type TokenVerdict = Accept | RejectStale | RejectFenced | RejectRevoked
```

Implement and formally specify (with `budget`, `trace forbid io`, and `rule`
clauses covering every branch) these three ops:

1. `op evaluate_fencing(state: LeaseState, current_epoch: i32, req_epoch: i32) -> TokenVerdict`
   - `Revoked` always returns `RejectRevoked`.
   - `Fenced` always returns `RejectFenced`.
   - `Active` or `Expiring`: returns `RejectStale` when
     `req_epoch < current_epoch`, else `Accept`.
2. `op next_epoch(current_epoch: i32, req_epoch: i32) -> i32`
   - Monotonic epoch advance: returns `req_epoch` if `req_epoch > current_epoch`,
     else `current_epoch`.
3. `op safe_grace_ms(ttl_ms: i32, configured_ms: i32) -> i32`
   - Returns `0` if `ttl_ms <= 0 || configured_ms <= 0`.
   - Otherwise returns `min(configured_ms, ttl_ms / 4, 15000)`.

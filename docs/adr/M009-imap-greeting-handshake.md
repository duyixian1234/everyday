# ADR M009: IMAP greeting handshake — drain the banner before async-imap logs in

**Status:** Accepted
**Date:** 2026-12-12

## Context

`everyday mail list` stopped returning after a dependency refresh. Symptoms:

- The process never exits, prints nothing, and does not report an error.
- CPU stays flat at ~0.03 s.
- Exactly one TCP connection to `imap.qq.com:993` is ESTABLISHED.
- No timeout fires anywhere, so the CLI waits indefinitely.

The obvious suspects were all wrong, and each was eliminated by measurement
rather than reasoning:

| Hypothesis | Test | Result |
| --- | --- | --- |
| QQ Mail authorization code expired | Raw LOGIN with the stored keyring credential | `a1 OK Success login ok` in 279 ms — **credential valid** |
| Server-side throttling / breakage | TLS + greeting + CAPABILITY + NOOP from Python | all sub-40 ms — **server healthy** |
| Four parallel pool logins tripped a limit | 4 concurrent logins from Python | 4/4 OK in ~0.4 s — **no throttling** |
| `mail_cache.db` write lock / stale journal | read-only probe + `BEGIN IMMEDIATE` write probe + journal check | write lock acquired in 0.00 s, no `-wal`/`-journal` — **no contention** |
| Introduced by the 2026-12-03 dependency sweep | rebuilt the binary from the v0.20.2 `Cargo.lock` | **still hung** — not a dependency regression |

The breakthrough came from instrumenting each poll. Three progressively sharper
experiments:

1. Raw `rustls` + tokio, reading the greeting *first*, then LOGIN → 33 ms / 259 ms, works.
2. Same client, but write LOGIN *first* then read (async-imap's ordering) →
   reads the 110-byte greeting, then **never polls again** until the test's own timeout.
3. A pass-through wrapper that forwards `poll_read` 1:1 → **also hangs**, proving
   the log-in a debug build was not a side effect but a wakeup-timing race.

So the ordering itself is the trigger:

```
read-first  : greeting 38ms -> login reply 279ms   ✅
write-first : greeting 110B -> (never polled again) ❌
```

### Why the ordering matters

`async_imap::Client::new` does **not** read the server banner; `login()` encodes
`LOGIN` immediately and only then starts reading. QQ Mail greets the client and
answers LOGIN in two separate TCP writes. When the client writes before
consuming the greeting, the rustls/tokio read readiness registration for the
*second* read is lost: the future returns `Pending`, the waker never fires
again, and because no deadline was ever set, nothing ever surfaces the stall.

### Why it appeared now

This is a long-latent defect, not a new one. The greeting has never been
consumed (`git log -S greeting -- src/modules/email.rs` is empty since the
module's first commit), and `tokio_util::compat` was there from the start. It
worked for months because async-imap ran on its **default `runtime-async-std`**
feature, whose compat path happened to preserve the wakeup. The 2026-12-03
dependency sweep moved rustls/tokio forward and tipped the race into a
permanent hang. Rebuilding the old lockfile still hangs today — the environment
drifted past the old code, it was not reverted *by* the upgrade.

## Decision

1. **Drain the greeting before handing the stream to async-imap.** `imap_connect`
   reads exactly one CRLF-terminated line and validates it is `* OK` or
   `* PREAUTH` before constructing `Client`. Every later operation is then a
   read-then-write cycle, which polls correctly.
2. **Read byte-at-a-time.** A bulk read could swallow the tagged LOGIN reply
   into a buffer async-imap never reads. The line reader stops at the first
   CRLF and leaves the remainder on the stream.
3. **Put a deadline on it.** 20 s, reported as a `NetworkError` naming the
   phase. The original code had no timeout anywhere on this path, which is why
   the failure was silent instead of a clean error. An 8 KiB cap bounds a
   misbehaving banner.
4. **Switch async-imap to `runtime-tokio`** (`default-features = false`,
   `features = ["runtime-tokio"]`) and drop the `tokio_util::compat` bridge,
   passing the native tokio TLS stream. With the compat bridge the IO ran
   against async-std's reactor; matching the runtime to the reactor removes the
   whole class of cross-runtime wakeup bugs. This also drops `async-std` (and
   its `pin-utils`/`instant` chain) from the dependency graph.
5. **`set_nodelay(true)`** on the IMAP socket. IMAP is request/response;
   Nagle only adds latency and can merge the greeting with a later reply.

## Alternatives considered

- **Retry on timeout.** Treats the symptom; a lost wakeup is deterministic here
  (5/5 attempts hung), so retries would just spin.
- **Wrap the stream to force an extra poll.** The logging wrapper "fixed" the
  hang by perturbing timing — an unstable accident, not a fix.
- **Downgrade rustls/tokio.** Reverting the advisory sweep would reintroduce 21
  security advisories to work around a defect in our own call ordering.
- **Read the greeting from async-imap internals.** `Connection::read_response`
  is crate-private; there is no public pre-login read.

## Consequences

- `mail list` / `read` / `search` / `gc` / timeline pull all recover, because
  they share `imap_connect`. Verified end-to-end against the live account.
- IMAP failures now name the phase and carry a deadline instead of hanging,
  so a stalled server produces an error rather than a frozen terminal.
- `async-std` leaves the dependency graph (a `runtime-async-std`-only crate).
- The regression tests are transport-level and need no network: CRLF boundary,
  silent-server timeout, EOF, oversized line, and the greeting status guard.
- The greeting must be a plain `* OK`/`* PREAUTH` line. A server sending an
  unsolicited untagged response before the banner (legal but rare) would be
  rejected with a clear message rather than silently hanging.

## Cross-references

- IMAP stack: [M001](M001-imap-stack.md)
- Connection pool, which builds four sessions eagerly through this path: [M002](M002-imap-connection-pool.md)
- Original module implementation: `src/modules/email.rs` `imap_connect`

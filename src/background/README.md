# Background runtime handoff

The background owner is deliberately concrete and bounded. Session owns
identity, persistence and delivery; jobs own a cancellation flag and a
joinable worker. No unrestricted shell, detached process, or recursive
child host-action loop is exposed.

- `TaskBook` owns stable agent/bash/Run ID high-water, active status,
  creation-order bookkeeping, transactional mixed user/result FIFO,
  wait receipts by consuming Run scope and pending output byte carry.
  A failed durable callback leaves the inbox and carryover unchanged.
- `Jobs` admits owned local closures from trusted capability adapters,
  starts within per-kind limits, queues agents, drains terminal outcomes,
  and joins workers on stop or teardown. The actual Session adapter uses
  approved isolated local commands, not arbitrary shell dispatch. The
  deterministic mock Run fixture verifies eight-slot admission and the
  pinned one-pending-tool threshold calculation. Automatic production
  whole-JS-Run background transitions are intentionally not enabled.
- `tools.bash({command,background:true})` in explicitly enabled workspace
  process mode returns an owned job ID. `tools.wait([id])` claims terminal
  results once; `tools.stop({id,reason})` cancels and joins. Normal Turns
  wait for owned pending work; detached/unrestricted execution is not
  provided.
- `tools.llm` is a bounded tool-free request using the parent's already
  resolved provider/model/credential/timeout configuration. It has
  per-Run input, call and concurrency bounds, independent transport and
  cache route, JSON parsing/retry, and actual usage accounting.
- `tools.agent` executes a bounded tool-free child reasoning request in an
  independent durable child log, with foreground or owned background
  delivery. Child tasks cannot dispatch host tools. Data-only forks own
  their parent message snapshot and unpaired-call placeholders; reuse
  validates the parent mapping and tool-free child header, retaining
  the actual child Session and task ID. No recursive child tool loop,
  autonomous child file mutation, or detached child process is provided.
- Session logs actual started/finished events and child mappings, then
  commits insert/fold/wait receipts at authoritative history boundaries.
  New result bytes are charged to the next Step (wait receipts do not
  rebill); RunEnd and run_results preserve the own output before folding.
  Provisional final text is withheld while owned work is pending. Step
  limits settle/flush work without another model request.
- The main log reader feeds validated complete records into Recovery.
  Finished-but-undelivered results resume from saved text; unfinished
  tasks become lost and never restart. Legacy delivered messages missing
  a terminal event receive a repair record. Local source/identity
  metadata survives history snapshots but is stripped from provider
  wire. Native replay uses recorded query/agent results, never a live
  request or child execution.

The migration review explicitly distinguishes safe adapted contracts
from original Zig assertions requiring unrestricted or autonomous child
host execution, automatic background Run transitions and detached shell.
TUI interjections enter the active Turn's FIFO and are acknowledged
after a successful insert or fold. The UI retains its own copy until then.
Background-only flushes and final Step limits do not consume those inputs.
Interrupting the dedicated background waiting loop is still separate.

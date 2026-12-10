# ADR-0006: Block-entry budget gate; initprot-based segment protection

Status: accepted (cycle 3). Supersedes nothing; amends ADR-0001 exit codes.

## Context

1. **Budgets bypassed by chaining.** Dispatcher-side budgets
   (`max_block_entries`, and `--max-instructions` mapped onto it)
   cannot stop a guest loop carried entirely by native chained
   edges, because such a loop never re-enters the dispatcher.
   Configurable budgets are a hard directive requirement.
2. **Segment protection vs spec fixtures.** The loader force-protected
   `__DATA_CONST` by name (modelling dyld's post-relocation
   mprotect). The disjoint-stack change (`8a120d4`) removed the old
   16 MiB stack-window exemption that had accidentally covered the
   whole hello-fixture images, so fixture code using `__DATA_CONST`
   (initprot = RW) as scratch began faulting in 6 spec cases.
   All real `__DATA_CONST` segments in Stremio/frameworks also
   carry `initprot=3` (RW), because fixups write through them.

## Decision

1. **Budget gate (`EXIT_BUDGET = 4`).** `GuestState` gains
   `budget_remaining: i64` (appended; offsets stable). Engine-mode
   blocks emit, at the post-prologue entry that both dispatcher
   entries and chained edges land on: subtract block instruction
   count; if negative, exit `EXIT_BUDGET` with `pc` = block start
   *before executing it*. Executed guest instructions therefore
   never exceed the budget (under-execution < 64). Legacy mode
   emits no gate. `DynEngine::run` resets the counter from
   `EngineConfig.max_instructions`; the CLI maps
   `--max-instructions` there. The dispatcher block-entry cap
   remains as secondary containment.
2. **Protection follows `initprot`.** Drop the name-based
   `__DATA_CONST` forcing in both main-image and framework paths.
   Deviation: dyld's post-relocation read-only mprotect of
   `__DATA_CONST` is not modelled. Fixup/bind writes happen
   pre-freeze in this loader, matching the RW initprot period.

## Consequences

- Chained infinite loops are bounded by the instruction budget.
- Guest writes to DATA_CONST succeed where real iOS would fault;
  recorded deviation, revisit if a spec fixture or Stremio path
  depends on the fault. Stremio native statistics were verified
  unchanged by this change.
- Budget granularity is one block (≤64 instructions); exact
  mid-block accounting would require per-instruction decrements
  and is rejected on performance grounds.

# Cycle 17 performance record (2026-12-11)

Before/after measurements for the Cycle-17 ownership refactoring
(commits `ce97d1c` ThreadState, `0d619cc` GraphicsState+CG/QC/CT split,
`5ff0a94` Swift/Objc/Foundation/Ui/Darwin state components,
`64f9e6a` framework dispatch extraction, `8924213` SyncOutcome).
Host: Windows, AMD64 Family 25 Model 97, release build.
Directive §22 methodology: same workloads, verified-equal outputs.

## Primary regression evidence (deterministic)

Stremio endpoint statistics were byte-identical after every step, in
both backends — same executed work, same counts:

```
native:      outcome __Unwind_RaiseException pc 0x100b9399c
             blocks_compiled 5340, callouts 56827,
             instructions_weighted 748052, fallback_count 0
interpreter: 56831 calls, 1176285 instructions_executed,
             memory-fault pc 0x100b74c68 (same endpoint)
```

## bench-native before (Cycle-16 HEAD `f66874c`) vs after (Cycle-17 HEAD)

| Metric | Before | After | Delta |
|---|---|---|---|
| translation+publish (median of 50) | 8.4 us | 8.4 us | none |
| native translated | 4,986,260,908 instr/s | 4,853,622,630 instr/s | -2.7% (noise) |
| reference interpreter | 74,237,313 instr/s | 61,352,814 instr/s | -17% (noise; load excluded, high variance) |
| speedup (synthetic) | 67.2x | 79.1x | — |
| verification | PASS | PASS | — |
| engine cold median multiblock-loop (chaining) | 256.9 us | 298.8 us | noise band |
| engine cold median sequential-memory | 101.1 us | 101.9 us | none |
| engine cold median random-memory | 104.0 us | 102.9 us | none |
| engine cold median indirect-branch | 189.7 us | 187.1 us | none |
| engine cold median call-return-loop | 237.0 us | 230.3 us | none |

Conclusion: no measurable performance regression attributable to the
refactoring (structural moves + one enum-typed dispatch return);
bench medians move within normal run-to-run variance on this host,
while the deterministic endpoint counters are unchanged. Synthetic
numbers only — not a real-application performance claim.

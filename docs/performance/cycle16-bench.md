# Cycle 16 performance record (2026-12-11)

Measured on the development workstation (Windows, AMD64 Family 25
Model 97), release build, after the Cycle-16 decomposition commits
(`9ef411e`..`31c362c`). Purpose: demonstrate no measurable performance
regression from the structural refactoring (directive §22) and record
the current baseline.

## Regression evidence (primary)

The Stremio native endpoint statistics were **byte-identical after
every refactoring step** (and identical to the Cycle-14 baseline):

```
outcome: unsupported import __Unwind_RaiseException at pc 0x100b9399c
blocks_compiled: 5340
callouts: 56827
instructions_weighted: 748052
fallback_count: 0
```

Interpreter parity likewise unchanged: 56,831 calls /
1,176,285 instructions, memory fault at pc `0x100b74c68` (same guest
tokio panic endpoint). Pure module moves cannot change generated code;
these counters prove they did not.

## bench-native (current state, for trend tracking)

```
translated code size: 344 bytes
translation+publish (median of 50): 7.1 us
native translated: 4956224130 guest instr/s (1000000 calls in 0.122s)
reference interpreter: 61501744 guest instr/s (2000 run_trace calls, load excluded)
compiled-rust equivalent: 10278052 calls/s
native/interpreter speedup on this workload: 80.6x
verification: PASS (native, interpreter counts and rust equivalent all agree)
dynamic engine matrix (median of 5 fresh engines; outputs asserted):
engine[multiblock-loop chaining=true]: cold median 252.1us warm median 0.4us (blocks=5 hits=2 misses=5 dispatcher=7 entries=7 callouts=0)
engine[multiblock-loop chaining=false]: cold median 250.0us warm median 1.9us (blocks=5 hits=197 misses=5 dispatcher=202 entries=202 callouts=0)
engine[sequential-memory chaining=true]: cold median 99.1us warm median 0.3us (blocks=2 hits=1 misses=2 dispatcher=3 entries=3 callouts=0)
engine[random-memory chaining=true]: cold median 106.2us warm median 0.4us (blocks=2 hits=1 misses=2 dispatcher=3 entries=3 callouts=0)
engine[indirect-branch chaining=true]: cold median 189.2us warm median 0.4us (blocks=4 hits=21 misses=4 dispatcher=25 entries=25 callouts=0)
engine[call-return-loop chaining=true]: cold median 236.3us warm median 1.9us (blocks=5 hits=201 misses=5 dispatcher=206 entries=206 callouts=0)
```

Synthetic-workload numbers only; not a claim about real-application
performance (directive §22). No pre-Cycle-16 bench run was recorded in
this environment, so the regression claim rests on the identical
endpoint statistics above (same executed work, same counts), not on
bench deltas.

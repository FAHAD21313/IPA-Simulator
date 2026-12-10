# Rules

Behavior the app must keep, learned from corrections. Add one with `rust-anything rules --add`.

- Continue autonomously through every phase without asking the user, always choose the recommended option, and build everything from scratch in Rust until the app runs fully with a professional screen.
- Build every layer to production quality for reuse across apps, not Stremio-specific hacks: implement real semantics for the general ABI/format, and fail loudly on anything unimplemented instead of silently ignoring it. Trace-mode placeholder returns are diagnostic instrumentation only and must never become product behavior.
- Batch ISA coverage: implement AArch64 instruction families in batches from structured encoding rules with batch tests, not by discovering single instructions at each stop.
- Integrated runtime units: classify all Mach-O imports upfront and implement Swift/ObjC/Foundation layers as complete canonical-ABI units, not per-call patches at crash sites.
- High-leverage tracing: at each guest stop, decode the whole surrounding function/block and close all related requirements in the same batch.

# IPA-Simulator — Master Architecture Directive

> Saved verbatim from the project owner's directive (2026-12-10) at the owner's
> request ("save it in the project documentation"). This document supersedes
> earlier architectural proposals where they conflict. Implementation status
> against this directive is tracked in `docs/IMPLEMENTATION_REPORT.md`.

## 1. Mission

You are the principal architect and lead systems engineer of IPA-Simulator.

Your responsibility is to evolve the existing repository into an exceptionally high-performance, professionally engineered, cross-platform iOS ARM64/ARM64e to x86-64 binary translation and application compatibility platform.

The ultimate user experience must be straightforward:

Launch the desktop application, select an IPA file, and run the iOS application inside its own native desktop window, with minimal startup latency and the highest achievable execution performance.

This is not a full-system emulator, virtual machine, wrapper around existing emulation software, or collection of third-party translation components.

The project must own its core technology.

Read the entire existing source tree, ENGINEERING_AUDIT.md, SPEC.md, RULES.md, and relevant architectural documentation before making structural decisions.

The requirements in this directive supersede earlier architectural proposals where they conflict.

## 2. Non-negotiable engineering requirements

### Rust-only implementation

All project implementation code must be written in Rust.

This applies to:

* CPU architecture support.
* Binary translation.
* Compiler infrastructure.
* Machine-code generation.
* Operating system integration.
* Runtime compatibility.
* Graphics translation.
* GUI.
* Development tools.
* Code generators.
* Test harnesses.
* Benchmark infrastructure.

Do not introduce C, C++, Python, JavaScript, or separately maintained assembly implementation files.

Generated guest and host machine code is naturally permitted.

Rust inline assembly may be used only where justified, reviewed, isolated, and required for architecture-specific transitions or primitives.

Existing non-Rust development scripts should gradually be replaced by Rust tools.

### Built from scratch

Do not introduce third-party implementations of the project's core functionality.

Explicitly prohibited as production components:

* QEMU or TCG.
* Unicorn.
* LLVM as the runtime translation backend.
* Cranelift.
* Dynasm.
* iced-x86.
* Capstone.
* Keystone.
* Existing emulator engines.
* Existing binary translation engines.
* Existing compiler backends.
* External Objective-C compatibility runtimes.
* Existing GUI frameworks.
* Existing graphics translation layers.
* Existing executable loaders.

Build these capabilities internally.

External engines may optionally be used as independent development-only correctness references. They must never become production dependencies or supply implementation code.

Rust's standard library, the standard Rust compiler toolchain, operating system APIs, and installed GPU drivers are permitted.

Implement required operating system and GPU API bindings directly in Rust.

Do not confuse invoking an operating system service with delegating the project's implementation to a third-party framework.

### Dependency policy

The long-term target is zero third-party production crates wherever technically practical.

The existing plist, serde, serde_json, and zip dependencies are transitional.

Do not add new production dependencies without explicit owner approval.

Replace existing dependencies incrementally with internally implemented, thoroughly tested Rust components.

Do not prioritize dependency removal above the actual translation engine.

## 3. Primary engineering priorities

In order:

1. Architectural correctness and trustworthy execution.
2. Maximum execution performance.
3. Clean, modular, extensible architecture.
4. Windows and Linux portability.
5. Low application startup latency.
6. Runtime compatibility expansion.
7. Professional native desktop user experience.

Correctness is a hard constraint. Within that constraint, performance is the dominant optimization objective.

No design may permanently sacrifice execution performance merely to simplify implementation.

However, avoid speculative complexity that cannot demonstrate a measurable benefit.

## 4. Repository architecture

Transition the repository incrementally into a Cargo workspace.

Target organization:

```
IPA-Simulator/
├── apps/
│   ├── launcher/
│   ├── runner/
│   └── cli/
├── crates/
│   ├── architecture/
│   ├── arm64/
│   ├── ir/
│   ├── translator/
│   ├── x86_64/
│   ├── memory/
│   ├── loader/
│   ├── runtime/
│   ├── darwin/
│   ├── objc/
│   ├── swift/
│   ├── frameworks/
│   ├── graphics/
│   ├── platform/
│   ├── ui/
│   ├── diagnostics/
│   └── reference/
├── tests/
├── benchmarks/
├── tools/
├── docs/
├── assets/
├── Cargo.toml
├── Cargo.lock
├── rust-toolchain.toml
└── README.md
```

This is a target architecture, not an instruction to create empty crates.

Create components when they have meaningful implementations and stable responsibility boundaries.

Prefer a cohesive crate with well-organized modules over unnecessary crate fragmentation.

Establish an explicit acyclic dependency graph.

Core architecture, instruction semantics, translation IR, and machine-code generation must not depend on GUI, Apple frameworks, or application-specific logic.

Operating system details must remain within platform-specific implementation boundaries.

Do not allow compatibility work to contaminate the binary translation engine.

Do not introduce global mutable state as a substitute for well-defined ownership.

Avoid circular dependencies, unnecessary traits, excessive abstraction, and virtual dispatch on performance-critical paths.

## 5. Source organization and code quality

The repository must remain understandable and maintainable as it grows.

Mandatory practices:

* One clearly defined responsibility per module.
* Descriptive file, module, type, and function names.
* Consistent Rust naming conventions.
* Explicit ownership boundaries.
* Small public interfaces.
* Private implementation details by default.
* Strongly typed guest addresses, host addresses, registers, and execution states.
* Structured error types.
* Explicit documentation of invariants.
* Carefully documented unsafe code.
* Consistent formatting.
* Minimal duplication.
* No silent fallback behavior.
* No application-specific logic inside generic engine components.

Typical handwritten source files should remain approximately 150–500 lines.

Complex cohesive modules may be larger.

Review and justify files approaching or exceeding 1,000 lines.

Do not enforce line counts mechanically or fragment cohesive algorithms solely to reduce file length.

Generated instruction tables and reference data are exempt but must be clearly separated from handwritten implementation code.

Split the existing oversized cpu.rs and loader.rs according to semantic responsibility, not arbitrary line ranges.

Keep migration changes reviewable and behavior-preserving.

Do not combine massive file reorganization, semantic changes, and performance optimization into one unverifiable change.

## 6. Translation architecture

Build a completely custom ARM64/ARM64e to x86-64 translation engine.

Required architecture:

```
Guest ARM64 machine code
        |
        v
Custom ARM64 Decoder
        |
        v
Canonical Instruction Semantics
        |
        v
Typed Translation IR
        |
        +---------------------+
        |                     |
        v                     v
Fast Baseline Compiler    Optimizing Compiler
        |                     |
        +----------+----------+
                   |
                   v
Custom Register Allocation
                   |
                   v
Custom x86-64 Instruction Selection
                   |
                   v
Custom Machine Code Encoder
                   |
                   v
Protected Executable Code Cache
                   |
                   v
Direct Native x86-64 Execution
```

The existing interpreter must be retained as a reference and diagnostic backend.

The interpreter must not remain the primary execution engine.

Never implement a fake JIT that emits calls into the interpreter for every guest instruction.

Cold unsupported code may use an explicitly controlled reference fallback during development, with instrumentation.

Production execution must clearly distinguish translated execution, supported runtime helpers, unsupported instructions, and diagnostic interpretation.

## 7. ARM64 frontend

Implement a structured, internally owned ARM64 decoder.

Requirements:

* Canonical decoded instruction representation.
* Explicit operand types.
* Register classes.
* Immediate decoding.
* Instruction validity constraints.
* ARM64 and ARM64e differentiation.
* System instruction classification.
* Instruction feature requirements.
* Integer, floating-point, SIMD, atomic, branch, and memory instruction families.
* Reusable architectural semantics.
* Generated decoding tables where beneficial.
* Rust-based generation tools.
* Independent correctness verification.

Use authoritative architecture specifications and properly licensed machine-readable reference data.

Do not copy third-party emulator implementations.

Avoid decoding raw instruction words repeatedly during native execution.

Do not implement a large linear chain of instruction-mask comparisons as the permanent translation frontend if a more efficient structured decoder proves superior.

Keep instruction identification separate from verified instruction semantics.

Support architectural exceptions and invalid encodings explicitly.

## 8. Intermediate representation

Design an internally owned typed IR optimized specifically for cross-architecture binary translation.

Requirements:

* Explicit integer and vector widths.
* Explicit guest register semantics.
* Explicit memory operations.
* Explicit control flow.
* Explicit architectural flags.
* Explicit exceptional behavior.
* Guest instruction provenance.
* Compact representation.
* Efficient allocation strategy.
* SSA or SSA-compatible representation for optimization.
* Precise side-effect tracking.
* Support for guest-state reconstruction at required exits.

Do not unnecessarily model features required by general-purpose compilers but irrelevant to binary translation.

The fast baseline compiler must not be forced to pay the full cost of optimizing compilation.

Evaluate a lightweight baseline lowering path and richer optimizing IR while preserving one canonical semantic model.

## 9. Custom x86-64 backend

Implement all x86-64 encoding internally in Rust.

Required components:

* Register model.
* Operand model.
* REX prefix generation.
* ModRM and SIB encoding.
* Immediate and displacement encoding.
* Relative branch encoding.
* Relocations.
* Label resolution.
* SSE instruction support.
* VEX encoding.
* AVX and AVX2 support.
* EVEX and AVX-512 support where useful.
* CPU capability detection.
* Calling convention support.
* Machine-code validation and disassembly tools.

Use a portable x86-64 baseline.

Generate specialized paths based on actual detected host capabilities.

Do not assume AVX2 or AVX-512 exists.

Check operating system extended-state support before using relevant vector instructions.

Do not automatically assume wider vector instructions are faster.

Benchmark specialized instruction choices on representative Intel and AMD CPUs.

## 10. Register allocation and residency

Register allocation is a first-class performance subsystem.

Implement and evaluate:

* Guest-register liveness.
* Host-register constraints.
* Linear-scan allocation.
* Spill-slot management.
* Register coalescing.
* Copy elimination.
* Register reuse.
* Hot guest-register residency.
* Cross-block register residency.
* Callout register preservation.
* Specialized allocation for hot regions.

Design an internal translated-code calling convention.

Do not force every translated block to follow the full host operating system ABI.

Use controlled entry and exit trampolines when crossing between Rust host code and translated code.

Synchronize only the guest architectural state required at actual execution boundaries.

Preserve precise architectural state at exceptions, callbacks, diagnostics, and deoptimization points.

Do not commit to a fixed universal register mapping without benchmark evidence.

## 11. Performance-critical optimizations

The execution engine must be designed to support:

* Direct block chaining.
* Fast direct branch linking.
* Indirect branch target caches.
* Guest return prediction.
* Lazy NZCV flag computation.
* Flag liveness analysis.
* Native instruction fusion.
* Semantic superinstructions.
* Host addressing-mode folding.
* Constant propagation.
* Dead-code elimination.
* Redundant move elimination.
* Common subexpression elimination where safe.
* Load/store optimization where aliasing and fault semantics permit.
* Cross-block optimization.
* Trace and region compilation.
* Profile-guided optimization.
* Hot/cold code separation.
* Instruction-cache-aware code layout.
* Native SIMD lowering.
* Fast runtime callouts.
* Import-target specialization.
* Background optimized compilation.

Use translation-time optimization to reduce execution-time overhead.

Do not introduce an interpreter dispatch operation into every translated instruction.

The steady-state hot path should avoid:

* Heap allocation.
* String manipulation.
* Symbol-name lookup.
* Global locks.
* Repeated instruction decoding.
* Unnecessary register materialization.
* Unnecessary bounds-check duplication.
* Unnecessary host helper calls.
* General hash-map lookups where direct indexed structures are suitable.
* Repeated guest-to-host transitions.

Never remove a correctness or isolation guarantee without a verified equivalent mechanism.

## 12. Adaptive compilation architecture

Implement a staged compilation model.

### Baseline JIT

Prioritize:

* Extremely low translation latency.
* Correct machine-code generation.
* Compact generated code.
* Minimal compilation allocations.
* Direct execution.

### Optimizing JIT

Prioritize:

* Hot-region compilation.
* Improved register allocation.
* Instruction combining.
* Cross-block optimization.
* Native SIMD.
* Reduced memory traffic.
* Reduced dispatcher transitions.

### Persistent AOT and profile cache

Support ahead-of-time or profile-guided translation of suitable code regions.

Cache translated code for future application launches.

The cache must account for:

* Guest binary identity.
* Guest image layout.
* Relocations.
* Translation engine version.
* IR and codegen version.
* Host CPU features.
* Relevant host ABI.
* Runtime helper ABI version.
* Configuration affecting correctness.
* Code invalidation and guest code changes.

Never persist raw process-specific pointers without relocation handling.

Never execute unvalidated cached machine code.

Do not introduce tiering solely because it is fashionable. Implement each tier only with a clear correctness model and measurable performance benefit.

## 13. Virtual memory architecture

Replace the flat guest Vec-based memory model incrementally.

Implement a sparse guest virtual address space.

Requirements:

* Reserved guest address regions.
* Demand commitment.
* Page-granular protection.
* Separate stack, heap, image, and trampoline mappings.
* Guest page-size semantics independent of host page size.
* Guard pages.
* Real allocation and deallocation.
* Guest address translation.
* Efficient direct memory access.
* Precise memory faults.
* Correct cross-page access behavior.
* Safe guest-to-host pointer conversion.
* Executable guest page tracking.
* Code invalidation.
* Self-modifying code handling.
* Thread-safe shared process memory.

Evaluate direct mapping, base-relative addressing, guarded memory regions, and software address translation.

Choose the fastest correct approach supported by both Windows and Linux.

Do not allow guest-controlled addresses to access arbitrary host process memory.

Handle address overflow, out-of-range addresses, and mapping failures explicitly.

Guest memory and generated executable host code must have separate protection and ownership policies.

## 14. Native executable memory

Implement platform-specific executable memory management internally.

Windows:

* VirtualAlloc.
* VirtualProtect.
* VirtualFree.
* FlushInstructionCache.
* Appropriate exception handling.
* Windows x64 ABI compliance.

Linux:

* mmap.
* mprotect.
* munmap.
* Appropriate fault and signal handling.
* System V AMD64 ABI compliance.

Required:

* Strict W^X policy.
* Safe code publication.
* Instruction-cache synchronization.
* Validated executable entry points.
* Safe block replacement.
* Thread-safe code invalidation.
* Controlled reclamation of executable regions.
* Accurate guest PC reconstruction for faults.

Avoid changing page permissions for every individual translated block if safe batched code publication performs better.

Do not leave generated code permanently writable and executable.

Keep all executable-memory unsafe operations isolated and reviewed.

## 15. Cross-platform architecture

Windows x86-64 and Linux x86-64 are both first-class targets.

Do not treat Linux merely as a compilation-check environment.

The same repository must build, test, benchmark, and run supported applications on both platforms.

Implement a thin internal platform abstraction for:

* Virtual memory.
* Executable memory.
* Threading primitives.
* Time.
* Entropy.
* Filesystem.
* Networking.
* Dynamic system-library access.
* Fault handling.
* Native windows.
* Input.
* Graphics surfaces.
* Process management.
* Inter-process communication.

Shared engine components must be platform-independent where practical.

Platform-specific code must be isolated using Rust target configuration.

Keep platform abstraction overhead out of translated-code hot paths.

Validate native execution separately on each operating system.

Cross-compilation is not equivalent to native runtime validation.

Use a pinned Rust toolchain and reproducible Cargo commands.

Avoid absolute paths, platform-dependent repository assumptions, and required external scripting languages.

## 16. Guest threading and architectural state

Separate:

* Guest process state.
* Guest thread state.
* Shared guest memory.
* Architectural CPU state.
* Runtime execution context.
* Host scheduling state.

Design the interfaces for concurrency from the beginning, even while the initial translator is single-threaded.

Implement real semantics incrementally for:

* Guest thread creation.
* Guest TLS.
* pthreads.
* Mutexes and condition variables.
* GCD queues.
* Atomic operations.
* Exclusive monitors.
* ARM acquire/release behavior.
* Memory barriers.
* Guest thread lifecycle.
* Callback reentrancy.

Do not fabricate successful synchronization operations.

Do not add unnecessary fences to every memory operation.

Derive ARM-to-x86 memory-ordering mappings from architecture specifications and verify them with litmus tests.

Handle floating-point control state and architectural status registers explicitly.

Treat ARM64e pointer authentication as a documented compatibility and correctness problem, not as a universally safe no-op.

## 17. Loader and application lifecycle

Preserve and improve the existing Mach-O and dyld implementation.

Separate:

* IPA archive handling.
* Plist parsing.
* Mach-O parsing.
* Segment mapping.
* Relocations.
* Chained fixups.
* Legacy binds and rebases.
* Export resolution.
* Embedded framework resolution.
* Initialization order.
* Symbol tables.
* Import trampolines.
* Runtime bootstrap.
* Application launch.

Resolve internal guest symbols to actual guest targets where applicable.

Materialize bind slots correctly instead of performing symbol-map searches on every guest pointer load.

Reduce unnecessary binary copies.

Support bounded archive extraction.

Use lazy loading where appropriate.

Reject unsupported encrypted binaries clearly.

Do not attempt to bypass encryption or platform access controls.

Initially support authorized plaintext and research IPA files.

## 18. iOS compatibility architecture

Preserve verified existing compatibility work.

Do not discard implemented functionality merely because the execution engine is being redesigned.

Separate compatibility subsystems by ownership:

* Darwin kernel-facing ABI.
* libc and libSystem.
* Objective-C runtime.
* Swift runtime.
* CoreFoundation.
* Foundation.
* UIKit.
* CoreGraphics.
* CoreAnimation.
* Metal.
* Audio.
* Networking.
* Filesystem.
* Other frameworks as required.

Implement general semantic mechanisms rather than endless application-specific patches.

For Objective-C, build real class and method metadata handling, selector registration, IMP dispatch, inheritance, runtime caching, and object lifetime behavior.

For Swift, implement metadata and runtime behavior based on verified ABI requirements.

Use structured import registries with stable numeric identifiers.

Do not perform symbol-name matching on every hot import call.

Separate diagnostic placeholder behavior from production behavior.

Unsupported production behavior must fail explicitly and provide actionable diagnostics.

Never count a placeholder returning zero as an implemented API.

Never claim compatibility based solely on execution depth.

## 19. Graphics architecture

Create an internally implemented Rust graphics subsystem.

Prefer a shared Vulkan-oriented backend architecture for Windows and Linux, subject to correctness and performance evaluation.

Write required Vulkan bindings internally in Rust.

Do not introduce existing graphics translation engines.

Design for:

* GPU resource management.
* Command recording.
* Render passes.
* Resource synchronization.
* Pipeline caching.
* Texture management.
* Shader translation.
* Presentation.
* Frame pacing.
* Efficient CPU-GPU communication.
* Layer composition.
* Zero-copy paths where possible.

Distinguish Metal source code from precompiled Metal shader libraries and their intermediate representations.

Do not assume all IPA files contain MSL source.

Avoid designing the graphics architecture exclusively around one application's observed calls.

The CPU rasterizer may remain a reference and bootstrap renderer.

Do not make full-frame CPU rasterization the permanent performance architecture.

## 20. Native GUI and user experience

Build an internally owned Rust GUI system.

No external GUI frameworks.

The launcher must:

* Start quickly.
* Open IPA files through a file picker.
* Support drag and drop.
* Display application metadata.
* Maintain a local application library.
* Launch applications.
* Display clear errors.
* Provide configuration.
* Expose optional performance metrics.
* Expose diagnostics without overwhelming ordinary users.

The guest application must appear inside its own desktop window.

Implement the launcher and guest runner as separate processes.

A guest crash must not terminate the launcher.

Use restricted worker-process privileges and platform-appropriate isolation.

Process separation alone must not be described as a complete security sandbox.

The launcher should remain responsive during loading and translation.

For Linux, define a direct Rust windowing strategy using supported display protocols, such as Wayland, with an explicit X11 compatibility plan.

For Windows, use internally declared native Win32 bindings.

Keep GUI event handling separate from CPU execution and compilation.

Reuse shared rendering and layout components across operating systems.

Build the initial GUI as a functional vertical slice before expanding its visual complexity.

## 21. Testing philosophy

Correctness must be demonstrated rather than assumed.

Create:

* Instruction-level tests.
* Encoder tests.
* Decoder tests.
* Register allocation tests.
* IR semantic tests.
* Native execution tests.
* ABI tests.
* Memory protection tests.
* Fault reconstruction tests.
* Floating-point tests.
* SIMD tests.
* Atomic and memory-model tests.
* Multi-threaded tests.
* Runtime compatibility tests.
* Real application integration tests.
* Regression tests.
* Deterministic randomized tests.
* Parser robustness and malformed-input tests.

Keep the existing interpreter as one reference implementation.

Do not treat interpreter agreement as proof of architectural correctness.

Use independent reference implementations or hardware observations where practical during development.

Do not weaken tests to make a failing implementation appear correct.

Keep the existing valid specification cases.

Replace Python-based development tooling incrementally with Rust tooling.

## 22. Performance engineering

Build an internally implemented Rust benchmark harness.

No external benchmarking framework is required.

Benchmark:

* Native x86-64 reference workloads.
* Interpreted execution.
* Baseline translated execution.
* Optimized translated execution.
* Cold translation latency.
* Warm execution.
* Branch-heavy workloads.
* Memory-heavy workloads.
* Integer arithmetic.
* Floating-point arithmetic.
* SIMD.
* Function calls.
* Runtime imports.
* Multi-threaded workloads.
* IPA loading.
* Code-cache loading.
* Time to first application frame.
* Frame pacing.
* Memory consumption.
* Generated code size.

Record:

* Host CPU model.
* CPU features.
* Operating system.
* Build configuration.
* Workload identity.
* Repeated-run statistics.
* Median and tail latency where relevant.
* Architectural output equality.
* Translation cost.
* Execution cost.
* Cache behavior.

Never mix trace formatting costs into CPU translation performance measurements unless explicitly measuring diagnostics.

Do not use instruction counts alone as a native-performance comparison.

Compare equivalent completed work and verified outputs.

Report synthetic benchmarks separately from real-application benchmarks.

Performance improvements must be measured.

Investigate regressions.

Do not claim near-native performance without supporting measurements.

## 23. Diagnostics and safety

Immediately contain the existing unbounded import-dispatch loop.

Implement:

* Bounded event storage.
* Configurable execution budgets.
* Zero-progress detection.
* Bounded diagnostic output.
* Structured errors.
* Reproducible crash reports.
* Guest PC and LR diagnostics.
* Targeted memory watchpoints.
* Native fault information.
* Translation provenance.

Identify the root cause of the saved-x30 corruption or self-return dispatch behavior.

Do not skip instructions, fabricate returns, or alter the guest PC merely to move execution forward.

Keep diagnostics optional and low-overhead in normal execution.

Do not allow diagnostic infrastructure to dominate production performance.

## 24. Documentation and architectural governance

Maintain:

```
docs/
├── architecture/
│   ├── overview.md
│   ├── dependency-graph.md
│   ├── translation.md
│   ├── ir.md
│   ├── codegen.md
│   ├── registers.md
│   ├── memory.md
│   ├── runtime.md
│   ├── platform.md
│   ├── graphics.md
│   └── gui.md
├── decisions/
├── specifications/
├── performance/
├── compatibility/
└── roadmap/
```

Create architectural decision records for consequential decisions.

Each decision should document:

* Problem.
* Constraints.
* Alternatives.
* Selected design.
* Rationale.
* Correctness implications.
* Performance implications.
* Risks.
* Validation method.
* Conditions that would justify revisiting the decision.

Maintain explicit distinctions between implemented, verified, experimental, planned, and unsupported functionality.

Avoid stale architecture documents that contradict the actual code.

## 25. Execution roadmap

Do not attempt to implement the entire target architecture in one uncontrolled change.

Use independently testable milestones.

### Milestone 0 — Baseline and containment

* Verify the current repository.
* Preserve existing capabilities.
* Contain runaway allocation.
* Investigate the existing dispatch defect.
* Establish reproducible Windows and Linux builds.
* Create baseline benchmarks.
* Establish a documented compatibility baseline.

### Milestone 1 — Architectural foundation

* Introduce the initial workspace structure.
* Separate oversized CPU and loader modules.
* Separate architecture state, process state, and platform services.
* Define stable execution boundaries.
* Preserve existing verified tests.

### Milestone 2 — Genuine native translation

* Implement the internal ARM64 decoded representation.
* Implement the initial IR.
* Implement the custom x86-64 encoder.
* Implement executable-memory management.
* Translate actual ARM64 machine-code sequences into x86-64.
* Execute the generated machine code directly.
* Verify architectural results.
* Disassemble and benchmark the generated code.

### Milestone 3 — Fast execution engine

* Basic-block compilation.
* Translation cache.
* Direct block chaining.
* Register allocation.
* Register residency.
* Lazy flags.
* Fast guest memory.
* Runtime callouts.
* Native SIMD.

### Milestone 4 — End-to-end IPA execution

* Integrate translated execution with the existing loader.
* Integrate implemented runtime imports.
* Implement callback transitions.
* Correct memory and thread behavior.
* Run a small valid graphical IPA through the native translation engine.
* Create a functional native launcher.
* Open the guest application in its own window.

### Milestone 5 — Adaptive performance

* Optimizing compiler.
* Hot-region compilation.
* Cross-block optimization.
* Persistent translated-code cache.
* Profile-guided AOT.
* Host CPU specialization.
* Application startup optimization.

### Milestone 6 — Compatibility and graphics expansion

* Improve general runtime semantics.
* Expand application coverage.
* Implement GPU rendering.
* Improve compatibility with Stremio.
* Expand to additional real-world applications.

Milestones are acceptance gates rather than arbitrary development deadlines.

Do not postpone meaningful native translation until every runtime subsystem has been completed.

## 26. Immediate assignment

Begin the architectural transition now.

For the current implementation cycle:

1. Inspect and verify the actual current repository state.
2. Establish the dependency graph and architectural boundaries.
3. Create the master architecture documentation.
4. Preserve and record current verified compatibility.
5. Contain the existing runaway dispatch defect.
6. Establish reproducible cross-platform builds.
7. Begin a behavior-preserving decomposition of oversized modules.
8. Establish the native execution contract.
9. Implement a small but genuine custom ARM64-to-x86-64 translation vertical slice.
10. Execute the generated x86-64 machine code.
11. Verify the output and report actual benchmark measurements.

Do not spend the entire cycle producing documentation, empty crates, interfaces, or future plans.

At least one meaningful native execution result is mandatory unless a concrete environmental blocker makes it impossible.

Do not start a wholesale rewrite.

Preserve working assets and migrate them behind cleaner interfaces.

Commit changes in logical, independently reviewable stages.

## 27. Final deliverables for this implementation cycle

Provide:

* Updated source code.
* Architecture documentation.
* Dependency graph.
* Repository structure.
* Architectural decision records.
* Regression tests.
* Native translation tests.
* Benchmark harness.
* Actual benchmark results.
* Exact build and test commands.
* Generated machine-code bytes.
* Machine-code disassembly.
* Verified native execution results.
* Windows and Linux verification status.
* Existing compatibility preservation report.
* Known limitations.
* Unresolved defects.
* Next prioritized engineering milestone.

Save the implementation report as:

docs/IMPLEMENTATION_REPORT.md

Save performance results under:

docs/performance/

Be explicit about what has actually been implemented and executed.

Do not use inflated compatibility percentages, fictional benchmarks, or speculative claims of native-class performance.

The project owner values exceptional speed, complete ownership of the implementation, clean Rust architecture, portability, and long-term engineering quality.

Every implementation decision must respect these goals.

Build the engine. Do not merely describe it.

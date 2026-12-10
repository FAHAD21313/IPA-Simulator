use serde::Serialize;

use crate::cpu::{FirstExternal, TraceStop};
use crate::error::hex_addr;
use crate::macho::MachO;
use crate::package::Package;

#[derive(Serialize)]
struct EmbeddedJson {
    name: String,
    size: u64,
}

#[derive(Serialize)]
struct InspectJson {
    bundle_id: String,
    executable: String,
    version: String,
    build: String,
    minimum_os: String,
    arch: String,
    entry_point: String,
    crypt_id: u32,
    linked_libraries: Vec<String>,
    embedded_frameworks: Vec<EmbeddedJson>,
}

#[derive(Serialize)]
struct RegistersJson {
    x0: String,
    x1: String,
    x2: String,
    x3: String,
    x4: String,
    x5: String,
    x6: String,
    x7: String,
}

#[derive(Serialize)]
struct RunJson {
    kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    symbol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    library: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stub: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    immediate: Option<String>,
    pc: String,
    instructions_executed: u64,
    registers: RegistersJson,
    sp: String,
    lr: String,
}

fn registers_json(regs: &[u64; 8]) -> RegistersJson {
    RegistersJson {
        x0: hex_addr(regs[0]),
        x1: hex_addr(regs[1]),
        x2: hex_addr(regs[2]),
        x3: hex_addr(regs[3]),
        x4: hex_addr(regs[4]),
        x5: hex_addr(regs[5]),
        x6: hex_addr(regs[6]),
        x7: hex_addr(regs[7]),
    }
}

pub fn inspect_text(pkg: &Package, macho: &MachO) -> String {
    let mut out = String::new();
    out.push_str(&format!("bundle: {}\n", pkg.bundle_id));
    out.push_str(&format!("executable: {}\n", pkg.executable));
    out.push_str(&format!("version: {} ({})\n", pkg.version, pkg.build));
    out.push_str(&format!("minimum_os: {}\n", pkg.minimum_os));
    out.push_str("arch: arm64\n");
    out.push_str(&format!("entry_point: {}\n", hex_addr(macho.entry_point())));
    out.push_str(&format!("crypt_id: {}\n", macho.cryptid));
    out.push_str("linked_libraries:\n");
    for lib in &macho.linked_libraries {
        out.push_str(&format!("  {lib}\n"));
    }
    if pkg.embedded_frameworks.is_empty() {
        out.push_str("embedded_frameworks: (none)\n");
    } else {
        out.push_str("embedded_frameworks:\n");
        for fw in &pkg.embedded_frameworks {
            out.push_str(&format!("  {}\n", fw.name));
        }
    }
    out
}

pub fn inspect_json(pkg: &Package, macho: &MachO) -> String {
    let obj = InspectJson {
        bundle_id: pkg.bundle_id.clone(),
        executable: pkg.executable.clone(),
        version: pkg.version.clone(),
        build: pkg.build.clone(),
        minimum_os: pkg.minimum_os.clone(),
        arch: "arm64".to_string(),
        entry_point: hex_addr(macho.entry_point()),
        crypt_id: macho.cryptid,
        linked_libraries: macho.linked_libraries.clone(),
        embedded_frameworks: pkg
            .embedded_frameworks
            .iter()
            .map(|fw| EmbeddedJson {
                name: fw.name.clone(),
                size: fw.size,
            })
            .collect(),
    };
    let mut s = serde_json::to_string_pretty(&obj).unwrap_or_default();
    s.push('\n');
    s
}

pub fn run_text(first: &FirstExternal) -> String {
    let mut out = String::from("first_external_call:\n");
    match first {
        FirstExternal::Stub {
            symbol,
            library,
            return_policy: _,
            stub,
            pc,
            instructions_executed,
            regs,
            sp,
            lr,
        } => {
            out.push_str("  kind: stub-import\n");
            out.push_str(&format!("  symbol: {symbol}\n"));
            out.push_str(&format!("  library: {library}\n"));
            out.push_str(&format!("  stub: {}\n", hex_addr(*stub)));
            out.push_str(&format!("  pc: {}\n", hex_addr(*pc)));
            out.push_str(&format!(
                "  instructions_executed: {instructions_executed}\n"
            ));
            for (i, v) in regs.iter().enumerate() {
                out.push_str(&format!("  x{i}: {}\n", hex_addr(*v)));
            }
            out.push_str(&format!("  sp: {}\n", hex_addr(*sp)));
            out.push_str(&format!("  lr: {}\n", hex_addr(*lr)));
        }
        FirstExternal::Svc {
            immediate,
            pc,
            instructions_executed,
            regs,
            sp,
            lr,
        } => {
            out.push_str("  kind: svc\n");
            out.push_str(&format!("  immediate: {}\n", hex_addr(*immediate)));
            out.push_str(&format!("  pc: {}\n", hex_addr(*pc)));
            out.push_str(&format!(
                "  instructions_executed: {instructions_executed}\n"
            ));
            for (i, v) in regs.iter().enumerate() {
                out.push_str(&format!("  x{i}: {}\n", hex_addr(*v)));
            }
            out.push_str(&format!("  sp: {}\n", hex_addr(*sp)));
            out.push_str(&format!("  lr: {}\n", hex_addr(*lr)));
        }
    }
    out
}

pub fn run_json(first: &FirstExternal) -> String {
    let obj = match first {
        FirstExternal::Stub {
            symbol,
            library,
            return_policy: _,
            stub,
            pc,
            instructions_executed,
            regs,
            sp,
            lr,
        } => RunJson {
            kind: "stub-import".to_string(),
            symbol: Some(symbol.clone()),
            library: Some(library.clone()),
            stub: Some(hex_addr(*stub)),
            immediate: None,
            pc: hex_addr(*pc),
            instructions_executed: *instructions_executed,
            registers: registers_json(regs),
            sp: hex_addr(*sp),
            lr: hex_addr(*lr),
        },
        FirstExternal::Svc {
            immediate,
            pc,
            instructions_executed,
            regs,
            sp,
            lr,
        } => RunJson {
            kind: "svc".to_string(),
            symbol: None,
            library: None,
            stub: None,
            immediate: Some(hex_addr(*immediate)),
            pc: hex_addr(*pc),
            instructions_executed: *instructions_executed,
            registers: registers_json(regs),
            sp: hex_addr(*sp),
            lr: hex_addr(*lr),
        },
    };
    let mut s = serde_json::to_string_pretty(&obj).unwrap_or_default();
    s.push('\n');
    s
}

#[derive(Serialize)]
struct TraceCallJson {
    index: u64,
    kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    symbol: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    library: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    return_policy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stub: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    immediate: Option<String>,
    pc: String,
    registers: RegistersJson,
    sp: String,
    lr: String,
}

#[derive(Serialize)]
struct TraceJson {
    calls: Vec<TraceCallJson>,
    stop_reason: String,
    instructions_executed: u64,
}

fn trace_regs_text(regs: &[u64; 8], sp: u64, lr: u64, out: &mut String) {
    for (i, v) in regs.iter().enumerate() {
        out.push_str(&format!("     x{i}: {}\n", hex_addr(*v)));
    }
    out.push_str(&format!("     sp: {}\n", hex_addr(sp)));
    out.push_str(&format!("     lr: {}\n", hex_addr(lr)));
}

pub fn trace_text(events: &[FirstExternal], stop: TraceStop, executed: u64) -> String {
    let mut out = String::from("trace:\n");
    for (i, event) in events.iter().enumerate() {
        let idx = i as u64 + 1;
        match event {
            FirstExternal::Stub {
                symbol,
                library,
                return_policy,
                stub,
                pc,
                regs,
                sp,
                lr,
                ..
            } => {
                out.push_str(&format!("  {idx}. stub-import {symbol} ({library})\n"));
                out.push_str(&format!("     return_policy: {}\n", return_policy.as_str()));
                out.push_str(&format!("     stub: {}\n", hex_addr(*stub)));
                out.push_str(&format!("     pc: {}\n", hex_addr(*pc)));
                trace_regs_text(regs, *sp, *lr, &mut out);
            }
            FirstExternal::Svc {
                immediate,
                pc,
                regs,
                sp,
                lr,
                ..
            } => {
                out.push_str(&format!("  {idx}. svc {}\n", hex_addr(*immediate)));
                out.push_str(&format!("     pc: {}\n", hex_addr(*pc)));
                trace_regs_text(regs, *sp, *lr, &mut out);
            }
        }
    }
    out.push_str(&format!("stop_reason: {}\n", stop.as_str()));
    out.push_str(&format!("calls: {}\n", events.len()));
    out.push_str(&format!("instructions_executed: {executed}\n"));
    out
}

pub fn trace_json(events: &[FirstExternal], stop: TraceStop, executed: u64) -> String {
    let calls: Vec<TraceCallJson> = events
        .iter()
        .enumerate()
        .map(|(i, event)| {
            let index = i as u64 + 1;
            match event {
                FirstExternal::Stub {
                    symbol,
                    library,
                    return_policy,
                    stub,
                    pc,
                    regs,
                    sp,
                    lr,
                    ..
                } => TraceCallJson {
                    index,
                    kind: "stub-import".to_string(),
                    symbol: Some(symbol.clone()),
                    library: Some(library.clone()),
                    return_policy: Some(return_policy.as_str().to_string()),
                    stub: Some(hex_addr(*stub)),
                    immediate: None,
                    pc: hex_addr(*pc),
                    registers: registers_json(regs),
                    sp: hex_addr(*sp),
                    lr: hex_addr(*lr),
                },
                FirstExternal::Svc {
                    immediate,
                    pc,
                    regs,
                    sp,
                    lr,
                    ..
                } => TraceCallJson {
                    index,
                    kind: "svc".to_string(),
                    symbol: None,
                    library: None,
                    return_policy: None,
                    stub: None,
                    immediate: Some(hex_addr(*immediate)),
                    pc: hex_addr(*pc),
                    registers: registers_json(regs),
                    sp: hex_addr(*sp),
                    lr: hex_addr(*lr),
                },
            }
        })
        .collect();
    let obj = TraceJson {
        calls,
        stop_reason: stop.as_str().to_string(),
        instructions_executed: executed,
    };
    let mut s = serde_json::to_string_pretty(&obj).unwrap_or_default();
    s.push('\n');
    s
}

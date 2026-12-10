//! Trace records and import return policies (extracted from cpu.rs).

use crate::error::AppError;

#[derive(Debug)]
pub enum FirstExternal {
    Stub {
        symbol: String,
        library: String,
        return_policy: ReturnPolicy,
        stub: u64,
        pc: u64,
        instructions_executed: u64,
        regs: [u64; 8],
        sp: u64,
        lr: u64,
    },
    Svc {
        immediate: u64,
        pc: u64,
        instructions_executed: u64,
        regs: [u64; 8],
        sp: u64,
        lr: u64,
    },
}

/// Symbols whose trace-mode return value is their first argument unchanged
/// (the retain/autorelease family). Everything else returns 0 in trace mode.
const IDENTITY_RETURN_SYMBOLS: [&str; 8] = [
    "_objc_retain",
    "_objc_retainAutorelease",
    "_objc_retainAutoreleaseReturnValue",
    "_objc_retainAutoreleasedReturnValue",
    "_objc_autorelease",
    "_swift_retain",
    "_swift_retain_n",
    "_swift_bridgeObjectRetain",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReturnPolicy {
    Zero,
    Identity,
    NeverReturn,
    HostWindow,
    Implemented,
}

impl ReturnPolicy {
    pub fn as_str(&self) -> &'static str {
        match self {
            ReturnPolicy::Zero => "zero",
            ReturnPolicy::Identity => "identity",
            ReturnPolicy::NeverReturn => "never-return",
            ReturnPolicy::HostWindow => "host-window",
            ReturnPolicy::Implemented => "implemented",
        }
    }
}

pub const COMMANDLINE_UNSAFE_ARGV: &str = "_$ss11CommandLineO10unsafeArgvSpySpys4Int8VGSgGvgZ";
pub const COMMANDLINE_ARGC: &str = "_$ss11CommandLineO4argcs5Int32VvgZ";

pub const BRIDGE_FROM_OBJECTIVE_C: &str =
    "_$sSS10FoundationE36_unconditionallyBridgeFromObjectiveCySSSo8NSStringCSgFZ";

pub const BRIDGE_TO_OBJECTIVE_C: &str = "_$sSS10FoundationE19_bridgeToObjectiveCSo8NSStringCyF";

const IMPLEMENTED_SYMBOLS: [&str; 171] = [
    "_objc_opt_self",
    COMMANDLINE_UNSAFE_ARGV,
    COMMANDLINE_ARGC,
    "_swift_getObjCClassFromMetadata",
    "_NSStringFromClass",
    BRIDGE_FROM_OBJECTIVE_C,
    "_objc_msgSend",
    "_objc_msgSendSuper2",
    "_objc_msgSendSuper",
    "_dispatch_once_f",
    "__availability_version_check",
    "_swift_getTypeByMangledNameInContext",
    "_swift_getTypeByMangledName",
    "_swift_getObjCClassMetadata",
    "_swift_getWitnessTable",
    "_swift_allocObject",
    "_swift_initStaticObject",
    BRIDGE_TO_OBJECTIVE_C,
    "_$s10Foundation6LocaleV18preferredLanguagesSaySSGvgZ",
    "__tlv_bootstrap",
    "_malloc",
    "_calloc",
    "_realloc",
    "_free",
    "_CCRandomGenerateBytes",
    "_write",
    "_CFRunLoopGetMain",
    "_CFRunLoopGetCurrent",
    "_CFRunLoopAddSource",
    "_CFRunLoopAddTimer",
    "_CFRunLoopRemoveSource",
    "_CFRunLoopStop",
    "_CFRunLoopWakeUp",
    "_CFRunLoopRunInMode",
    "_CFRunLoopRun",
    "_$sSS18_fromUTF8RepairingySS6result_Sb11repairsMadetSRys5UInt8VGFZ",
    "_CGColorCreateDeviceRGB",
    "_CGColorCreateGenericRGB",
    "_CGColorCreateSRGB",
    "_CGColorGetComponents",
    "_CGColorGetRed",
    "_CGColorGetGreen",
    "_CGColorGetBlue",
    "_CGColorGetAlpha",
    "_CATransactionBegin",
    "_CATransactionCommit",
    "_CATransactionFlush",
    "_CFDataCreate",
    "_CFDataGetLength",
    "_CFDataGetBytePtr",
    "_CFStringCreateWithCString",
    "_CFStringGetLength",
    "_CGDataProviderCreateWithData",
    "_CGDataProviderCreateWithCFData",
    "_CGDataProviderCopyData",
    "_CGImageCreate",
    "_CGImageCreateWithImageInRect",
    "_CGImageGetWidth",
    "_CGImageGetHeight",
    "_CGImageGetBitsPerComponent",
    "_CGImageGetBitsPerPixel",
    "_CGImageGetBytesPerRow",
    "_CGBitmapContextCreate",
    "_CGBitmapContextCreateImage",
    "_CGContextSetFillColorWithColor",
    "_CGContextSetRGBFillColor",
    "_CGContextFillRect",
    "_CGContextClearRect",
    "_CGContextDrawImage",
    "_CGContextSaveGState",
    "_CGContextRestoreGState",
    "_CGContextTranslateCTM",
    "_CGContextScaleCTM",
    "_CGContextRotateCTM",
    "_CGContextConcatCTM",
    "_CTFontCreateWithName",
    "_CFAttributedStringCreate",
    "_CTLineCreateWithAttributedString",
    "_CTLineDraw",
    "_CFRelease",
    "_CACurrentMediaTime",
    "_CGAffineTransformMakeTranslation",
    "_CGAffineTransformMakeScale",
    "_CGAffineTransformMakeRotation",
    "_CGAffineTransformConcat",
    "_CFRunLoopTimerCreate",
    "_CADisplayLinkCreateWithTarget",
    "_dispatch_queue_create",
    "_dispatch_get_main_queue",
    "_dispatch_get_global_queue",
    "_dispatch_async",
    "_dispatch_sync",
    "_dispatch_async_f",
    "_dispatch_sync_f",
    "_dispatch_after",
    "_dispatch_time",
    "_dispatch_release",
    "_$sScMMa",
    "_$sScM6sharedScMvgZ",
    "_$sScA15unownedExecutorScevgTj",
    "_swift_task_isCurrentExecutor",
    "_swift_task_reportUnexpectedExecutor",
    "__Znwm",
    "__Znam",
    "__ZNSt3__112__next_primeEm",
    "__ZnwmRKSt9nothrow_t",
    "__ZdlPv",
    "__ZdaPv",
    "__cxa_atexit",
    "__cxa_finalize",
    "_CFDictionaryCreateMutable",
    "_CFDictionarySetValue",
    "_sysctlbyname",
    "_$sSa28_allocateBufferUninitialized15minimumCapacitys06_ArrayB0VyxGSi_tFZ",
    "_memcpy",
    "_memcmp",
    "_memmove",
    "_memset",
    "_strlen",
    "_strcmp",
    "_strncmp",
    "_bzero",
    "___memcpy_chk",
    "_cos",
    "_sin",
    "_cosf",
    "_sinf",
    "_sscanf",
    "_mach_timebase_info",
    "_pthread_mutex_init",
    "_pthread_mutex_lock",
    "_pthread_mutex_unlock",
    "_pthread_mutex_trylock",
    "_pthread_mutex_destroy",
    "_pthread_mutexattr_init",
    "_pthread_mutexattr_settype",
    "_pthread_mutexattr_destroy",
    "_pthread_cond_init",
    "_pthread_cond_destroy",
    "_pthread_cond_signal",
    "_pthread_cond_broadcast",
    "_pthread_cond_wait",
    "_memchr",
    "_strchr",
    "_strrchr",
    "_strdup",
    "_strcpy",
    "_strncpy",
    "_strcat",
    "_getpid",
    "_getpagesize",
    "_toupper",
    "_tolower",
    "___toupper",
    "___tolower",
    "_dladdr",
    "_backtrace",
    "_printf",
    "_fprintf",
    "_sprintf",
    "_snprintf",
    "_fflush",
    "_puts",
    "_fputs",
    "_putchar",
    "_fwrite",
    "_pthread_getspecific",
    "__ZNSt3__119__shared_weak_count16__release_sharedEv",
    "__ZNSt3__119__shared_weak_count14__release_weakEv",
    "__ZNSt3__119__shared_weak_count12__add_sharedEv",
    "__ZNSt3__119__shared_weak_count10__add_weakEv",
];

pub fn return_policy_for(symbol: &str) -> ReturnPolicy {
    if IMPLEMENTED_SYMBOLS.contains(&symbol)
        || crate::loader::cpp_string_symbol_known(symbol)
        || crate::loader::is_iostream_ctor_dtor(symbol)
    {
        ReturnPolicy::Implemented
    } else if symbol == "_exit" {
        ReturnPolicy::NeverReturn
    } else if IDENTITY_RETURN_SYMBOLS.contains(&symbol) {
        ReturnPolicy::Identity
    } else {
        ReturnPolicy::Zero
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TraceStop {
    MaxCalls,
    Svc,
    Exit,
    UnsupportedInstruction,
    MemoryFault,
    InstructionLimit,
    HostWindowFailed,
    DispatchLoop,
}

impl TraceStop {
    pub fn as_str(&self) -> &'static str {
        match self {
            TraceStop::MaxCalls => "max-calls",
            TraceStop::Svc => "svc",
            TraceStop::Exit => "exit",
            TraceStop::UnsupportedInstruction => "unsupported-instruction",
            TraceStop::MemoryFault => "memory-fault",
            TraceStop::InstructionLimit => "instruction-limit",
            TraceStop::HostWindowFailed => "host-window-failed",
            TraceStop::DispatchLoop => "dispatch-loop",
        }
    }
}

#[derive(Debug)]
pub struct TraceOutcome {
    pub events: Vec<FirstExternal>,
    pub stop_reason: TraceStop,
    pub instructions_executed: u64,
    pub error: Option<AppError>,
    /// Host exit code when the guest called `_exit` (stop_reason `Exit`).
    pub exit_code: Option<i32>,
}

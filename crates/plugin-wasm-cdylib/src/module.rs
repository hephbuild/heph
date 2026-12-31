//! A WebAssembly module whose exports are plugin functions.
//!
//! This is a proof of concept. It may change or be removed.
//!
//! Version 1 of the convention requires this of a module:
//! - It imports nothing, so its functions are pure.
//! - It exports `memory`, `alloc(len: i32) -> i32` and `describe() -> i64`. An `i64` is
//!   `ptr << 32 | len`, and points to UTF-8 JSON in the module's memory.
//! - `describe` returns
//!   `{"greet": {"doc": "…", "params": {"name": "string"}, "returns": "string"}}`.
//!   The types are `string`, `int`, `bool` and `any`. Every parameter is required.
//! - It exports each function that `describe` lists, as `(ptr: i32, len: i32) -> i64`. The arguments
//!   are a JSON object without spaces, sorted by name, in memory from `alloc`. The answer is one
//!   JSON value.
//!
//! `plugins/hello_wasm/hello.wat` is an example.

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use wasmi::errors::{ErrorKind, InstantiationError, MemoryError, TableError};
use wasmi::{
    CompilationMode, Config, EnforcedLimits, Engine, ExternType, Instance, Store,
    StoreLimitsBuilder, TrapCode, ValType,
};

/// The version of the convention in the module docs. A guest names it in `requires`.
pub const VERSION: u64 = 1;

/// The steps that one call may take, in millions.
const MILLION_STEPS: u64 = 50;
/// The memory that one call may have, in MiB.
const MEMORY_MIB: usize = 64;
/// The tables that one call may have, and the elements in each.
const TABLES: usize = 10;
const TABLE_ELEMENTS: usize = 100_000;
/// The longest answer, in MiB. It is limited because heph holds the whole answer in memory.
const ANSWER_MIB: usize = 1;

/// The type of a parameter or an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Type {
    String,
    Int,
    Bool,
    Any,
}

impl Type {
    fn name(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Int => "int",
            Self::Bool => "bool",
            Self::Any => "any",
        }
    }

    fn check(self, value: &Value) -> Result<()> {
        let is = match value {
            Value::String(_) => "string",
            Value::Bool(_) => "bool",
            Value::Number(n) if n.is_i64() => "int",
            Value::Number(_) => "a number that is no 64-bit int",
            Value::Null => "null",
            Value::Array(_) => "a list",
            Value::Object(_) => "an object",
        };
        let declared = self.name();
        ensure!(
            self == Self::Any || is == declared,
            "declared {declared}, is {is}"
        );
        Ok(())
    }
}

/// What `describe` says about a function.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Function {
    #[serde(default)]
    pub doc: String,
    pub params: BTreeMap<String, Type>,
    pub returns: Type,
}

/// A compiled module. Its functions can be called from any thread.
#[derive(Debug)]
pub struct Module {
    module: wasmi::Module,
    functions: BTreeMap<String, Function>,
}

impl Module {
    /// Compiles a module, binary or text, and asks it for its functions.
    pub fn load(bytes: &[u8]) -> Result<Self> {
        let mut config = Config::default();
        config
            .consume_fuel(true)
            // This limits the cost of compiling a module. The fuel limits the cost of running it.
            .enforced_limits(EnforcedLimits::strict())
            // Without this, the first call of a function also compiles it.
            .compilation_mode(CompilationMode::Eager);
        let module =
            wasmi::Module::new(&Engine::new(&config), bytes).context("not a WebAssembly module")?;

        if let Some(import) = module.imports().next() {
            let (from, name) = (import.module(), import.name());
            bail!("imports {name:?} from {from:?}, and a module may import nothing");
        }
        if !matches!(module.get_export("memory"), Some(ExternType::Memory(_))) {
            bail!("exports no memory `memory`");
        }
        check_export(&module, "alloc", &[ValType::I32], ValType::I32)?;
        check_export(&module, "describe", &[], ValType::I64)?;

        let described = run(&module, "describe", None).context("`describe` failed")?;
        let functions: BTreeMap<String, Function> = serde_json::from_str(&described)
            .context("`describe` gives something else than a list of functions")?;
        for name in functions.keys() {
            check_export(&module, name, &[ValType::I32; 2], ValType::I64)
                .with_context(|| format!("`describe` lists {name:?}"))?;
        }
        Ok(Self { module, functions })
    }

    /// The module's functions by name.
    pub fn functions(&self) -> &BTreeMap<String, Function> {
        &self.functions
    }

    /// Calls a function. Each call has its own memory, so a call cannot affect the next one.
    /// An error does not name the function that failed, because the SDK adds the name.
    pub fn call(&self, function: &str, arguments: &Map<String, Value>) -> Result<Value> {
        let declared = self.functions.get(function);
        let declared = declared.with_context(|| format!("no function {function:?}"))?;
        for (name, value) in arguments {
            let ty = declared.params.get(name);
            ty.with_context(|| format!("there is no parameter {name:?}"))?
                .check(value)
                .with_context(|| format!("argument {name:?}"))?;
        }
        if let Some(name) = declared.params.keys().find(|n| !arguments.contains_key(*n)) {
            bail!("the argument {name:?} is missing");
        }
        // The convention promises sorted arguments, and the order of a `serde_json::Map` depends on
        // a feature of that crate.
        let sorted: BTreeMap<_, _> = arguments.iter().collect();
        let sorted = serde_json::to_string(&sorted).context("write the arguments as JSON")?;

        let answer = run(&self.module, function, Some(&sorted))?;
        let answer: Value = serde_json::from_str(&answer).context("the answer is not JSON")?;
        let typed = declared.returns.check(&answer);
        typed.context("the answer has the wrong type")?;
        Ok(answer)
    }
}

/// Fails unless the module exports a function `name` of this type.
fn check_export(
    module: &wasmi::Module,
    name: &str,
    params: &[ValType],
    result: ValType,
) -> Result<()> {
    let Some(ExternType::Func(is)) = module.get_export(name) else {
        bail!("exports no function {name:?}");
    };
    if is.params() != params || is.results() != [result] {
        let is = signature(is.params(), is.results());
        let wanted = signature(params, &[result]);
        bail!("exports {name:?} as {is}, not {wanted}");
    }
    Ok(())
}

/// Runs an export in a new instance of the module and returns the text that it answers with.
/// `arguments` is the JSON for the export, or `None` if it takes no arguments.
fn run(module: &wasmi::Module, function: &str, arguments: Option<&str>) -> Result<String> {
    let limits = StoreLimitsBuilder::new()
        .memories(1)
        .memory_size(MEMORY_MIB << 20)
        .tables(TABLES)
        .table_elements(TABLE_ELEMENTS)
        .trap_on_grow_failure(true)
        .build();
    let mut store = Store::new(module.engine(), limits);
    store.limiter(|limits| limits);
    store
        .set_fuel(MILLION_STEPS * 1_000_000)
        .context("limit the steps")?;

    // This also runs the module's `start` function.
    let instance = Instance::new(&mut store, module, &[]).map_err(stopped)?;
    let memory = instance
        .get_memory(&store, "memory")
        .context("exports no memory `memory`")?;
    let answer = match arguments {
        None => instance
            .get_typed_func::<(), i64>(&store, function)
            .and_then(|f| f.call(&mut store, ())),
        Some(text) => {
            let len = i32::try_from(text.len()).context("the arguments are too long")?;
            let ptr = instance
                .get_typed_func::<i32, i32>(&store, "alloc")
                .and_then(|alloc| alloc.call(&mut store, len))
                .map_err(stopped)
                .context("`alloc` failed")?;
            let (ptr, size) = (ptr.cast_unsigned(), memory.data_size(&store));
            memory
                .data_mut(&mut store)
                .get_mut(ptr as usize..)
                .and_then(|from| from.get_mut(..text.len()))
                .with_context(|| {
                    let len = text.len();
                    format!("`alloc` gave {len} bytes at {ptr}, outside its memory of {size} bytes")
                })?
                .copy_from_slice(text.as_bytes());
            instance
                .get_typed_func::<(i32, i32), i64>(&store, function)
                .and_then(|f| f.call(&mut store, (ptr.cast_signed(), len)))
        }
    }
    .map_err(stopped)?
    .cast_unsigned();

    let (ptr, len) = (answer >> 32, answer & u64::from(u32::MAX));
    let memory = memory.data(&store);
    let text = memory
        .get(ptr as usize..)
        .and_then(|from| from.get(..len as usize))
        .with_context(|| {
            let size = memory.len();
            format!("it answered {len} bytes at {ptr}, outside its memory of {size} bytes")
        })?;
    ensure!(
        text.len() <= ANSWER_MIB << 20,
        "it answered {len} bytes, more than allowed ({ANSWER_MIB} MiB)"
    );
    let text = std::str::from_utf8(text).context("the answer is not UTF-8")?;
    Ok(text.to_owned())
}

/// The error for a module that wasmi stopped. If the module exceeded a limit, the error states the
/// limit.
fn stopped(error: wasmi::Error) -> anyhow::Error {
    use InstantiationError as Start;
    let too_big = match error.kind() {
        // The module's initial memory or tables are too big.
        ErrorKind::Instantiation(
            Start::TooManyMemories
            | Start::TooManyTables
            | Start::FailedToInstantiateMemory(MemoryError::ResourceLimiterDeniedAllocation)
            | Start::FailedToInstantiateTable(TableError::ResourceLimiterDeniedAllocation),
        ) => true,
        // The module grew its memory or a table too much.
        kind => kind.as_trap_code() == Some(TrapCode::GrowthOperationLimited),
    };
    if too_big {
        anyhow!("it asked for more memory or tables than allowed ({MEMORY_MIB} MiB of memory)")
    } else if error.as_trap_code() == Some(TrapCode::OutOfFuel) {
        anyhow!("it took more than {MILLION_STEPS} million steps")
    } else {
        anyhow::Error::new(error)
    }
}

/// The type of a function as text for a message, such as `(i32) -> (i64)`.
fn signature(params: &[ValType], results: &[ValType]) -> String {
    let list = |types: &[ValType]| {
        let names = types.iter().map(|ty| format!("{ty:?}").to_lowercase());
        names.collect::<Vec<_>>().join(", ")
    };
    format!("({}) -> ({})", list(params), list(results))
}

// Without the explicit path, rustfmt does not find this file from `example/library.rs`.
#[cfg(test)]
#[path = "module/tests.rs"]
mod tests;
